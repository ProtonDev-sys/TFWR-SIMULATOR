//! Original-coroutine language fixture. Deliberately supplies no farm, approximate
//! formatting, transcendental math, or cultural collation to hide missing ports.
use crate::{
    ast, ast_trace,
    random::MonoRandom,
    value::{Collation, Heap, Value, ValueError, ValueFormatter},
    verify::Verification,
    verify_lexer::{number, units},
    vm::{Host, Request, Thread, Vm},
};
use std::{collections::BTreeMap, io::BufRead};

pub(crate) struct FixtureHost;
impl Collation for FixtureHost {
    fn compare(&self, _: &[u16], _: &[u16]) -> crate::value::Result<i32> {
        Err(ValueError::new("unsupported_mono_collation"))
    }
}
impl ValueFormatter for FixtureHost {
    fn number(&self, _: f64) -> crate::value::Result<Vec<u16>> {
        Err(ValueError::new("unsupported_numeric_format"))
    }
    fn general_number(&self, _: f64) -> crate::value::Result<Vec<u16>> {
        Err(ValueError::new("unsupported_numeric_format"))
    }
    fn resource(&self, _: u8, _: u32) -> crate::value::Result<Vec<u16>> {
        Err(ValueError::new("unsupported_fixture_resource"))
    }
}
impl Host for FixtureHost {
    fn resource_value(&self, _: &str, _: &str, _: &mut Heap) -> crate::value::Result<Value> {
        Err(ValueError::new("unsupported_fixture_resource"))
    }
    fn constant_bag(&self, name: &str, heap: &mut Heap) -> crate::value::Result<Value> {
        let fields = heap.new_store();
        Ok(heap.alloc(crate::value::Object::Bag {
            name: name.into(),
            fields,
            hidden: None,
        }))
    }
    fn pow(&self, _: f64, _: f64) -> crate::value::Result<f64> {
        Err(ValueError::new("unsupported_exact_pow"))
    }
    fn output(&mut self, _: &[u16]) -> crate::value::Result<()> {
        Err(ValueError::new("unsupported_fixture_output"))
    }
}
fn bits(text: &str) -> Result<u64, String> {
    u64::from_str_radix(text, 16).map_err(|e| e.to_string())
}
fn string(text: &str) -> Result<String, String> {
    String::from_utf16(&units(text)?).map_err(|e| e.to_string())
}
fn side_effect(thread: &Thread) -> Result<u8, String> {
    let Some(request) = &thread.request else {
        return Ok(0);
    };
    Ok(match request.name {
        "$terminated" => 34,
        "$error" => 35,
        "move" => 5,
        "can_harvest" => 2,
        _ => {
            return Err(format!(
                "fixture effect mapping not supplied: {}",
                request.name
            ));
        }
    })
}

