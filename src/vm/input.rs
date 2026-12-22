//! Initial simulation values. Each global receives a separate native-style copy
//! map: aliases and cycles survive within one root, but mutable objects shared by
//! different input globals become independent copies.
//!
//! JSON primitives and arrays follow the original headless Worker.Py adapter.
//! Plain objects extend it as string-keyed dictionaries. Explicit objects use
//! `$type`: list/tuple/set (`items`), dict (`entries` pairs), range (`end`, optional
//! `start`/`step`), resource (`bag`/`name`), number (`bits`: 16 hexadecimal digits),
//! string (`units`: UTF-16 integers), or direction (`index`: 0 through 3).
//! Containers accept a string `$id`;
//! singleton `{"$ref":"id"}` objects reference them, including forward references.
//! No function, module, drone, internal null, executable code or host object can
//! be constructed through this boundary.

use super::{Heap, Host, Object, Result, Thread, Value, ValueError, Vm};
use serde_json::{Map, Value as Json};
use std::collections::{HashMap, HashSet};

const MAX_DEPTH: usize = 256;

fn invalid() -> ValueError {
    ValueError::new("invalid_initial_globals")
}
fn depth_check(depth: usize) -> Result<()> {
    if depth > MAX_DEPTH {
        Err(ValueError::new("initial_globals_too_deep"))
    } else {
        Ok(())
    }
}
fn fields(map: &Map<String, Json>, allowed: &[&str]) -> Result<()> {
    if map.keys().all(|key| allowed.contains(&key.as_str())) {
        Ok(())
    } else {
        Err(invalid())
    }
}
fn text<'a>(map: &'a Map<String, Json>, key: &str) -> Result<&'a str> {
    map.get(key).and_then(Json::as_str).ok_or_else(invalid)
}
fn items<'a>(map: &'a Map<String, Json>, key: &str) -> Result<&'a Vec<Json>> {
    map.get(key).and_then(Json::as_array).ok_or_else(invalid)
}
fn bits(map: &Map<String, Json>) -> Result<f64> {
    fields(map, &["$type", "bits"])?;
    let raw = text(map, "bits")?;
    if raw.len() != 16 || !raw.bytes().all(|c| c.is_ascii_hexdigit()) {
        return Err(invalid());
    }
    let bits = u64::from_str_radix(raw, 16).map_err(|_| invalid())?;
    Ok(Value::canonical(f64::from_bits(bits)))
}
fn number(value: &Json) -> Result<f64> {
    match value {
        Json::Number(value) => value.as_f64().ok_or_else(invalid),
        Json::Object(map) if map.get("$type").and_then(Json::as_str) == Some("number") => bits(map),
        _ => Err(invalid()),
    }
}
fn units(map: &Map<String, Json>) -> Result<Vec<u16>> {
    fields(map, &["$type", "units"])?;
    items(map, "units")?
        .iter()
        .map(|value| {
            value
                .as_u64()
                .and_then(|value| u16::try_from(value).ok())
                .ok_or_else(invalid)
        })
        .collect()
}
fn direction(map: &Map<String, Json>) -> Result<Value> {
    fields(map, &["$type", "index"])?;
    let index = map
        .get("index")
        .and_then(Json::as_u64)
        .ok_or_else(invalid)?;
    if index >= crate::world::Direction::ALL.len() as u64 {
        return Err(invalid());
    }
    Ok(Value::Direction(index as u8))
}

