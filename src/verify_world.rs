//! Offline, source-bound state comparison against the private original-Core
//! oracle. This adapter is never used to execute gameplay in production.
use crate::{
    assets::{Catalogue, SourceBinding},
    farm::{Error, Result},
    name::Name,
    numeric::Duration,
    streams::{Entropy, StreamFactory, StreamMode, WorldRandoms},
    surface::{Action, Advance, Config, Kind, Value, World},
    world::Direction,
};
use serde_json::{Value as Json, json};
use sha2::{Digest, Sha256};
use std::{path::Path, sync::Arc};
fn bits(v: f64) -> String {
    format!("{:016X}", v.to_bits())
}
fn number(v: &Json) -> f64 {
    if let Some(text) = v.as_str() {
        f64::from_bits(u64::from_str_radix(text.strip_prefix("$f64:").unwrap_or(text), 16).unwrap())
    } else {
        v.as_f64().unwrap()
    }
}
/// Move existing snapshot children without reserializing their JSON trees.
/// Ordered keys, arrays and arbitrary-precision number spelling are retained.
pub(crate) fn snapshot_object<const N: usize>(fields: [(&str, Json); N]) -> Json {
    Json::Object(
        fields
            .into_iter()
            .map(|(key, value)| (key.into(), value))
            .collect(),
    )
}
pub fn snapshot(world: &World) -> Json {
    let cells=world.cells.iter().enumerate().map(|(index,cell)|{
        let position=world.size.position(index);
        let entity=cell.entity.and_then(|id|world.entity(id)).map(|entity|{
            let mut value=json!({"name":world.entity_def(entity).name,"orientation":world.orientation(entity) as i32});
            if let Some(g)=&entity.growth {value["growth"]=json!({"grown":g.grown,"grow_time":g.grow_time.0,"start":g.grow_start.0,"percent":bits(g.grown_percent),"previous_factor":bits(g.previous_factor),"random_factor":format!("{:08X}",g.random_factor.to_bits()),"weird":g.weird,"goo":g.goo_index});}
            if let Some((def_id,pos))=entity.companion(){value["companion"]=json!([world.def(def_id).name,pos.x,pos.y]);}
            match &entity.kind{
                Kind::Cactus{number,..}=>value["number"]=json!(number),
                Kind::Pumpkin{..}=>value["number"]=json!(world.pumpkin_number(entity).get() as f64),
                Kind::Sunflower{number,boost,..}=>{value["number"]=json!(number);value["boost"]=json!(boost);},
                Kind::Hedge{walls,corner,size}|Kind::Treasure{walls,corner,size,..}=>{value["walls"]=json!(walls);value["corner"]=json!([corner.x,corner.y]);value["maze_size"]=json!(size);},
                Kind::Apple{next:Some(next)}=>value["next"]=json!([next.x,next.y]),_=>()
            }
            if let Kind::Treasure{factor,repositioning,..}=&entity.kind {value["treasure_factor"]=json!(factor);value["repositioning"]=json!(repositioning);}
            if let Kind::Dinosaur{owner,in_snake,can_move_to}=&entity.kind{value["snake"]=json!([owner,in_snake,can_move_to]);}
            value
        });
        let ground=world.underground.at(crate::underground::Point::new(position.x,position.y,cell.depth));
        json!({"x":position.x,"y":position.y,"depth":cell.depth,"ground":ground.name.get(),"hardness":ground.hardness,"water":bits(cell.water),"cactus":cell.cactus_number,"entity":entity})
    }).collect::<Vec<_>>();
    let mut streams = json!({});
    for (name, stream) in [
        ("various", &world.random.various),
        ("poly", &world.random.poly),
        ("pumpkin", &world.random.pumpkin),
        ("cactus", &world.random.cactus),
        ("sunflower", &world.random.sunflower),
        ("maze", &world.random.maze),
        ("snake", &world.random.snake),
        ("worldgen", &world.random.worldgen),
        ("bamboo", &world.random.bamboo),
        ("random", &world.random.random),
    ] {
        if let Some((next, pair, values)) = stream.seeded_snapshot() {
            streams[name] = json!({"next":next,"pair":pair,"values":values.as_slice()});
        }
    }
    let drones=world.drones.iter().map(|drone|drone.as_ref().map(|drone|json!({"id":drone.id,"x":drone.position.x,"y":drone.position.y,"depth":drone.depth,"height":drone.flight_height,"hat":drone.hat.as_str(),"default_hat":drone.default_hat}))).collect::<Vec<_>>();
    let mut result = json!({"time":world.clock.now.0,"speed":bits(world.speed_factor),"op_duration":world.op_duration.0,"used_power":bits(world.used_power),"items":world.stock.items.iter().map(|v|bits(*v)).collect::<Vec<_>>(),"size":[world.size.width,world.size.height],"ground_seed":world.ground_seed,"incorrect_sunflower":world.had_incorrect_sunflower_harvest,"cells":null,"streams":null,"drones":null});
    result["cells"] = Json::Array(cells);
    result["streams"] = streams;
    result["drones"] = Json::Array(
        drones
            .into_iter()
            .map(|drone| drone.unwrap_or(Json::Null))
            .collect(),
    );
    result
}
pub(crate) fn advance(world: &mut World, time: i64) -> Result<()> {
    loop {
        if world.advance(Duration(time), None, false)? != Advance::Timer {
            break;
        }
    }
    Ok(())
}
pub(crate) fn action(world: &mut World, input: &Json) -> Result<Json> {
    let name = input["action"].as_str().unwrap();
    if name == "advance" {
        advance(world, input["time"].as_i64().unwrap())?;
        return Ok(json!({"value":null,"ops":bits(0.)}));
    }
    if name == "spawn" {
        let id = world.add_drone(input["drone"].as_u64().unwrap_or(0) as usize)?;
        return Ok(json!({"value":id,"ops":bits(0.)}));
    }
    if name == "remove_drone" || name == "remove_spawned" {
        if name == "remove_drone" {
            world.remove_drone(input["drone"].as_u64().unwrap_or(0) as usize)?;
        } else {
            world.remove_spawned_drones()?;
        }
        return Ok(json!({"value":null,"ops":bits(0.)}));
    }
    let direction = match input["direction"].as_i64().unwrap_or(0) {
        0 => Direction::North,
        1 => Direction::East,
        2 => Direction::South,
        3 => Direction::West,
        _ => return Err(Error("invalid direction".into())),
    };
    let action = match name {
        "can_harvest" => Action::CanHarvest,
        "harvest" => Action::Harvest,
        "move" => Action::Move(direction),
        "can_move" => Action::CanMove(direction),
        "plant" => Action::Plant(world.definition_id(input["name"].as_str().unwrap())?),
        "till" => Action::Till,
        "swap" => Action::Swap(direction),
        "water" | "fertilizer" | "weird_substance" => Action::UseItem {
            item: world
                .catalogue
                .item_id(name)
                .map_err(|e| Error(e.to_string()))?,
            number: input["number"].as_i64().unwrap_or(1) as i32,
        },
        "clear" => Action::Clear,
        "world_size" => Action::SetWorldSize(input["number"].as_i64().unwrap() as i32),
        "unlock" => Action::Unlock(input["name"].as_str().unwrap().into()),
        "speed" => Action::SetExecutionSpeed(number(&input["value"])),
        "hat" => Action::ChangeHat(Name::new(input["name"].as_str().unwrap())),
        "hover" => Action::Hover(input["height"].as_i64().unwrap() as i32),
        _ => return Err(Error(format!("unknown oracle action {name}"))),
    };
    let out = world.action(input["drone"].as_u64().unwrap_or(0) as usize, action)?;
    if out.charges_power {
        world.consume_power_operations(out.operations);
    }
    if input["charge_time"].as_bool().unwrap_or(true) {
        advance(
            world,
            (world.clock.now + world.op_duration * out.operations).0,
        )?;
    }
    let value = match out.value {
        Value::None => Json::Null,
        Value::Bool(v) => json!(v),
        Value::Number(v) => json!(v),
        _ => return Err(Error("unexpected oracle action output".into())),
    };
    Ok(json!({"value":value,"ops":bits(out.operations)}))
}
pub(crate) fn difference(path: &str, left: &Json, right: &Json) -> Option<String> {
    match (left, right) {
        (Json::Number(a), Json::Number(b)) if a.is_f64() || b.is_f64() => {
            if a.as_f64().map(f64::to_bits) == b.as_f64().map(f64::to_bits) {
                None
            } else {
                Some(format!("{path}: original={left}, Rust={right}"))
            }
        }
        (Json::Array(a), Json::Array(b)) => {
            if a.len() != b.len() {
                return Some(format!("{path}: length {} != {}", a.len(), b.len()));
            }
            for (index, (a, b)) in a.iter().zip(b).enumerate() {
                if let Some(diff) = difference(&format!("{path}[{index}]"), a, b) {
                    return Some(diff);
                }
            }
            None
        }
        (Json::Object(a), Json::Object(b)) => {
            for (key, a) in a {
                let Some(b) = b.get(key) else {
                    return Some(format!("{path}.{key}: missing Rust key"));
                };
                if let Some(diff) = difference(&format!("{path}.{key}"), a, b) {
                    return Some(diff);
                }
            }
            if a.len() != b.len() {
                return Some(format!("{path}: object key count differs"));
            }
            None
        }
        _ => {
            if left == right {
                None
            } else {
                Some(format!("{path}: original={left}, Rust={right}"))
            }
        }
    }
}
pub fn verify(
    assets: &Path,
    binding: &Path,
    fixture: &Path,
    reference: &Path,
) -> std::result::Result<usize, String> {
    let read = |path: &Path| -> std::result::Result<Json, String> {
        serde_json::from_slice(&std::fs::read(path).map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())
    };
    let binding_json = read(binding)?;
    let binding = SourceBinding {
        asset_sha256: binding_json["asset_sha256"].as_str().unwrap().into(),
        unity_version: binding_json["unity_version"].as_str().unwrap().into(),
        game_hashes: serde_json::from_value(binding_json["game_hashes"].clone())
            .map_err(|e| e.to_string())?,
    };
    let catalogue = Arc::new(Catalogue::load(assets, &binding).map_err(|e| e.to_string())?);
    let fixture = read(fixture)?;
    let reference = read(reference)?;
    let math = crate::exact_math::FmaMath;
    let mut factory = StreamFactory::new(Entropy::seeded(1));
    let random = WorldRandoms::new(
        fixture["seed"].as_i64().unwrap() as i32,
        StreamMode::Simulation,
        &mut factory,
    )
    .map_err(|e| e.to_string())?;
    let mut items = vec![0.; catalogue.items.len()];
    for (name, value) in fixture["items"].as_object().unwrap() {
        items[catalogue.item_id(name).map_err(|e| e.to_string())?] = number(value);
    }
    let world_size = fixture["world_size"]
        .as_array()
        .map(|v| crate::world::Size {
            width: v[0].as_i64().unwrap() as i32,
            height: v[1].as_i64().unwrap() as i32,
        });
    let config = Config {
        items,
        unlocks: serde_json::from_value(fixture["unlocks"].clone()).map_err(|e| e.to_string())?,
        world_size,
        reset_unlocks: fixture["reset_unlocks"].as_bool().unwrap_or(false),
        starting_chunk: fixture["starting_chunk"].as_i64().unwrap_or(0) as i32,
        installed_dlcs: fixture["installed_dlcs"].as_u64().unwrap_or(0) as u32,
        ..Default::default()
    };
    let mut world =
        World::new(catalogue, random, Arc::new(math), config).map_err(|e| e.to_string())?;
    if let Some(diff) = difference("initial", &reference["initial"], &snapshot(&world)) {
        return Err(diff);
    }
    let mut checks = 1;
    for (index, input) in fixture["actions"].as_array().unwrap().iter().enumerate() {
        let outcome = action(&mut world, input).map_err(|e| format!("step {index}: {e}"))?;
        let state = snapshot(&world);
        let actual = json!({"outcome":outcome,"state":state});
        if let Some(diff) = difference(
            &format!("steps[{index}]"),
            &reference["steps"][index],
            &actual,
        ) {
            return Err(diff);
        }
        checks += 1;
    }
    Ok(checks)
}
/// Validate the immutable native capture receipt and original assembly/asset
/// binding before comparing states. The unbound helper above is diagnostic only.
pub fn verify_bound(
    assets: &Path,
    binding: &Path,
    fixture: &Path,
    reference: &Path,
    oracle_bundle: &Path,
) -> std::result::Result<usize, String> {
    validate_receipt(binding, fixture, reference, oracle_bundle)?;
    verify(assets, binding, fixture, reference)
}
pub fn validate_receipt(
    binding: &Path,
    fixture: &Path,
    reference: &Path,
    oracle_bundle: &Path,
) -> std::result::Result<(), String> {
    let bytes = |p: &Path| std::fs::read(p).map_err(|e| e.to_string());
    let read = |p: &Path| -> std::result::Result<Json, String> {
        serde_json::from_slice(&bytes(p)?).map_err(|e| e.to_string())
    };
    let digest = |p: &Path| -> std::result::Result<String, String> {
        Ok(Sha256::digest(bytes(p)?)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect())
    };
    let receipt = read(&reference.with_extension("manifest.json"))?;
    let bundle = read(oracle_bundle)?;
    let source = read(binding)?;
    for (key, actual) in [
        ("trace_sha256", digest(reference)?),
        ("fixture_sha256", digest(fixture)?),
        ("bundle_sha256", digest(oracle_bundle)?),
    ] {
        if receipt[key].as_str() != Some(&actual) {
            return Err(format!("native receipt {key} mismatch"));
        }
    }
    if receipt["kind"] != "original-core-world-trace"
        || receipt["mode"] != "normal"
        || receipt["rng_policies"] != false
        || bundle["kind"] != "original-core-world-oracle"
        || bundle["gameplay_assemblies_unmodified"] != true
        || bundle["mono_option"] != "-O=-float32"
    {
        return Err("unsupported native oracle provenance".into());
    }
    for (key, source_key) in [
        ("original_core_sha256", "Managed/Core.dll"),
        ("original_utils_sha256", "Managed/Utils.dll"),
    ] {
        if bundle[key] != source["game_hashes"][source_key] {
            return Err(format!("original assembly binding mismatch: {key}"));
        }
        if bundle[key]
            != bundle["files"][format!(
                "TheFarmerWasReplaced_Data/Managed/{}",
                source_key.strip_prefix("Managed/").unwrap()
            )]
        {
            return Err(format!("original assembly inventory mismatch: {key}"));
        }
    }
    if bundle["asset_source_sha256"] != source["asset_sha256"]
        || receipt["assets_sha256"] != bundle["files"]["assets-native-bits.json"]
        || receipt["driver_sha256"] != bundle["driver_sha256"]["world_capture.py"]
    {
        return Err("native asset/driver binding mismatch".into());
    }
    Ok(())
}
