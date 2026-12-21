//! Explicit private-fixture gate; no proprietary fixture is stored in the repo.
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, path::PathBuf};
use tfwr_sim::assets::{Catalogue, SourceBinding};

fn hash(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}
fn setup() -> (Vec<u8>, SourceBinding, Value) {
    let root = PathBuf::from(
        std::env::var_os("TFWR_ASSET_FIXTURE_ROOT")
            .expect("TFWR_ASSET_FIXTURE_ROOT must name the private fixture directory"),
    );
    let bytes = std::fs::read(root.join("data.json")).unwrap();
    let expected: Value =
        serde_json::from_slice(&std::fs::read(root.join("expected.json")).unwrap()).unwrap();
    let manifest: Value =
        serde_json::from_slice(&std::fs::read(root.join("binding.json")).unwrap()).unwrap();
    let binding = SourceBinding {
        asset_sha256: manifest["asset_sha256"].as_str().unwrap().into(),
        unity_version: manifest["unity_version"].as_str().unwrap().into(),
        game_hashes: manifest["game_hashes"]
            .as_object()
            .unwrap()
            .iter()
            .map(|(key, value)| (key.clone(), value.as_str().unwrap().into()))
            .collect::<BTreeMap<_, _>>(),
    };
    (bytes, binding, expected)
}

fn summary(catalogue: &Catalogue) -> Value {
    fn numbers(value: &Value, path: &str, output: &mut Vec<Value>) {
        match value {
            Value::Number(number) => output.push(json!([path, number.as_f64().unwrap().to_bits()])),
            Value::Object(fields) => {
                for (key, value) in fields {
                    numbers(value, &format!("{path}.{key}"), output);
                }
            }
            Value::Array(values) => {
                for (index, value) in values.iter().enumerate() {
                    numbers(value, &format!("{path}[{index}]"), output);
                }
            }
            _ => (),
        }
    }
    let mut numeric_bits = vec![];
    for record in &catalogue.records {
        numbers(
            &Value::Object(record.fields.clone()),
            &record.id,
            &mut numeric_bits,
        );
    }
    let items: Vec<_> = catalogue
        .items
        .iter()
        .map(|item| {
            json!([
                item.name,
                item.priority.to_bits(),
                item.enabled,
                item.dlc.mask()
            ])
        })
        .collect();
    let entities: Vec<_> = catalogue
        .entity_order
        .iter()
        .map(|name| {
            let e = &catalogue.entities[name];
            json!([
                e.name,
                e.class_name,
                e.grow_time_mean.to_bits(),
                e.grow_time_deviation.to_bits(),
                e.drop_item,
                e.drop_amount.to_bits(),
                e.cost
                    .amounts
                    .iter()
                    .map(|v| v.to_bits())
                    .collect::<Vec<_>>(),
                e.mesh_count,
                e.goo_mesh_count,
                e.placeable_on
                    .iter()
                    .map(|name| name.as_str())
                    .collect::<Vec<_>>(),
                e.can_be_swapped,
                e.can_be_planted,
                e.can_be_overplanted,
                e.can_be_weird
            ])
        })
        .collect();
    let grounds: Vec<_> = catalogue
        .ground_order
        .iter()
        .map(|name| {
            let g = &catalogue.grounds[name];
            json!([
                g.name,
                g.controller,
                g.max_hardness,
                g.stability,
                g.yield_multiplier_for_growables.to_bits(),
                g.drop_item,
                g.drop_amount.to_bits(),
                g.is_tillable,
                g.is_pushable,
                g.allowed_to_place_manually
            ])
        })
        .collect();
    let boards: Vec<_> = catalogue
        .board_order
        .iter()
        .map(|name| {
            let b = &catalogue.boards[name];
            json!([
                b.name,
                b.start_items
                    .amounts
                    .iter()
                    .map(|v| v.to_bits())
                    .collect::<Vec<_>>(),
                b.goal_items
                    .amounts
                    .iter()
                    .map(|v| v.to_bits())
                    .collect::<Vec<_>>(),
                b.everything_unlocked,
                b.single_drone,
                b.dlc.mask(),
                b.whitelist,
                b.pretended_chunks,
                b.pretended_depths
            ])
        })
        .collect();
    let unlocks: Vec<_> = catalogue
        .unlock_order
        .iter()
        .map(|name| {
            let u = &catalogue.unlocks[name];
            json!([
                u.name,
                u.parent_unlock,
                u.unlock_names,
                u.cost
                    .amounts
                    .iter()
                    .map(|v| v.to_bits())
                    .collect::<Vec<_>>(),
                u.multi_costs
                    .iter()
                    .map(|cost| cost.amounts.iter().map(|v| v.to_bits()).collect::<Vec<_>>())
                    .collect::<Vec<_>>(),
                u.multi_factor.to_bits(),
                u.max_level,
                u.enabled,
                u.dlc.mask()
            ])
        })
        .collect();
    let features: Vec<_> = catalogue
        .features
        .iter()
        .map(|f| {
            json!([
                f.name,
                f.kind,
                f.enabled,
                f.priority,
                f.only_first_loop_chunk,
                f.chunk_whitelist,
                f.chunk_blacklist,
                f.loop_unlock,
                f.jump_unlock
            ])
        })
        .collect();
    json!({"records":catalogue.records.len(),"items":items,"entities":entities,"grounds":grounds,"boards":boards,"unlocks":unlocks,"features":features,"numeric_bits":numeric_bits})
}

#[test]
#[ignore = "requires private source-bound original asset fixture"]
fn current_asset_catalogue_and_rejection_gate() {
    let (bytes, binding, expected) = setup();
    let catalogue = Catalogue::from_bytes(&bytes, &binding).unwrap();
    assert_eq!(summary(&catalogue), expected);
    let original: Value = serde_json::from_slice(&bytes).unwrap();
    for record in &catalogue.records {
        let source = original["objects"]
            .as_array()
            .unwrap()
            .iter()
            .find(|source| source["id"].as_str() == Some(&record.id))
            .unwrap();
        assert_eq!(&Value::Object(record.fields.clone()), &source["fields"]);
    }
    let mut corrupt = bytes.clone();
    corrupt[0] = b'[';
    assert!(Catalogue::from_bytes(&corrupt, &binding).is_err());
    for mutation in 0..5 {
        let mut document = original.clone();
        match mutation {
            0 => {
                document["objects"][0]["fields"]["unknownGameplay"] = json!(1);
            }
            1 => {
                document["objects"][0]["type"] = json!("UnknownGameplaySO");
            }
            2 => {
                document["objects"][1]["id"] = document["objects"][0]["id"].clone();
            }
            3 => {
                document["hashes"]["Managed/Core.dll"] = json!("0".repeat(64));
            }
            _ => {
                document["unity_version"] = json!("unknown");
            }
        }
        let altered = serde_json::to_vec(&document).unwrap();
        let mut altered_binding = binding.clone();
        altered_binding.asset_sha256 = hash(&altered);
        assert!(
            Catalogue::from_bytes(&altered, &altered_binding).is_err(),
            "mutation {mutation} accepted"
        );
    }
}
