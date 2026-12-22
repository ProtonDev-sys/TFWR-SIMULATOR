//! Tokenization follows the game language, not Python. Text and spans use UTF-16
//! code units, including unmatched surrogate units, like the original runtime.

use crate::{ast::Op, unicode_bmp::CHARACTER_RANGES};
use std::{borrow::Cow, collections::VecDeque};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Kind {
    NoToken,
    Ignore,
    Number,
    Identifier,
    String,
    Def,
    OpenParen,
    CloseParen,
    OpenBracket,
    CloseBracket,
    OpenBrace,
    CloseBrace,
    Comma,
    Colon,
    Dot,
    Newline,
    Assign,
    If,
    Else,
    Elif,
    For,
    In,
    While,
    Or,
    And,
    Not,
    Compare,
    Add,
    Multiply,
    Exponent,
    Arrow,
    Union,
    Pass,
    Return,
    Break,
    Continue,
    Global,
    Import,
    From,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Token<'a> {
    pub kind: Kind,
    pub value: &'a [u16],
    pub start: usize,
}

impl Token<'_> {
    pub fn text(&self) -> String {
        if self.value.iter().any(|unit| *unit >= 128) {
            return String::from_utf16_lossy(self.value);
        }
        let bytes = self.value.iter().map(|unit| *unit as u8).collect();
        String::from_utf8(bytes).expect("ASCII")
    }
    /// The text of an operator or keyword.
    pub fn op(&self) -> Op {
        CONSTANTS
            .iter()
            .map(|constant| constant.0)
            .chain(["in", "not", "not in"])
            .find(|text| self.is(text))
            .map_or_else(|| self.text().into(), Op::Borrowed)
    }
    pub fn end(&self) -> usize {
        self.start + self.value.len()
    }
    pub fn is(&self, value: &str) -> bool {
        self.value.iter().copied().eq(value.encode_utf16())
    }
}

/// Where a token is. One without a length is the line break before the code.
#[derive(Clone, Copy, Debug)]
struct Span {
    start: u32,
    length: u32,
    kind: Kind,
}

/// Splits code into tokens as they are asked for. Line breaks at the end are
/// left out.
pub struct Tokens<'a> {
    code: &'a [u16],
    position: usize,
    /// The next two tokens, if there are as many, and what was read with them.
    ready: VecDeque<Span>,
    /// Line breaks after them, kept when another token follows.
    breaks: Vec<Span>,
    pub unknown: bool,
    /// Where the last token read ends.
    pub last_index: usize,
}

impl<'a> Tokens<'a> {
    /// The tokens of code that went through `normalize`.
    pub fn new(code: &'a [u16]) -> Self {
        assert!(u32::try_from(code.len()).is_ok(), "code too long");
        let mut tokens = Self {
            code,
            position: 0,
            ready: VecDeque::new(),
            breaks: vec![Span {
                start: 0,
                length: 0,
                kind: Kind::Newline,
            }],
            unknown: false,
            last_index: 0,
        };
        tokens.read();
        tokens
    }
    /// Reads until two tokens are ready or none is left.
    fn read(&mut self) {
        while self.ready.len() < 2 && self.position < self.code.len() {
            let start = self.position;
            let (kind, end) =
                constant_token(self.code, start).unwrap_or_else(|| regex_token(self.code, start));
            self.position = end;
            let span = Span {
                start: start as u32,
                length: (end - start) as u32,
                kind,
            };
            match kind {
                Kind::Ignore => {}
                Kind::Newline => self.breaks.push(span),
                _ => {
                    self.ready.extend(self.breaks.drain(..));
                    self.ready.push_back(span);
                    self.unknown |= kind == Kind::Unknown;
                    self.last_index = end;
                }
            }
        }
    }
    /// The kind of the current token.
    #[inline]
    pub fn kind(&self) -> Option<Kind> {
        self.ready.front().map(|span| span.kind)
    }
    /// The kind of the one after it.
    #[inline]
    pub fn look(&self) -> Option<Kind> {
        self.ready.get(1).map(|span| span.kind)
    }
    #[inline]
    pub fn current(&self) -> Option<Token<'a>> {
        let span = self.ready.front()?;
        let start = span.start as usize;
        Some(Token {
            kind: span.kind,
            value: match span.length as usize {
                0 => &[10],
                length => &self.code[start..start + length],
            },
            start,
        })
    }
    #[inline]
    pub fn advance(&mut self) {
        self.ready.pop_front();
        if self.ready.len() < 2 {
            self.read();
        }
    }
}
impl<'a> Iterator for Tokens<'a> {
    type Item = Token<'a>;
    fn next(&mut self) -> Option<Token<'a>> {
        let token = self.current()?;
        self.advance();
        Some(token)
    }
}

