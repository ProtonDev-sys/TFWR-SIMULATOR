use crate::{
    lexer::{self, Tokens},
    verify::Verification,
};
use std::{collections::BTreeMap, io::BufRead, str::FromStr};

pub(crate) fn number<T: FromStr>(text: &str) -> Result<T, String> {
    text.parse().map_err(|_| format!("invalid number {text:?}"))
}

pub(crate) fn units(text: &str) -> Result<Vec<u16>, String> {
    if text == "-" {
        return Ok(Vec::new());
    }
    if !text.len().is_multiple_of(4) || !text.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err("invalid UTF-16 hexadecimal text".into());
    }
    (0..text.len())
        .step_by(4)
        .map(|index| u16::from_str_radix(&text[index..index + 4], 16).map_err(|e| e.to_string()))
        .collect()
}

pub fn verify(reader: impl BufRead) -> Result<Verification, String> {
    let mut lines = reader.lines();
    if lines
        .next()
        .transpose()
        .map_err(|e| e.to_string())?
        .as_deref()
        != Some("tfwr-lexer-v1")
    {
        return Err("missing tfwr-lexer-v1 header".into());
    }
    let mut result = Verification {
        assertions: 0,
        categories: BTreeMap::new(),
    };
    // The tokens of a case, with their own text.
    let mut current: Option<Vec<(u8, usize, Vec<u16>)>> = None;
    let mut token_index = 0;
    let mut character_count = 0;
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
                ["unicode", unit, expected] => {
                    let unit = number::<u16>(unit)?;
                    if unit as usize != character_count
                        || lexer::character_flags(unit) != number::<u8>(expected)?
                    {
                        return Err(format!(
                            "Unicode classification/order mismatch for {unit:04X}"
                        ));
                    }
                    character_count += 1;
                    Ok(Some("unicode"))
                }
                ["case", code, unknown, count, end] => {
                    if current.is_some() {
                        return Err("previous case not closed".into());
                    }
                    let code = units(code)?;
                    let code = lexer::normalize(&code);
                    let mut tokens = Tokens::new(&code);
                    let found: Vec<_> = tokens
                        .by_ref()
                        .map(|token| (token.kind as u8, token.start, token.value.to_vec()))
                        .collect();
                    if tokens.unknown != (number::<u8>(unknown)? != 0)
                        || found.len() != number::<usize>(count)?
                        || tokens.last_index != number::<usize>(end)?
                    {
                        return Err(format!(
                            "case header mismatch: got unknown={}, count={}, end={}",
                            tokens.unknown,
                            found.len(),
                            tokens.last_index
                        ));
                    }
                    current = Some(found);
                    token_index = 0;
                    Ok(Some("lexer_case"))
                }
                ["token", kind, start, value] => {
                    let tokens = current.as_ref().ok_or("token outside a case")?;
                    let token = tokens.get(token_index).ok_or("extra token expectation")?;
                    if *token != (number(kind)?, number(start)?, units(value)?) {
                        return Err(format!("token {token_index} mismatch: got {token:?}"));
                    }
                    token_index += 1;
                    Ok(Some("lexer_token"))
                }
                ["case_end"] => {
                    let tokens = current.take().ok_or("case_end without case")?;
                    if token_index != tokens.len() {
                        return Err("missing token expectations".into());
                    }
                    Ok(None)
                }
                ["end", count] => {
                    if current.is_some() || rows != number::<usize>(count)? {
                        return Err("incomplete case or wrong footer count".into());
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
        || character_count != 65536
        || !result.categories.contains_key("lexer_case")
        || !result.categories.contains_key("lexer_token")
    {
        return Err("incomplete lexical corpus".into());
    }
    Ok(result)
}
