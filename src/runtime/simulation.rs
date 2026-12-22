//! Marshal an ordinary root's simulate() request at the committed scheduler effect.
use crate::{
    ast::BAGS,
    board::RESET_UNLOCKS,
    numeric::mono_i32,
    stock::Stock,
    surface::World,
    value::{Heap, Is, ObjId, Object, Value, ValueError},
};
use serde_json::{Map, Value as Json, json};
use std::collections::HashSet;

pub(crate) struct Call {
    pub entry: String,
    pub unlocks: Vec<String>,
    pub items: Stock,
    pub globals: Map<String, Json>,
    pub seed: i32,
    pub scale: f64,
}

fn text(heap: &Heap, value: Value) -> Result<String, String> {
    String::from_utf16(
        heap.string_view(value)
            .ok_or("expected a string")?
            .as_slice(),
    )
    .map_err(|_| "unrepresentable simulate() name".into())
}

impl Call {
    pub fn read(world: &World, heap: &Heap, args: &[Value]) -> Result<Self, String> {
        let invalid = |error: ValueError| error.key.to_owned();
        let [entry, levels, stock, bindings, seed, speed] = *args else {
            return Err("error_wrong_args".into());
        };
        let mut unlocks: Vec<_> = RESET_UNLOCKS.iter().map(|s| s.to_string()).collect();
        let mut iter = heap.iterator(levels).map_err(invalid)?;
        let dict = matches!(heap.get(levels), Some(Object::Dict(_)));
        while let Some(key) = heap.next(&mut iter).map_err(invalid)? {
            let (unlock, tuple_level) = match heap.get(key) {
                Some(Object::Tuple(values)) if values.len() == 2 => (values[0], values[1].number()),
                _ => (key, None),
            };
            let Some((3, index)) = unlock.resource() else {
                return Err("error_invalid_sim_unlocks".into());
            };
            let name = &world.catalogue.unlock_order[index as usize];
            let max = world.catalogue.unlocks[name].max_level;
            let level = if dict {
                let n = heap
                    .dict_get(levels, key)
                    .map_err(invalid)?
                    .and_then(Value::number)
                    .ok_or("error_invalid_sim_unlocks")?;
                if (0.0..1.0).contains(&n) {
                    continue;
                }
                if n < 0.0 || n > f64::from(max) {
                    f64::from(max)
                } else {
                    n
                }
            } else {
                tuple_level.map_or(f64::from(max), f64::trunc)
            };
            unlocks.push(name.clone());
            if tuple_level.is_some() || max > 1 {
                unlocks.push(format!("{name}_{}", crate::format::general(level)));
            }
        }
        let mut items = Stock::empty(world.catalogue.items.len());
        let mut iter = heap.iterator(stock).map_err(invalid)?;
        while let Some(key) = heap.next(&mut iter).map_err(invalid)? {
            let Some((0, index)) = key.resource() else {
                return Err("error_invalid_sim_items".into());
            };
            let amount = heap
                .dict_get(stock, key)
                .map_err(invalid)?
                .and_then(Value::number)
                .ok_or("error_invalid_sim_items")?;
            if !amount.is_finite() {
                return Err("unsupported non-finite simulation stock".into());
            }
            items.add_item(index as usize, crate::stock::math_max(0.0, amount));
        }
        let mut globals = Map::new();
        let mut encoded = HashSet::new();
        let mut iter = heap.iterator(bindings).map_err(invalid)?;
        while let Some(key) = heap.next(&mut iter).map_err(invalid)? {
            let value = heap
                .dict_get(bindings, key)
                .map_err(invalid)?
                .ok_or("error_invalid_sim_globals")?;
            globals.insert(
                text(heap, key)?,
                encode(world, heap, value, &mut encoded, 0)?,
            );
        }
        let speed = speed.number().ok_or("error_wrong_args")?;
        let scale = if !(0.0..=1_000_000.0).contains(&speed) {
            1_000_000.0
        } else {
            speed.max(0.01)
        };
        Ok(Self {
            entry: text(heap, entry)?,
            unlocks,
            items,
            globals,
            seed: mono_i32(seed.number().ok_or("error_wrong_args")?),
            scale,
        })
    }
}

fn number(value: f64) -> Json {
    json!({"$type":"number","bits":format!("{:016x}",value.to_bits())})
}

fn encode(
    world: &World,
    heap: &Heap,
    value: Value,
    seen: &mut HashSet<ObjId>,
    depth: usize,
) -> Result<Json, String> {
    if depth > 64 {
        return Err("simulation global exceeds graph depth".into());
    }
    if let Some((category, index)) = value.resource() {
        if matches!(value.kind(), Is::Ground { variant, .. } if variant != 0) {
            return Err("unsupported simulation ground variant".into());
        }
        let c = &world.catalogue;
        let i = index as usize;
        let name = match category {
            0 => &c.items[i].name,
            1 => &c.entity_order[i],
            2 => &c.ground_order[i],
            3 => &c.unlock_order[i],
            4 => &c.board_order[i],
            5 => &c.hat_order[i],
            _ => return Err("unsupported simulation resource".into()),
        };
        return Ok(json!({"$type":"resource","bag":BAGS[category as usize],"name":name}));
    }
    if let Some(s) = heap.string_view(value) {
        return Ok(json!({"$type":"string","units":s.as_slice()}));
    }
    match value.kind() {
        Is::None => return Ok(Json::Null),
        Is::Number(n) => return Ok(number(n)),
        Is::Bool(b) => return Ok(Json::Bool(b)),
        Is::Direction(index) => return Ok(json!({"$type":"direction","index":index})),
        _ => {}
    }
    let id = value.object().ok_or("unsupported simulation global")?;
    let object = heap.get(value).ok_or("missing simulation global")?;
    if let Object::Range(r) = object {
        let (start, end, step) = r.parameters();
        return Ok(
            json!({"$type":"range","start":number(start),"end":number(end),"step":number(step)}),
        );
    }
    if !seen.insert(id) {
        return Ok(json!({"$ref":id.0.to_string()}));
    }
    let mut nested = |v| encode(world, heap, v, seen, depth + 1);
    match object {
        Object::List(_) | Object::Tuple(_) => {
            let items = object
                .elements()
                .unwrap_or_default()
                .iter()
                .copied()
                .map(nested)
                .collect::<Result<Vec<_>, _>>()?;
            Ok(
                json!({"$type":if matches!(object,Object::List(_)){"list"}else{"tuple"},"$id":id.0.to_string(),"items":items}),
            )
        }
        Object::Dict(_) | Object::Set(_) => {
            let mut items = vec![];
            let snapshot = heap
                .table_snapshot_v1(value)
                .map_err(|e| e.key.to_owned())?;
            let dict = matches!(object, Object::Dict(_));
            for row in snapshot.entries.into_iter().flatten() {
                let key = nested(row.key)?;
                items.push(if dict {
                    json!([key, nested(row.value)?])
                } else {
                    key
                });
            }
            Ok(if dict {
                json!({"$type":"dict","$id":id.0.to_string(),"entries":items})
            } else {
                json!({"$type":"set","$id":id.0.to_string(),"items":items})
            })
        }
        _ => Err("unsupported simulation global".into()),
    }
}