struct Decoder<'a, 'h, H> {
    heap: &'h mut Heap,
    host: &'h H,
    definitions: HashMap<String, (&'a Json, Value)>,
    references: HashSet<String>,
    filling: HashSet<String>,
    filled: HashSet<String>,
}
impl<'a, H: Host> Decoder<'a, '_, H> {
    fn empty(&mut self, kind: &str) -> Value {
        match kind {
            "list" => self.heap.list(vec![]),
            "tuple" => self.heap.tuple(vec![]),
            "set" => self.heap.set(),
            "dict" => self.heap.dict(),
            _ => unreachable!(),
        }
    }
    /// Validate the full document and allocate IDs before interpreting any refs.
    fn declare(&mut self, input: &'a Json, depth: usize) -> Result<()> {
        depth_check(depth)?;
        match input {
            Json::Number(value) => {
                value.as_f64().ok_or_else(invalid)?;
            }
            Json::Array(values) => {
                for value in values {
                    self.declare(value, depth + 1)?;
                }
            }
            Json::Object(map) => {
                if map.contains_key("$ref") {
                    fields(map, &["$ref"])?;
                    self.references.insert(text(map, "$ref")?.into());
                } else if map.contains_key("$type") {
                    let kind = text(map, "$type")?;
                    match kind {
                        "list" | "tuple" | "set" | "dict" => {
                            fields(
                                map,
                                &[
                                    "$type",
                                    "$id",
                                    if kind == "dict" { "entries" } else { "items" },
                                ],
                            )?;
                            if let Some(id) = map.get("$id") {
                                let id = id.as_str().ok_or_else(invalid)?;
                                if self.definitions.contains_key(id) {
                                    return Err(ValueError::new("duplicate_global_reference"));
                                }
                                let value = self.empty(kind);
                                self.definitions.insert(id.into(), (input, value));
                            }
                            if kind == "dict" {
                                for pair in items(map, "entries")? {
                                    let pair = pair
                                        .as_array()
                                        .filter(|pair| pair.len() == 2)
                                        .ok_or_else(invalid)?;
                                    self.declare(&pair[0], depth + 1)?;
                                    self.declare(&pair[1], depth + 1)?;
                                }
                            } else {
                                for item in items(map, "items")? {
                                    self.declare(item, depth + 1)?;
                                }
                            }
                        }
                        "number" => {
                            bits(map)?;
                        }
                        "string" => {
                            units(map)?;
                        }
                        "direction" => {
                            direction(map)?;
                        }
                        "resource" => {
                            fields(map, &["$type", "bag", "name"])?;
                            self.host.resource_value(
                                text(map, "bag")?,
                                text(map, "name")?,
                                self.heap,
                            )?;
                        }
                        "range" => {
                            fields(map, &["$type", "start", "end", "step"])?;
                            number(map.get("end").ok_or_else(invalid)?)?;
                            for key in ["start", "step"] {
                                if let Some(value) = map.get(key) {
                                    number(value)?;
                                }
                            }
                        }
                        _ => return Err(invalid()),
                    }
                } else {
                    if map.contains_key("$id") {
                        return Err(invalid());
                    }
                    for value in map.values() {
                        self.declare(value, depth + 1)?;
                    }
                }
            }
            Json::Null | Json::Bool(_) | Json::String(_) => (),
        }
        Ok(())
    }
    fn identified(&mut self, id: &str, depth: usize) -> Result<Value> {
        depth_check(depth)?;
        let (definition, value) = *self
            .definitions
            .get(id)
            .ok_or_else(|| ValueError::new("invalid_global_reference"))?;
        if self.filled.contains(id) || self.filling.contains(id) {
            return Ok(value);
        }
        self.filling.insert(id.into());
        self.fill(value, definition.as_object().unwrap(), depth + 1)?;
        self.filling.remove(id);
        self.filled.insert(id.into());
        Ok(value)
    }
    fn key(&self, key: Value, path: &mut HashSet<crate::value::ObjId>, depth: usize) -> Result<()> {
        depth_check(depth)?;
        self.heap.ensure_key(key)?;
        if let Some(Object::Tuple(values)) = self.heap.get(key) {
            let id = key.object().unwrap();
            if !path.insert(id)
                || self
                    .filling
                    .iter()
                    .any(|name| self.definitions[name].1 == key)
            {
                return Err(ValueError::new("invalid_global_key_cycle"));
            }
            for value in values.iter() {
                self.key(*value, path, depth + 1)?;
            }
            path.remove(&id);
        }
        Ok(())
    }
    fn fill(&mut self, value: Value, map: &'a Map<String, Json>, depth: usize) -> Result<()> {
        depth_check(depth)?;
        match text(map, "$type")? {
            "list" | "tuple" => {
                let values = items(map, "items")?
                    .iter()
                    .map(|item| self.build(item, depth + 1))
                    .collect::<Result<Vec<_>>>()?;
                match self.heap.get_mut(value).unwrap() {
                    Object::List(elements) => *elements = values.into(),
                    Object::Tuple(elements) => *elements = values.into(),
                    _ => unreachable!(),
                }
            }
            "set" => {
                for item in items(map, "items")? {
                    let key = self.build(item, depth + 1)?;
                    self.key(key, &mut HashSet::new(), 0)?;
                    self.heap.set_insert(value, key)?;
                }
            }
            "dict" => {
                for pair in items(map, "entries")? {
                    let pair = pair.as_array().unwrap();
                    let key = self.build(&pair[0], depth + 1)?;
                    let item = self.build(&pair[1], depth + 1)?;
                    self.key(key, &mut HashSet::new(), 0)?;
                    self.heap.dict_insert(value, key, item)?;
                }
            }
            _ => unreachable!(),
        }
        Ok(())
    }
    fn build(&mut self, input: &'a Json, depth: usize) -> Result<Value> {
        depth_check(depth)?;
        Ok(match input {
            Json::Null => Value::None,
            Json::Bool(value) => Value::Bool(*value),
            Json::Number(value) => Value::Number(value.as_f64().unwrap()),
            Json::String(value) => self.heap.string(value),
            Json::Array(values) => {
                let values = values
                    .iter()
                    .map(|value| self.build(value, depth + 1))
                    .collect::<Result<Vec<_>>>()?;
                self.heap.list(values)
            }
            Json::Object(map) => {
                if let Some(reference) = map.get("$ref") {
                    self.identified(reference.as_str().unwrap(), depth + 1)?
                } else if let Some(id) = map.get("$id") {
                    self.identified(id.as_str().unwrap(), depth + 1)?
                } else if let Some(kind) = map.get("$type") {
                    match kind.as_str().unwrap() {
                        "list" | "tuple" | "set" | "dict" => {
                            let value = self.empty(kind.as_str().unwrap());
                            self.fill(value, map, depth + 1)?;
                            value
                        }
                        "number" => Value::Number(bits(map)?),
                        "string" => self.heap.text(units(map)?),
                        "direction" => direction(map)?,
                        "resource" => self.host.resource_value(
                            text(map, "bag")?,
                            text(map, "name")?,
                            self.heap,
                        )?,
                        "range" => self.heap.range(
                            map.get("start").map(number).transpose()?.unwrap_or(0.0),
                            number(&map["end"])?,
                            map.get("step").map(number).transpose()?.unwrap_or(1.0),
                        )?,
                        _ => unreachable!(),
                    }
                } else {
                    let value = self.heap.dict();
                    for (key, item) in map {
                        let key = self.heap.string(key);
                        let item = self.build(item, depth + 1)?;
                        self.heap.dict_insert(value, key, item)?;
                    }
                    value
                }
            }
        })
    }
}

