use crate::{
    ast::{Environment, Program, Word},
    ast_trace::{self, Record},
    parse::{self, Error},
    verify::Verification,
    verify_lexer::{number, units},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::BufRead,
};

pub fn verify(reader: impl BufRead) -> Result<Verification, String> {
    let mut lines = reader.lines();
    if lines
        .next()
        .transpose()
        .map_err(|e| e.to_string())?
        .as_deref()
        != Some("tfwr-parser-v1")
    {
        return Err("missing tfwr-parser-v1 header".into());
    }
    let mut result = Verification {
        assertions: 0,
        categories: BTreeMap::new(),
    };
    let mut current: Option<Result<Program, Error>> = None;
    let mut records: Vec<Record> = vec![];
    let mut record_index = 0;
    let mut status_seen = false;
    let mut semantic_seen = false;
    let mut rows = 0;
    let mut ended = false;
    for (index, line) in lines.enumerate() {
        if ended {
            return Err("unexpected data after corpus footer".into());
        }
        let line = line.map_err(|e| e.to_string())?;
        let fields: Vec<_> = line.split_whitespace().collect();
        let check = (|| -> Result<Option<&str>, String> {
            match fields.as_slice() {
                ["case", source] => {
                    if current.is_some() {
                        return Err("previous parser case not closed".into());
                    }
                    current = Some(parse::parse(&units(source)?, &Environment::default()));
                    records = match current.as_ref().unwrap() {
                        Ok(program) => ast_trace::records(program),
                        Err(_) => vec![],
                    };
                    record_index = 0;
                    status_seen = false;
                    semantic_seen = false;
                    Ok(None)
                }
                ["program", globals, variables, imports, functions] => {
                    if status_seen {
                        return Err("duplicate parser status".into());
                    }
                    let program = current
                        .as_ref()
                        .ok_or("program outside case")?
                        .as_ref()
                        .map_err(|e| format!("unexpected parse error {e:?}"))?;
                    let sorted = |names: &[Word]| -> BTreeSet<String> {
                        let names = names.iter().map(|name| program.words[*name].to_owned());
                        names.collect()
                    };
                    let defined = program.functions.iter().filter(|function| function.global);
                    let defined: Vec<_> = defined.map(|function| function.name).collect();
                    for (actual, expected) in [
                        (sorted(&program.globals), *globals),
                        (sorted(&program.variables), *variables),
                        (program.wildcard_modules.clone(), *imports),
                        (sorted(&defined), *functions),
                    ] {
                        let actual: Vec<_> = actual.into_iter().collect();
                        let text = actual.join("\u{1f}");
                        if text.encode_utf16().collect::<Vec<_>>() != units(expected)? {
                            return Err(format!("binding metadata mismatch: got {actual:?}"));
                        }
                    }
                    status_seen = true;
                    Ok(Some("parser_success"))
                }
                ["error", message, start, end] => {
                    if status_seen {
                        return Err("duplicate parser status".into());
                    }
                    let error = current
                        .as_ref()
                        .ok_or("error outside case")?
                        .as_ref()
                        .err()
                        .ok_or("expected parser error but parse succeeded")?;
                    if error.key.encode_utf16().collect::<Vec<_>>() != units(message)?
                        || error.start != number::<i32>(start)?
                        || error.end != number::<i32>(end)?
                    {
                        return Err(format!("parser error mismatch: got {error:?}"));
                    }
                    status_seen = true;
                    Ok(Some("parser_error"))
                }
                ["node", path, kind, start, end, payload] => {
                    if !status_seen {
                        return Err("node before parser status".into());
                    }
                    let record = records.get(record_index).ok_or("extra node expectation")?;
                    if record.path != *path
                        || record.kind != *kind
                        || record.start != number::<i32>(start)?
                        || record.end != number::<i32>(end)?
                        || record.payload != units(payload)?
                    {
                        return Err(format!("AST mismatch: got {record:?}"));
                    }
                    record_index += 1;
                    Ok(Some("parser_node"))
                }
                ["semantic_ok"] => {
                    if semantic_seen || !status_seen {
                        return Err("duplicate/early semantic result".into());
                    }
                    let program = current
                        .as_ref()
                        .ok_or("semantic outside case")?
                        .as_ref()
                        .map_err(|_| "semantic result for parse error")?;
                    parse::validate(program)
                        .map_err(|e| format!("unexpected semantic error {e:?}"))?;
                    semantic_seen = true;
                    Ok(Some("semantic_success"))
                }
                ["semantic_error", message, start, end] => {
                    if semantic_seen || !status_seen {
                        return Err("duplicate/early semantic result".into());
                    }
                    let program = current
                        .as_ref()
                        .ok_or("semantic outside case")?
                        .as_ref()
                        .map_err(|_| "semantic result for parse error")?;
                    let error = parse::validate(program)
                        .err()
                        .ok_or("expected semantic error but checks succeeded")?;
                    if error.key.encode_utf16().collect::<Vec<_>>() != units(message)?
                        || error.start != number::<i32>(start)?
                        || error.end != number::<i32>(end)?
                    {
                        return Err(format!("semantic error mismatch: got {error:?}"));
                    }
                    semantic_seen = true;
                    Ok(Some("semantic_error"))
                }
                ["case_end"] => {
                    if current.as_ref().is_some_and(|value| value.is_ok()) && !semantic_seen {
                        return Err("missing semantic result".into());
                    }
                    if current.take().is_none() || !status_seen || record_index != records.len() {
                        return Err("incomplete parser case".into());
                    }
                    Ok(None)
                }
                ["end", count] => {
                    if current.is_some() || rows != number::<usize>(count)? {
                        return Err("incomplete case or incorrect footer".into());
                    }
                    ended = true;
                    Ok(None)
                }
                _ => Err("unknown operation or incorrect field count".into()),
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
        || !["parser_success", "parser_error", "parser_node"]
            .iter()
            .all(|key| result.categories.contains_key(*key))
    {
        return Err("incomplete parser corpus".into());
    }
    Ok(result)
}