const ASCII_FLAGS: [u8; 128] = {
    let mut flags = [0; 128];
    let mut range = 0;
    let mut unit = 0;
    while unit < flags.len() {
        while range < CHARACTER_RANGES.len() && CHARACTER_RANGES[range].0 <= unit as u16 {
            range += 1;
        }
        if range != 0 && unit as u16 <= CHARACTER_RANGES[range - 1].1 {
            flags[unit] = CHARACTER_RANGES[range - 1].2;
        }
        unit += 1;
    }
    flags
};

// Bits: Char.IsLetterOrDigit, Regex \w, Regex \d, Regex \s, Regex \b word.
#[inline]
pub fn character_flags(unit: u16) -> u8 {
    if let Some(&flags) = ASCII_FLAGS.get(unit as usize) {
        return flags;
    }
    let index = CHARACTER_RANGES.partition_point(|range| range.0 <= unit);
    if index == 0 {
        return 0;
    }
    let range = CHARACTER_RANGES[index - 1];
    if unit <= range.1 { range.2 } else { 0 }
}

#[inline]
fn flag(code: &[u16], position: usize, mask: u8) -> bool {
    code.get(position)
        .is_some_and(|unit| character_flags(*unit) & mask != 0)
}

fn starts(code: &[u16], position: usize, text: &str) -> bool {
    text.bytes()
        .enumerate()
        .all(|(offset, byte)| code.get(position + offset) == Some(&(byte as u16)))
}

const CONSTANTS: &[(&str, bool, Kind)] = &[
    ("if", true, Kind::If),
    ("else", true, Kind::Else),
    ("for", true, Kind::For),
    ("or", true, Kind::Or),
    ("and", true, Kind::And),
    ("return", true, Kind::Return),
    ("def", true, Kind::Def),
    ("while", true, Kind::While),
    ("elif", true, Kind::Elif),
    ("break", true, Kind::Break),
    ("continue", true, Kind::Continue),
    ("pass", true, Kind::Pass),
    ("**", false, Kind::Exponent),
    ("==", false, Kind::Compare),
    ("=", false, Kind::Assign),
    ("!=", false, Kind::Compare),
    ("<=", false, Kind::Compare),
    (">=", false, Kind::Compare),
    ("<", false, Kind::Compare),
    (">", false, Kind::Compare),
    ("(", false, Kind::OpenParen),
    (")", false, Kind::CloseParen),
    ("+=", false, Kind::Assign),
    ("+", false, Kind::Add),
    ("-=", false, Kind::Assign),
    ("->", false, Kind::Arrow),
    ("-", false, Kind::Add),
    ("*=", false, Kind::Assign),
    ("//=", false, Kind::Assign),
    ("//", false, Kind::Multiply),
    ("/=", false, Kind::Assign),
    ("%=", false, Kind::Assign),
    ("*", false, Kind::Multiply),
    ("/", false, Kind::Multiply),
    ("%", false, Kind::Multiply),
    ("[", false, Kind::OpenBracket),
    ("]", false, Kind::CloseBracket),
    ("{", false, Kind::OpenBrace),
    ("}", false, Kind::CloseBrace),
    (",", false, Kind::Comma),
    (":", false, Kind::Colon),
    ("|", false, Kind::Union),
    ("global", true, Kind::Global),
    ("import", true, Kind::Import),
    ("from", true, Kind::From),
];

// Each bit retains an entry's original priority. Candidates with a different
// first unit cannot match, including the Unicode boundary checks on keywords.
const CONSTANT_PREFIXES: [u64; 128] = {
    assert!(CONSTANTS.len() <= 64);
    let mut prefixes = [0; 128];
    let mut index = 0;
    while index < CONSTANTS.len() {
        prefixes[CONSTANTS[index].0.as_bytes()[0] as usize] |= 1 << index;
        index += 1;
    }
    prefixes
};

fn constant_token(code: &[u16], position: usize) -> Option<(Kind, usize)> {
    let mut candidates = *CONSTANT_PREFIXES.get(code[position] as usize)?;
    while candidates != 0 {
        let (text, boundary, kind) = CONSTANTS[candidates.trailing_zeros() as usize];
        candidates &= candidates - 1;
        let end = position + text.len();
        if starts(code, position, text)
            && (!boundary || (!flag(code, end, 1) && code.get(end) != Some(&95)))
        {
            return Some((kind, end));
        }
    }
    None
}

