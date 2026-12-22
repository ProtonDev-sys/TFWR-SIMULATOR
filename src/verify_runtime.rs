//! End-to-end snapshots use the original scheduler, never direct action replay.
use crate::{
    assets::{Catalogue, SourceBinding},
    ast_trace,
    host::{OriginalCollation, OriginalFormat, Services},
    numeric::Duration,
    runtime::{Execution, Progress},
    streams::{Entropy, StreamFactory, StreamMode, WorldRandoms},
    surface::{Config, World},
    vm::Vm,
};
use serde_json::{Value as Json, json};
use std::{collections::BTreeMap, path::Path, sync::Arc};
fn bits(value: f64) -> String {
    format!("{:016X}", value.to_bits())
}
fn read(path: &Path) -> Result<Json, String> {
    serde_json::from_slice(&std::fs::read(path).map_err(|error| error.to_string())?)
        .map_err(|error| error.to_string())
}
pub fn snapshot(execution: &Execution) -> Result<Json, String> {
    let mut states = vec![];
    for state in execution.states() {
        let Some(state) = state else {
            states.push(Json::Null);
            continue;
        };
        let globals = execution.vm.scopes[state.active.globals as usize].fields;
        let mut variables = BTreeMap::new();
        for binding in execution.vm.heap.store(globals).fields() {
            variables.insert(
                execution.vm.heap.symbol_name(binding.symbol).to_owned(),
                json!([
                    execution
                        .vm
                        .heap
                        .graph_shape(binding.value)
                        .map_err(|error| format!("snapshot graph: {error:?}"))?,
                    binding.is_static
                ]),
            );
        }
        let current = state.active.current.map(|location| {
            let program = &execution.vm.codes[location.module as usize].program;
            let node = &program.nodes[location.node];
            let (kind, _) = ast_trace::details(program, &node.form);
            json!([kind, node.start, node.end])
        });
        states.push(json!({"id":state.drone_id,"ops":bits(state.op_count),"start":bits(state.start_ops),"last_consumed":bits(state.last_consumed),
            "awaited":state.awaited.map_or(-1,|id|id as i32),"value":execution.vm.heap.graph_shape(state.active.value).map_err(|error|format!("snapshot return: {error:?}"))?,
            "static":state.active.is_static,"calls":state.active.calls.len(),"current":current,"error":state.error.as_ref().map(|error|error.key),"globals":variables}));
    }
    Ok(crate::verify_world::snapshot_object([
        ("world", crate::verify_world::snapshot(&execution.world)),
        ("ops", json!(bits(execution.global_ops))),
        ("next", json!(execution.next_time.0)),
        ("executing", json!(!execution.stopped)),
        ("paused", json!(execution.world.clock.paused)),
        ("main", json!(execution.world.main_drone)),
        ("states", Json::Array(states)),
    ]))
}
fn difference(path: &str, expected: &Json, actual: &Json) -> Option<String> {
    match (expected, actual) {
        (Json::Object(left), Json::Object(right)) => {
            for (key, value) in left {
                let Some(actual) = right.get(key) else {
                    return Some(format!("{path}.{key}: missing"));
                };
                if let Some(error) = difference(&format!("{path}.{key}"), value, actual) {
                    return Some(error);
                }
            }
            if left.len() != right.len() {
                Some(format!("{path}: key count differs"))
            } else {
                None
            }
        }
        (Json::Array(left), Json::Array(right)) => {
            if left.len() != right.len() {
                return Some(format!("{path}: length {} != {}", left.len(), right.len()));
            }
            for (index, (value, actual)) in left.iter().zip(right).enumerate() {
                if let Some(error) = difference(&format!("{path}[{index}]"), value, actual) {
                    return Some(error);
                }
            }
            None
        }
        _ => {
            if expected == actual {
                None
            } else {
                Some(format!("{path}: original={expected}, Rust={actual}"))
            }
        }
    }
}
pub fn construct(
    assets: &Path,
    binding: &Path,
    fixture: &Json,
) -> Result<(Execution, Services), String> {
    let binding = read(binding)?;
    let binding = SourceBinding {
        asset_sha256: binding["asset_sha256"]
            .as_str()
            .ok_or("missing asset hash")?
            .into(),
        unity_version: binding["unity_version"]
            .as_str()
            .ok_or("missing Unity version")?
            .into(),
        game_hashes: serde_json::from_value(binding["game_hashes"].clone())
            .map_err(|error| error.to_string())?,
    };
    let catalogue = Arc::new(Catalogue::load(assets, &binding).map_err(|error| error.to_string())?);
    let mut factory = StreamFactory::new(Entropy::seeded(
        fixture["entropy_fixture_seed"].as_i64().unwrap_or(1) as i32,
    ));
    let mut items = vec![0.; catalogue.items.len()];
    for (name, value) in fixture["items"].as_object().ok_or("missing items")? {
        let value = if let Some(text) = value.as_str() {
            crate::value::Value::canonical(f64::from_bits(
                u64::from_str_radix(text.strip_prefix("$f64:").unwrap_or(text), 16)
                    .map_err(|error| error.to_string())?,
            ))
        } else {
            value.as_f64().ok_or("invalid item amount")?
        };
        items[catalogue.item_id(name).map_err(|error| error.to_string())?] = value;
    }
    let config = if let Some(board) = fixture["leaderboard"].as_str() {
        crate::board::RunConfig::leaderboard(
            &catalogue,
            board,
            fixture["installed_dlcs"].as_u64().unwrap_or(0) as u32,
            &[],
        )
        .map_err(|error| error.to_string())?
        .world
    } else {
        Config {
            items,
            unlocks: serde_json::from_value(fixture["unlocks"].clone())
                .map_err(|error| error.to_string())?,
            installed_dlcs: fixture["installed_dlcs"].as_u64().unwrap_or(0) as u32,
            reset_unlocks: fixture["reset_unlocks"].as_bool().unwrap_or(false),
            starting_chunk: fixture["starting_chunk"].as_i64().unwrap_or(0) as i32,
            world_size: fixture["world_size"]
                .as_array()
                .map(|size| crate::world::Size {
                    width: size[0].as_i64().unwrap() as i32,
                    height: size[1].as_i64().unwrap() as i32,
                }),
            ..Default::default()
        }
    };
    let mode = match config.leaderboard_type {
        crate::assets::LeaderboardType::Reset | crate::assets::LeaderboardType::FarmResources => {
            StreamMode::Leaderboard
        }
        _ => StreamMode::Simulation,
    };
    let random = WorldRandoms::new(
        fixture["seed"].as_i64().ok_or("missing seed")? as i32,
        mode,
        &mut factory,
    )
    .map_err(|error| error.to_string())?;
    let world = World::new(
        catalogue.clone(),
        random,
        Arc::new(crate::exact_math::FmaMath),
        config,
    )
    .map_err(|error| error.to_string())?;
    let entry = fixture["entry"].as_str().unwrap_or("entry");
    let mut sources = BTreeMap::from([(
        entry.into(),
        fixture["source"]
            .as_str()
            .ok_or("missing source")?
            .encode_utf16()
            .collect(),
    )]);
    if let Some(modules) = fixture["modules"].as_object() {
        for (name, source) in modules {
            if name == entry {
                continue;
            }
            sources.insert(
                name.clone(),
                source
                    .as_str()
                    .ok_or("invalid module source")?
                    .encode_utf16()
                    .collect(),
            );
        }
    }
    let mut vm = Vm::new(sources, catalogue.parser_environment());
    let mut order: Vec<_> = fixture["modules"]
        .as_object()
        .map_or_else(Vec::new, |modules| modules.keys().cloned().collect());
    if !order.iter().any(|name| name == entry) {
        order.push(entry.into());
    }
    vm.configure_workspace(
        order,
        fixture["workspace_processors"].as_u64().unwrap_or(16) as usize,
    )
    .map_err(|error| format!("workspace: {error:?}"))?;
    let mut execution = Execution::new(world, vm, entry)?;
    execution.allow_locked_features = fixture["allow_locked_features"].as_bool().unwrap_or(false);
    let services = Services::new(
        catalogue,
        Box::new(OriginalCollation {
            culture: crate::case::Culture::Invariant,
        }),
        Box::new(OriginalFormat),
    );
    if let Some(globals) = fixture.get("globals") {
        let globals = globals.as_object().ok_or("globals must be an object")?;
        execution
            .initialize_globals(globals, &services)
            .map_err(|error| format!("initial globals: {error:?}"))?;
    }
    Ok((execution, services))
}
pub fn verify(
    assets: &Path,
    binding: &Path,
    fixture: &Path,
    reference: &Path,
) -> Result<usize, String> {
    let fixture = read(fixture)?;
    let reference = read(reference)?;
    let (mut execution, mut host) = construct(assets, binding, &fixture)?;
    if let Some(error) = difference(
        "initial",
        &reference["initial"],
        &detailed_snapshot(&execution, &host, &fixture)?,
    ) {
        return Err(error);
    }
    let goal = Duration(fixture["goal"].as_i64().unwrap_or(1_000_000_000_000));
    let steps = reference["steps"]
        .as_array()
        .ok_or("missing reference steps")?;
    let mut performed = 0_u64;
    for (index, expected) in steps.iter().enumerate() {
        let until = reference["step_indices"][index]
            .as_u64()
            .unwrap_or((index + 1) as u64);
        if until <= performed {
            return Err("non-increasing scheduler checkpoints".into());
        }
        let mut progress = Progress::Execution;
        while performed < until {
            progress = execution.advance(goal, &mut host)?;
            performed += 1;
            if performed < until && !matches!(progress, Progress::Timer | Progress::Execution) {
                return Err(format!(
                    "execution ended before checkpoint {index}: {progress:?}"
                ));
            }
        }
        if progress == Progress::Fault && reference["native_fault"].is_null() {
            return Err(format!(
                "unexpected native fault at {index}: {:?}",
                execution.native_fault
            ));
        }
        if progress == Progress::Deadlocked
            || (progress == Progress::Goal && expected["world"]["time"].as_i64() != Some(goal.0))
        {
            return Err(format!("unexpected progress {progress:?} at {index}"));
        }
        if let Some(error) = difference(
            &format!("steps[{index}]"),
            expected,
            &detailed_snapshot(&execution, &host, &fixture)?,
        ) {
            return Err(format!("{error}; failure={:?}", execution.failure));
        }
    }
    if !reference["native_fault"].is_null() && execution.native_fault.is_none() {
        return Err("original runtime fault was not reproduced".into());
    }
    if fixture["goal_trace"] == true {
        let goal = if let Some(board) = fixture["leaderboard"].as_str() {
            crate::board::RunConfig::leaderboard(
                &host.catalogue,
                board,
                fixture["installed_dlcs"].as_u64().unwrap_or(0) as u32,
                &[],
            )
            .map_err(|error| error.to_string())?
            .goal
        } else {
            crate::board::Goal::Simulation
        };
        let completion = json!({"executing":!execution.stopped,"paused":execution.world.clock.paused,"goal_met":execution.stopped&&goal.met(&execution.world),"live_states":execution.states().iter().flatten().count(),"time":execution.world.clock.now.0});
        if let Some(error) = difference("completion", &reference["completion"], &completion) {
            return Err(error);
        }
    }
    Ok(steps.len() + 1)
}
pub(crate) fn detailed_snapshot(
    execution: &Execution,
    host: &Services,
    fixture: &Json,
) -> Result<Json, String> {
    let mut result = snapshot(execution)?;
    if fixture["mining_trace"] == true {
        result["world"]["mining"] = crate::underground::verify::snapshot(
            &execution.world.underground,
            &execution.world.mining,
        );
    }
    if fixture["thread_random_trace"] == true {
        for (index, state) in execution.states().iter().enumerate() {
            if let Some(state) = state {
                let (next, pair, values) = state.random.snapshot();
                result["states"][index]["random"] =
                    json!({"next":next,"pair":pair,"values":values.as_slice()});
            }
        }
    }
    if fixture["output_trace"] == true {
        result["output_utf16_units"] = json!(host.output);
    }
    if fixture["crypto_trace"] == true {
        for (name, stream) in [
            ("various", &execution.world.random.various),
            ("poly", &execution.world.random.poly),
            ("pumpkin", &execution.world.random.pumpkin),
            ("cactus", &execution.world.random.cactus),
            ("sunflower", &execution.world.random.sunflower),
            ("maze", &execution.world.random.maze),
            ("snake", &execution.world.random.snake),
            ("worldgen", &execution.world.random.worldgen),
            ("bamboo", &execution.world.random.bamboo),
            ("random", &execution.world.random.random),
        ] {
            if let crate::streams::RandomStream::Crypto(random) = stream {
                use sha2::{Digest, Sha256};
                let value = random.snapshot();
                let hash: String = Sha256::digest(&value.buffer)
                    .iter()
                    .map(|byte| format!("{byte:02x}"))
                    .collect();
                result["world"]["streams"][name] = json!({"kind":"crypto","position":value.position,"salt_state":format!("{:016X}",value.salt_state),"buffer_sha256":hash});
            }
        }
    }
    Ok(result)
}
