//! Development oracle comparison, never used by the production runner.
use super::*;
use crate::{assets::SourceBinding, farm::Unlocks, mining::Controllers};
use serde_json::{Value as Json, json};
use std::path::Path;
fn point(p: Point) -> Json {
    json!([p.x, p.y, p.z])
}
pub fn snapshot(terrain: &Terrain, controllers: &Controllers) -> Json {
    use crate::verify_world::snapshot_object as object;
    let chunks = terrain
        .chunks
        .iter()
        .map(|chunk| {
            let Some(chunk) = chunk else {
                return Json::Null;
            };
            let tiles = chunk
                .tiles
                .iter()
                .enumerate()
                .map(|(number, _)| {
                    let i = Chunk::numbered(number as i32, terrain.size);
                    let g = &chunk.tiles[i];
                    let variant = match g.variant {
                        Variant::Mushroom { stratum, kind } => json!(["mushroom", stratum, kind]),
                        Variant::DynamiteDud => json!(["dud"]),
                        Variant::Soot(count) => json!(["soot", count]),
                        Variant::TreasureCleared => json!(["cleared"]),
                        Variant::TreasureBroken => json!(["broken"]),
                        Variant::Original => {
                            if g.is(Name::MUSHROOM) {
                                json!(["mushroom", 0, 0])
                            } else {
                                json!(["original"])
                            }
                        }
                    };
                    Json::Array(vec![
                        json!(g.name.get()),
                        json!(g.hardness),
                        json!(g.stability),
                        json!(chunk.present_index(i)),
                        variant,
                    ])
                })
                .collect();
            let features = chunk
                .features
                .iter()
                .map(|f| {
                    object([
                        ("name", json!(f.name)),
                        ("kind", json!(f.kind.rsplit('.').next().unwrap_or(&f.kind))),
                        (
                            "bounds",
                            Json::Array(
                                f.bounds
                                    .iter()
                                    .map(|b| Json::Array(vec![point(b.min), point(b.max)]))
                                    .collect(),
                            ),
                        ),
                    ])
                })
                .collect();
            let ores = chunk
                .ore_cache
                .iter()
                .map(|(n, v)| {
                    (
                        n.clone(),
                        Json::Array(v.iter().copied().map(point).collect()),
                    )
                })
                .collect();
            let random = chunk
                .random
                .as_ref()
                .map(|r| {
                    let (next, pair, values) = r.snapshot();
                    json!({"next":next,"pair":pair,"values":values.as_slice()})
                })
                .unwrap_or(Json::Null);
            object([
                ("start", json!(chunk.starting_depth)),
                ("random", random),
                ("tiles", Json::Array(tiles)),
                ("features", Json::Array(features)),
                ("ores", Json::Object(ores)),
            ])
        })
        .collect();
    let mushrooms = controllers
        .mushrooms
        .keys()
        .map(|key| {
            let s = &controllers.mushrooms.strata[&key];
            json!([s.index, s.min_depth, s.max_depth, s.total, s.matched])
        })
        .collect();
    let pyramids = controllers
        .pyramids
        .iter()
        .map(|p| Json::Array(vec![point(p.corner), json!(p.base_width), json!(p.height)]))
        .collect();
    let sweeper = controllers.sweeper.keys().map(|z| {
        let s = &controllers.sweeper.strata[&z];
        json!({"depth":z,"neighbors":s.neighbors,"count":s.mine_count,"revealed":s.revealed_duds})
    }).collect();
    object([
        ("start", json!(terrain.start_chunk)),
        ("longest", json!(terrain.longest_observed_chunks)),
        ("loop", json!(terrain.loop_start)),
        ("maximum", json!(terrain.maximum_uncovered_depth)),
        ("chunks", Json::Array(chunks)),
        ("mushrooms", Json::Array(mushrooms)),
        ("next_mushroom", json!(controllers.mushrooms.next_index)),
        ("pyramids", Json::Array(pyramids)),
        ("sweeper", Json::Array(sweeper)),
        ("map_depth", json!(controllers.maps.current_path_depth)),
    ])
}
fn difference(path: &str, a: &Json, b: &Json) -> Option<String> {
    match (a, b) {
        (Json::Array(a), Json::Array(b)) => {
            if a.len() != b.len() {
                return Some(format!("{path}: length {} != {}", a.len(), b.len()));
            }
            for (i, (a, b)) in a.iter().zip(b).enumerate() {
                if let Some(diff) = difference(&format!("{path}[{i}]"), a, b) {
                    return Some(diff);
                }
            }
            None
        }
        (Json::Object(a), Json::Object(b)) => {
            for (k, a) in a {
                let Some(b) = b.get(k) else {
                    return Some(format!("{path}.{k}: missing"));
                };
                if let Some(diff) = difference(&format!("{path}.{k}"), a, b) {
                    return Some(diff);
                }
            }
            None
        }
        _ => {
            if a == b {
                None
            } else {
                Some(format!("{path}: original={a},Rust={b}"))
            }
        }
    }
}
pub fn actions(
    assets: &Path,
    binding: &Path,
    fixture: &Path,
    trace: &Path,
) -> std::result::Result<usize, String> {
    use crate::{
        mining::Action,
        streams::{Entropy, StreamFactory, StreamMode, WorldRandoms},
        surface::{Action as SurfaceAction, Config, Outcome, Value, World},
    };
    use std::sync::Arc;
    let read = |p: &Path| -> std::result::Result<Json, String> {
        serde_json::from_slice(&std::fs::read(p).map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())
    };
    let binding = read(binding)?;
    let binding = SourceBinding {
        asset_sha256: binding["asset_sha256"].as_str().unwrap().into(),
        unity_version: binding["unity_version"].as_str().unwrap().into(),
        game_hashes: serde_json::from_value(binding["game_hashes"].clone())
            .map_err(|e| e.to_string())?,
    };
    let catalogue = Arc::new(Catalogue::load(assets, &binding).map_err(|e| e.to_string())?);
    let fixture = read(fixture)?;
    let trace = read(trace)?;
    let number = |v: &Json| {
        if let Some(s) = v.as_str() {
            f64::from_bits(u64::from_str_radix(s.strip_prefix("$f64:").unwrap_or(s), 16).unwrap())
        } else {
            v.as_f64().unwrap()
        }
    };
    let bits = |v: f64| format!("{:016X}", v.to_bits());
    let mut items = vec![0.0; catalogue.items.len()];
    for (name, value) in fixture["items"].as_object().unwrap() {
        items[catalogue.item_id(name).map_err(|e| e.to_string())?] = number(value);
    }
    let config = Config {
        items,
        unlocks: serde_json::from_value(fixture["unlocks"].clone()).map_err(|e| e.to_string())?,
        installed_dlcs: fixture["installed_dlcs"].as_u64().unwrap_or(0) as u32,
        world_size: fixture["world_size"].as_array().map(|v| Size {
            width: v[0].as_i64().unwrap() as i32,
            height: v[1].as_i64().unwrap() as i32,
        }),
        starting_chunk: fixture["starting_chunk"].as_i64().unwrap_or(0) as i32,
        reset_unlocks: fixture["reset_unlocks"].as_bool().unwrap_or(false),
        fully_generate_underground: fixture["fully_generate"].as_bool().unwrap_or(true),
        ground_feature_whitelist: fixture
            .get("feature_whitelist")
            .cloned()
            .map(serde_json::from_value)
            .transpose()
            .map_err(|e| e.to_string())?,
        pretended_feature_chunks: fixture
            .get("pretended_chunks")
            .cloned()
            .map(serde_json::from_value)
            .transpose()
            .map_err(|e| e.to_string())?,
        pretended_chunk_depths: fixture
            .get("pretended_depths")
            .cloned()
            .map(serde_json::from_value)
            .transpose()
            .map_err(|e| e.to_string())?,
        ..Default::default()
    };
    let mut factory = StreamFactory::new(Entropy::seeded(1));
    let random = WorldRandoms::new(
        fixture["seed"].as_i64().unwrap() as i32,
        StreamMode::Simulation,
        &mut factory,
    )
    .map_err(|e| e.to_string())?;
    let mut world = World::new(
        catalogue,
        random,
        Arc::new(crate::exact_math::FmaMath),
        config,
    )
    .map_err(|e| e.to_string())?;
    let snapshot_all = |world: &World| {
        let mut state = crate::verify_world::snapshot(world);
        state["mining"] = snapshot(&world.underground, &world.mining);
        state
    };
    if let Some(diff) =
        crate::verify_world::difference("initial", &trace["initial"], &snapshot_all(&world))
    {
        return Err(diff);
    }
    let mut checks = 1;
    for (i, input) in fixture["actions"].as_array().unwrap().iter().enumerate() {
        let name = input["action"].as_str().unwrap();
        let drone = input["drone"].as_u64().unwrap_or(0) as usize;
        let direction = match input["direction"].as_i64().unwrap_or(0) {
            0 => crate::world::Direction::North,
            1 => crate::world::Direction::East,
            2 => crate::world::Direction::South,
            3 => crate::world::Direction::West,
            _ => return Err("invalid_direction".into()),
        };
        let p = world.drones[drone].as_ref().unwrap().position;
        let position = Position::new(
            input["x"].as_i64().unwrap_or(p.x as i64) as i32,
            input["y"].as_i64().unwrap_or(p.y as i64) as i32,
        );
        let point = Point::new(
            position.x,
            position.y,
            input["depth"]
                .as_i64()
                .unwrap_or(world.at(position).depth as i64) as i32,
        );
        let mining = match name {
            "dig" => Some(if input["direction"].is_null() {
                Action::Dig
            } else {
                Action::DigDirection(direction)
            }),
            "hardness" => Some(Action::Hardness(
                input["direction"].as_i64().map(|_| direction),
            )),
            "stability" => Some(Action::Stability(
                input["direction"].as_i64().map(|_| direction),
            )),
            "jump" => Some(Action::Jump(vec![input["name"].as_str().unwrap().into()])),
            "prospect_iron" => Some(Action::ProspectIron),
            "prospect_quartz" => Some(Action::ProspectQuartz),
            "push" => Some(Action::Push(direction)),
            "can_push" => Some(Action::CanPush(direction)),
            "place_action" => Some(Action::Place(Name::new(input["name"].as_str().unwrap()))),
            _ => None,
        };
        let special = match name {
            "place" => {
                world
                    .place_mining_block(drone, Name::new(input["name"].as_str().unwrap()))
                    .map_err(|e| e.to_string())?;
                true
            }
            "ensure_chunk" => {
                world
                    .ensure_mining_chunk(input["number"].as_i64().unwrap() as i32)
                    .map_err(|e| e.to_string())?;
                true
            }
            "set_ground" => {
                world
                    .set_mining_ground(
                        point,
                        Name::new(input["name"].as_str().unwrap()),
                        input["hardness"].as_i64().map(|n| n as i32),
                    )
                    .map_err(|e| e.to_string())?;
                true
            }
            "clear_depth" => {
                world
                    .clear_mining_ground(position, input["number"].as_i64().unwrap() as i32)
                    .map_err(|e| e.to_string())?;
                true
            }
            _ => false,
        };
        let outcome = if special || mining.is_some() || name == "measure" || name == "dynamite" {
            let outcome = if let Some(action) = mining {
                world
                    .mining_action(drone, action)
                    .map_err(|e| format!("step{i}:{e}"))?
            } else if name == "dynamite" {
                let item = world
                    .catalogue
                    .item_id("dynamite")
                    .map_err(|e| e.to_string())?;
                world
                    .action(
                        drone,
                        SurfaceAction::UseItem {
                            item,
                            number: input["number"].as_i64().unwrap_or(1) as i32,
                        },
                    )
                    .map_err(|e| e.to_string())?
            } else if name == "measure" {
                world
                    .action(
                        drone,
                        SurfaceAction::Measure(input["direction"].as_i64().map(|_| direction)),
                    )
                    .map_err(|e| e.to_string())?
            } else {
                Outcome {
                    value: Value::None,
                    operations: if name == "place" {
                        world.action_ops
                    } else {
                        0.0
                    },
                    clear_spawned: false,
                    charges_power: true,
                }
            };
            if outcome.charges_power {
                world.consume_power_operations(outcome.operations);
            }
            if input["charge_time"].as_bool().unwrap_or(true) {
                let target = (world.clock.now + world.op_duration * outcome.operations).0;
                crate::verify_world::advance(&mut world, target).map_err(|e| e.to_string())?;
            }
            let value = match outcome.value {
                Value::None => Json::Null,
                Value::Bool(v) => json!(v),
                Value::Number(v) => json!(v),
                Value::Direction(v) => json!(v),
                Value::Position(p) => json!([p.x as f64, p.y as f64]),
                Value::Text(v) => json!(v),
                _ => return Err("unexpected_mining_result".into()),
            };
            json!({"value":value,"ops":bits(outcome.operations)})
        } else {
            crate::verify_world::action(&mut world, input).map_err(|e| format!("step{i}:{e}"))?
        };
        let state = snapshot_all(&world);
        let actual = json!({"outcome":outcome,"state":state});
        if let Some(diff) =
            crate::verify_world::difference(&format!("steps[{i}]"), &trace["steps"][i], &actual)
        {
            return Err(diff);
        }
        checks += 1;
    }
    Ok(checks)
}
pub fn generation(
    assets: &Path,
    binding: &Path,
    fixture: &Path,
    trace: &Path,
) -> std::result::Result<usize, String> {
    let read = |p: &Path| -> std::result::Result<Json, String> {
        serde_json::from_slice(&std::fs::read(p).map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())
    };
    let binding = read(binding)?;
    let binding = SourceBinding {
        asset_sha256: binding["asset_sha256"].as_str().unwrap().into(),
        unity_version: binding["unity_version"].as_str().unwrap().into(),
        game_hashes: serde_json::from_value(binding["game_hashes"].clone())
            .map_err(|e| e.to_string())?,
    };
    let catalogue = Catalogue::load(assets, &binding).map_err(|e| e.to_string())?;
    let fixture = read(fixture)?;
    let trace = read(trace)?;
    let size = Size {
        width: fixture["world_size"][0].as_i64().unwrap() as i32,
        height: fixture["world_size"][1].as_i64().unwrap() as i32,
    };
    let mut unlocks = Unlocks::new(fixture["installed_dlcs"].as_u64().unwrap_or(0) as u32);
    for name in fixture["unlocks"].as_array().unwrap() {
        let name = name.as_str().unwrap();
        let (name, level) = name
            .rsplit_once('_')
            .and_then(|(n, l)| l.parse::<i32>().ok().map(|l| (n, l)))
            .unwrap_or((name, 1));
        unlocks.set(name, level, &catalogue);
    }
    let mut terrain = Terrain::new(size);
    let mut controllers = Controllers::default();
    controllers.clear(unlocks.num("treasure_map", &catalogue));
    let noise = features::CachedNoise::default();
    let settings = generate::Generation {
        enabled: fixture["fully_generate"].as_bool().unwrap_or(true),
        ..Default::default()
    };
    let generator = generate::Generator {
        catalogue: &catalogue,
        unlocks: &unlocks,
        math: &crate::exact_math::FmaMath,
        noise: &noise,
        settings: &settings,
        ground_seed: trace["initial"]["ground_seed"].as_i64().unwrap() as i32,
    };
    let ensure = |terrain: &mut Terrain,
                  controllers: &mut Controllers,
                  depth: i32|
     -> std::result::Result<(), String> {
        let old = terrain.range();
        let index = depth.div_euclid(16);
        terrain.prepend_empty_to(index);
        if terrain.chunk(depth).is_none() {
            let chunk = generator
                .chunk(terrain, controllers, index)
                .map_err(|e| e.to_string())?;
            terrain.set_chunk(index, chunk, true);
            controllers.clear_old_pyramids(0);
        }
        if terrain.range() != old {
            let (start, count) = terrain.range();
            controllers
                .sweeper
                .chunks_changed(start * 16, (start + count as i32) * 16);
            controllers
                .mushrooms
                .chunks_changed(terrain, start * 16, (start + count as i32) * 16);
        }
        Ok(())
    };
    let starting = fixture["starting_chunk"].as_i64().unwrap_or(0) as i32;
    ensure(&mut terrain, &mut controllers, starting * 16)?;
    terrain.maximum_uncovered_depth = starting * 16;
    if starting == 0 {
        let grass = Ground::named(&catalogue, Name::GRASSLAND).map_err(|e| e.to_string())?;
        for y in 0..size.height {
            for x in 0..size.width {
                *terrain
                    .chunk_mut(0)
                    .unwrap()
                    .at_mut(Point::new(x, y, 0), size) = grass;
            }
        }
    }
    if let Some(diff) = difference(
        "initial.mining",
        &trace["initial"]["mining"],
        &snapshot(&terrain, &controllers),
    ) {
        return Err(diff);
    }
    let mut checks = 1;
    for (i, action) in fixture["actions"].as_array().unwrap().iter().enumerate() {
        if action["action"] != "ensure_chunk" {
            return Err("generation gate accepts ensure_chunk only".into());
        }
        ensure(
            &mut terrain,
            &mut controllers,
            action["number"].as_i64().unwrap() as i32,
        )?;
        if let Some(diff) = difference(
            &format!("steps[{i}].mining"),
            &trace["steps"][i]["state"]["mining"],
            &snapshot(&terrain, &controllers),
        ) {
            return Err(diff);
        }
        checks += 1;
    }
    Ok(checks)
}