fn number_end(code: &[u16], position: usize) -> Option<usize> {
    let mut integer_end = position;
    while flag(code, integer_end, 4) {
        integer_end += 1;
    }
    if code.get(integer_end) == Some(&46) {
        let fraction_start = integer_end + 1;
        let mut fraction_end = fraction_start;
        while flag(code, fraction_end, 4) {
            fraction_end += 1;
        }
        if fraction_end > fraction_start && !flag(code, fraction_end, 16) {
            return Some(fraction_end);
        }
    }
    // The optional fractional regex group backtracks away if its final word
    // boundary fails, so e.g. 1.2a starts with the integer token 1.
    if integer_end > position && !flag(code, integer_end, 16) {
        Some(integer_end)
    } else {
        None
    }
}

fn regex_token(code: &[u16], position: usize) -> (Kind, usize) {
    if let Some(end) = number_end(code, position) {
        return (Kind::Number, end);
    }
    if starts(code, position, "in") && !flag(code, position + 2, 16) {
        return (Kind::In, position + 2);
    }
    if starts(code, position, "not") {
        let mut end = position + 3;
        while flag(code, end, 8) {
            end += 1;
        }
        if end > position + 3 && starts(code, end, "in") && !flag(code, end + 2, 16) {
            return (Kind::In, end + 2);
        }
        if !flag(code, position + 3, 16) {
            return (Kind::Not, position + 3);
        }
    }
    let first = code[position];
    if first == 95 || (65..=90).contains(&first) || (97..=122).contains(&first) {
        let mut end = position + 1;
        while flag(code, end, 2) {
            end += 1;
        }
        return (Kind::Identifier, end);
    }
    if first == 39 || first == 34 {
        let mut end = position + 1;
        while end < code.len() && code[end] != 10 {
            if code[end] == first {
                return (Kind::String, end + 1);
            }
            end += 1;
        }
    }
    if first == 10 {
        let mut end = position + 1;
        while code.get(end).is_some_and(|unit| *unit == 32 || *unit == 9) {
            end += 1;
        }
        return (Kind::Newline, end);
    }
    if flag(code, position, 8) {
        let mut end = position + 1;
        while flag(code, end, 8) && code[end] != 10 {
            end += 1;
        }
        return (Kind::Ignore, end);
    }
    if first == 35 {
        let mut end = position + 1;
        while end < code.len() && code[end] != 10 {
            end += 1;
        }
        return (Kind::Ignore, end);
    }
    if first == 46 {
        return (Kind::Dot, position + 1);
    }
    let mut end = position + 1;
    while end < code.len() && !flag(code, end, 8) {
        end += 1;
    }
    (Kind::Unknown, end)
}

/// The code as the lexer reads it: a vertical tab ends a line.
pub fn normalize(code: &[u16]) -> Cow<'_, [u16]> {
    if code.contains(&11) {
        code.iter()
            .map(|&unit| if unit == 11 { 10 } else { unit })
            .collect()
    } else {
        code.into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn constant_dispatch_matches_ordered_scan_and_unicode_boundaries() {
        for (text, _, _) in CONSTANTS {
            for suffix in ["", "=", "**", "a", "1", "_", "é", "\u{0301}", " "] {
                let code = format!("{text}{suffix}").encode_utf16().collect::<Vec<_>>();
                let expected = CONSTANTS.iter().find_map(|(candidate, boundary, kind)| {
                    let end = candidate.len();
                    (starts(&code, 0, candidate)
                        && (!boundary || (!flag(&code, end, 1) && code.get(end) != Some(&95))))
                    .then_some((*kind, end))
                });
                assert_eq!(constant_token(&code, 0), expected);
            }
        }
    }

    #[test]
    fn ascii_flags_match_shipped_character_ranges() {
        for unit in 0..128u16 {
            let expected = CHARACTER_RANGES
                .iter()
                .rev()
                .find(|range| range.0 <= unit)
                .filter(|range| unit <= range.1)
                .map_or(0, |range| range.2);
            assert_eq!(character_flags(unit), expected);
        }
    }

    #[test]
    fn game_strings_do_not_use_python_escape_processing() {
        let code = "x = 'a\\'b'".encode_utf16().collect::<Vec<_>>();
        let mut stream = Tokens::new(&code);
        assert_eq!(stream.nth(3).unwrap().text(), "'a\\'");
        assert_eq!(stream.next().unwrap().text(), "b");
        assert!(stream.unknown);
    }

    #[test]
    fn newline_tokens_capture_indentation_and_keep_utf16_spans() {
        let code = "x='🦀'\n\tpass\n".encode_utf16().collect::<Vec<_>>();
        let mut stream = Tokens::new(&code);
        let newline = stream.nth(4).unwrap();
        assert_eq!(newline.kind, Kind::Newline);
        assert_eq!(newline.value, [10, 9]);
        assert_eq!(newline.start, 6);
        assert_eq!(stream.last_index, 12);
    }
}