impl Vm {
    /// Initialize globals before the thread executes. Validation and copying finish
    /// before namespace writes, so a rejected input never partly installs globals.
    pub fn initialize_globals(
        &mut self,
        thread: &mut Thread,
        globals: &Map<String, Json>,
        host: &impl Host,
    ) -> Result<()> {
        let store = self
            .scopes
            .get(thread.active.globals as usize)
            .filter(|scope| scope.live)
            .ok_or_else(|| ValueError::new("error_invalid_scope_handle"))?
            .fields;
        let roots = {
            let mut decoder = Decoder {
                heap: &mut self.heap,
                host,
                definitions: HashMap::new(),
                references: HashSet::new(),
                filling: HashSet::new(),
                filled: HashSet::new(),
            };
            for value in globals.values() {
                decoder.declare(value, 0)?;
            }
            if decoder
                .references
                .iter()
                .any(|id| !decoder.definitions.contains_key(id))
            {
                return Err(ValueError::new("invalid_global_reference"));
            }
            globals
                .values()
                .map(|value| decoder.build(value, 0))
                .collect::<Result<Vec<_>>>()?
        };
        let copied = roots
            .iter()
            .map(|root| self.copy_values(&[*root]).map(|copy| copy[0]))
            .collect::<Result<Vec<_>>>()?;
        for (name, value) in globals.keys().zip(copied) {
            self.heap.store_set(store, name.clone(), value, false);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ast::Environment, random::MonoRandom, verify_vm::FixtureHost};
    fn setup() -> (Vm, Thread) {
        let mut vm = Vm::new(
            std::collections::BTreeMap::from([("entry".into(), "pass\n".encode_utf16().collect())]),
            Environment::default(),
        );
        let thread = vm.start("entry", MonoRandom::new(1), 0.0, 0).unwrap();
        (vm, thread)
    }
    fn global(vm: &Vm, thread: &Thread, name: &str) -> Value {
        let (value, is_static) = vm
            .heap
            .store_get(vm.scopes[thread.active.globals as usize].fields, name)
            .unwrap();
        assert!(!is_static);
        value
    }
    #[test]
    fn primitives_lists_and_exact_scalar_tags() {
        let (mut vm, mut thread) = setup();
        let inputs = serde_json::json!({"a":[null,true,42,"😀"],"n":{"$type":"number","bits":"8000000000000000"},"s":{"$type":"string","units":[55296,0,56320]},"r":{"$type":"range","end":7,"step":2}});
        vm.initialize_globals(&mut thread, inputs.as_object().unwrap(), &FixtureHost)
            .unwrap();
        let Some(Object::List(values)) = vm.heap.get(global(&vm, &thread, "a")) else {
            panic!()
        };
        assert_eq!(
            values[..3],
            [Value::None, Value::Bool(true), Value::Number(42.)]
        );
        assert_eq!(
            vm.heap.string_units(values[3]).unwrap(),
            vec![0xd83d, 0xde00]
        );
        assert_eq!(
            global(&vm, &thread, "n").number().unwrap().to_bits(),
            1_u64 << 63
        );
        assert_eq!(
            vm.heap.string_units(global(&vm, &thread, "s")).unwrap(),
            vec![55296, 0, 56320]
        );
        assert_eq!(vm.heap.count(global(&vm, &thread, "r")).unwrap(), 4);
        assert_eq!(thread.op_count, 0.0);
    }
    #[test]
    fn forward_references_cycles_and_fresh_map_for_each_global() {
        let (mut vm, mut thread) = setup();
        let inputs = serde_json::json!({"a":{"$ref":"cycle"},"b":{"$type":"list","$id":"cycle","items":[{"$ref":"cycle"},{"$type":"list","$id":"leaf","items":[1]},{"$ref":"leaf"}]}});
        vm.initialize_globals(&mut thread, inputs.as_object().unwrap(), &FixtureHost)
            .unwrap();
        let a = global(&vm, &thread, "a");
        let b = global(&vm, &thread, "b");
        assert_ne!(a, b);
        let Some(Object::List(left)) = vm.heap.get(a) else {
            panic!()
        };
        let left = left.clone();
        let Some(Object::List(right)) = vm.heap.get(b) else {
            panic!()
        };
        let right = right.clone();
        assert_eq!(left[0], a);
        assert_eq!(right[0], b);
        assert_eq!(left[1], left[2]);
        assert_eq!(right[1], right[2]);
        assert_ne!(left[1], right[1]);
        vm.heap.append(left[1], Value::Number(2.)).unwrap();
        assert_eq!(vm.heap.count(right[1]).unwrap(), 1);
        vm.collect([&thread], &[]).unwrap();
        assert_eq!(vm.heap.count(a).unwrap(), 3);
        assert_eq!(vm.heap.count(b).unwrap(), 3);
    }
    #[test]
    fn dictionaries_sets_tuples_and_duplicate_numeric_keys() {
        let (mut vm, mut thread) = setup();
        let inputs = serde_json::json!({"d":{"$type":"dict","entries":[[true,"first"],[1,"second"],[{"$type":"tuple","items":[2,3]},4]]},"s":{"$type":"set","items":[1,true,2]},"plain":{"key":[5]}});
        vm.initialize_globals(&mut thread, inputs.as_object().unwrap(), &FixtureHost)
            .unwrap();
        let d = global(&vm, &thread, "d");
        assert_eq!(vm.heap.count(d).unwrap(), 2);
        assert_eq!(
            vm.heap
                .string_units(vm.heap.dict_get(d, Value::Bool(true)).unwrap().unwrap())
                .unwrap(),
            "second".encode_utf16().collect::<Vec<_>>()
        );
        assert_eq!(vm.heap.count(global(&vm, &thread, "s")).unwrap(), 2);
        assert_eq!(vm.heap.count(global(&vm, &thread, "plain")).unwrap(), 1);
    }
    #[test]
    fn invalid_inputs_never_partly_install_globals() {
        for bad in [
            serde_json::json!({"$ref":"missing"}),
            serde_json::json!({"$type":"function","source":"pass"}),
            serde_json::json!({"$type":"list","items":[],"source":"pass"}),
            serde_json::json!({"$type":"string","units":[65536]}),
            serde_json::json!({"$type":"direction","index":4}),
            serde_json::json!({"$type":"direction","index":-1}),
            serde_json::json!({"$type":"direction","index":0,"extra":true}),
            serde_json::json!({"$type":"range","end":2,"step":0}),
            serde_json::json!({"$type":"dict","entries":[[[],1]]}),
            serde_json::json!({"$type":"set","items":[{"$type":"tuple","$id":"t","items":[{"$ref":"t"}]}]}),
        ] {
            let (mut vm, mut thread) = setup();
            let inputs = serde_json::json!({"valid":1,"bad":bad});
            assert!(
                vm.initialize_globals(&mut thread, inputs.as_object().unwrap(), &FixtureHost)
                    .is_err()
            );
            assert!(
                vm.heap
                    .store_get(vm.scopes[thread.active.globals as usize].fields, "valid")
                    .is_none()
            );
        }
    }
}