pub fn verify(reader: impl BufRead) -> Result<Verification, String> {
    let mut lines = reader.lines();
    let header = lines.next().transpose().map_err(|e| e.to_string())?;
    let current_rules = match header.as_deref() {
        Some("tfwr-vm-v1") => false,
        Some("tfwr-vm-v2") => true,
        _ => return Err("missing tfwr-vm corpus header".into()),
    };
    let mut result = Verification {
        assertions: 0,
        categories: BTreeMap::new(),
    };
    let mut vm: Option<Vm> = None;
    let mut thread: Option<Thread> = None;
    let mut step_open = false;
    let mut expected_globals: Vec<(String, bool, String)> = vec![];
    let mut global_index = 0;
    let mut error_seen = false;
    let mut rows = 0;
    let mut ended = false;
    for (index, line) in lines.enumerate() {
        if ended {
            return Err("data after VM corpus footer".into());
        }
        let line = line.map_err(|e| e.to_string())?;
        let fields: Vec<_> = line.split_whitespace().collect();
        let check = (|| -> Result<Option<&str>, String> {
            match fields.as_slice() {
                ["case", source, seed] => {
                    if vm.is_some() {
                        return Err("previous VM case not closed".into());
                    }
                    let mut machine = Vm::new(
                        BTreeMap::from([("entry".into(), units(source)?)]),
                        ast::Environment::default(),
                    );
                    machine.current_game_rules = current_rules;
                    let mut root_random = MonoRandom::new(number(seed)?);
                    let state = machine
                        .start("entry", MonoRandom::new(root_random.next_i32()), 0.0, 0)
                        .map_err(|e| format!("VM start {e:?}"))?;
                    vm = Some(machine);
                    thread = Some(state);
                    Ok(None)
                }
                [
                    "step",
                    target,
                    ops,
                    is_static,
                    effect,
                    calls,
                    kind,
                    start,
                    end,
                    shape,
                ] => {
                    if step_open {
                        return Err("previous VM step not closed".into());
                    }
                    let machine = vm.as_mut().ok_or("step outside case")?;
                    let state = thread.as_mut().unwrap();
                    if let Err(error) =
                        machine.step(state, f64::from_bits(bits(target)?), &mut FixtureHost)
                    {
                        state.error = Some(error);
                        state.request = Some(Request {
                            name: "$error",
                            code: crate::ast::builtin::ERROR,
                            arguments: vec![],
                        });
                    }
                    machine
                        .collect([&*state], &[])
                        .map_err(|e| format!("VM tracing at checkpoint: {e:?}"))?;
                    let current = state
                        .active
                        .current
                        .map(|location| {
                            let program = &machine.codes[location.module as usize].program;
                            let node = &program.nodes[location.node];
                            let (kind, _) = ast_trace::details(program, &node.form);
                            (kind, node.start, node.end)
                        })
                        .unwrap_or(("-", -1, -1));
                    let actual_shape = machine
                        .heap
                        .graph_shape(state.active.value)
                        .map_err(|e| format!("return graph {e:?}"))?;
                    if state.op_count.to_bits() != bits(ops)?
                        || state.active.is_static != (number::<u8>(is_static)? != 0)
                        || side_effect(state)? != number::<u8>(effect)?
                        || state.active.calls.len() != number::<usize>(calls)?
                        || current.0 != *kind
                        || current.1 != number::<i32>(start)?
                        || current.2 != number::<i32>(end)?
                        || actual_shape != string(shape)?
                    {
                        return Err(format!(
                            "VM checkpoint mismatch: ops={:?}, static={}, effect={}, calls={}, current={current:?}, return={actual_shape}, error={:?}",
                            state.op_count,
                            state.active.is_static,
                            side_effect(state)?,
                            state.active.calls.len(),
                            state.error
                        ));
                    }
                    let globals = machine.scopes[state.active.globals as usize].fields;
                    let program = &machine.codes[0].program;
                    let variables: std::collections::BTreeSet<&str> = program
                        .variables
                        .iter()
                        .map(|name| &program.words[*name])
                        .collect();
                    expected_globals = machine
                        .heap
                        .store(globals)
                        .fields()
                        .filter(|binding| {
                            variables.contains(machine.heap.symbol_name(binding.symbol))
                        })
                        .map(|binding| {
                            Ok((
                                machine.heap.symbol_name(binding.symbol).to_owned(),
                                binding.is_static,
                                machine
                                    .heap
                                    .graph_shape(binding.value)
                                    .map_err(|e| e.key.to_string())?,
                            ))
                        })
                        .collect::<Result<_, String>>()?;
                    expected_globals.sort_by(|a, b| a.0.cmp(&b.0));
                    global_index = 0;
                    step_open = true;
                    error_seen = false;
                    Ok(Some("vm_step"))
                }
                ["global", name, is_static, shape] => {
                    if !step_open {
                        return Err("global outside step".into());
                    }
                    let expected = expected_globals
                        .get(global_index)
                        .ok_or("extra global expectation")?;
                    let actual = (string(name)?, number::<u8>(is_static)? != 0, string(shape)?);
                    if *expected != actual {
                        return Err(format!(
                            "global mismatch: expected capture {actual:?}, got {expected:?}"
                        ));
                    }
                    global_index += 1;
                    Ok(Some("vm_global"))
                }
                ["runtime_error", key] => {
                    if !step_open || error_seen {
                        return Err("duplicate/early runtime error".into());
                    }
                    let state = thread.as_ref().unwrap();
                    let actual = state.error.as_ref().map(|e| e.key).unwrap_or("");
                    if actual != string(key)? {
                        return Err(format!(
                            "expected runtime error {:?}, got {actual}",
                            string(key)?
                        ));
                    }
                    error_seen = true;
                    Ok(Some("vm_error"))
                }
                ["step_end"] => {
                    if !step_open
                        || global_index != expected_globals.len()
                        || thread.as_ref().unwrap().error.is_some() != error_seen
                    {
                        return Err("incomplete VM step".into());
                    }
                    step_open = false;
                    Ok(None)
                }
                ["case_end"] => {
                    if step_open || vm.is_none() || thread.as_ref().unwrap().request.is_none() {
                        return Err("incomplete VM case".into());
                    }
                    vm = None;
                    thread = None;
                    Ok(None)
                }
                ["end", count] => {
                    if vm.is_some() || rows != number::<usize>(count)? {
                        return Err("incomplete VM capture/footer mismatch".into());
                    }
                    ended = true;
                    Ok(None)
                }
                _ => Err("unknown VM operation or incorrect field count".into()),
            }
        })();
        match check {
            Ok(Some(category)) => {
                result.assertions += 1;
                *result.categories.entry(category.into()).or_default() += 1;
            }
            Ok(None) => (),
            Err(error) => return Err(format!("line {} ({line}): {error}", index + 2)),
        }
        if !ended {
            rows += 1;
        }
    }
    if !ended
        || !["vm_step", "vm_global", "vm_error"]
            .iter()
            .all(|key| result.categories.contains_key(*key))
    {
        return Err("incomplete VM corpus".into());
    }
    Ok(result)
}
