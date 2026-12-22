//! The asset file as one list of values that name parts of its text. Values
//! of their own for all that the file holds take longer to make than a short
//! script takes to run.
use serde_json::Value;

/// A part of the document's text, or of its entries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Part {
    pub start: u32,
    pub end: u32,
}
impl Part {
    fn new(start: usize, end: usize) -> Self {
        Self {
            start: start as u32,
            end: end as u32,
        }
    }
    pub fn len(self) -> usize {
        (self.end - self.start) as usize
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) enum Field {
    Null,
    Bool(bool),
    /// As `serde_json::Number` would write it.
    Number(Part),
    Text(Part),
    /// Entries without keys.
    Array(Part),
    Object(Part),
}
#[derive(Clone, Copy, Debug)]
pub(super) struct Entry {
    pub key: Part,
    pub value: Field,
}

/// Deeper documents are left to `serde_json`, which has a limit as well.
const DEPTH: u32 = 64;

pub(super) struct Document {
    text: String,
    /// Those of one array or object are next to each other, and after those
    /// of the arrays and objects in it.
    entries: Vec<Entry>,
    pub root: Field,
}
impl Document {
    /// Reads JSON as `serde_json` does, whose error this returns.
    pub fn read(text: Vec<u8>) -> serde_json::Result<Self> {
        let text = match String::from_utf8(text) {
            Ok(text) => text,
            Err(error) => return Self::convert(error.as_bytes()),
        };
        if u32::try_from(text.len()).is_err() {
            return Self::convert(text.as_bytes());
        }
        let mut reader = Reader::new(&text);
        match reader.document() {
            Some(root) => Ok(Self {
                entries: reader.entries,
                root,
                text,
            }),
            None => Self::convert(text.as_bytes()),
        }
    }
    /// The same for JSON with escaped characters, repeated keys, errors or
    /// exponents without a sign.
    #[cold]
    fn convert(text: &[u8]) -> serde_json::Result<Self> {
        let value: Value = serde_json::from_slice(text)?;
        let mut document = Self {
            text: String::with_capacity(text.len()),
            entries: vec![],
            root: Field::Null,
        };
        document.root = document.field(&value);
        Ok(document)
    }
    fn add(&mut self, text: &str) -> Part {
        let start = self.text.len();
        self.text.push_str(text);
        Part::new(start, self.text.len())
    }
    fn field(&mut self, value: &Value) -> Field {
        match value {
            Value::Null => Field::Null,
            Value::Bool(value) => Field::Bool(*value),
            Value::Number(number) => Field::Number(self.add(&number.to_string())),
            Value::String(text) => Field::Text(self.add(text)),
            Value::Array(values) => {
                Field::Array(self.group(values.iter().map(|value| ("", value))))
            }
            Value::Object(fields) => {
                Field::Object(self.group(fields.iter().map(|(key, value)| (key.as_str(), value))))
            }
        }
    }
    fn group<'a>(&mut self, values: impl Iterator<Item = (&'a str, &'a Value)>) -> Part {
        let entries: Vec<_> = values
            .map(|(key, value)| Entry {
                key: self.add(key),
                value: self.field(value),
            })
            .collect();
        end(&mut self.entries, &entries)
    }

    #[inline]
    pub fn text(&self, part: Part) -> &str {
        &self.text[part.start as usize..part.end as usize]
    }
    #[inline]
    pub fn entries(&self, part: Part) -> &[Entry] {
        &self.entries[part.start as usize..part.end as usize]
    }
    pub fn get(&self, object: Part, key: &str) -> Option<Field> {
        let same = |entry: &&Entry| entry.key.len() == key.len() && self.text(entry.key) == key;
        self.entries(object)
            .iter()
            .find(same)
            .map(|entry| entry.value)
    }
    /// The same as a JSON value.
    pub fn json(&self, field: Field) -> Value {
        match field {
            Field::Null => Value::Null,
            Field::Bool(value) => value.into(),
            Field::Number(text) => serde_json::from_str(self.text(text)).unwrap_or_default(),
            Field::Text(text) => self.text(text).into(),
            Field::Array(part) => {
                let entries = self.entries(part).iter();
                entries.map(|entry| self.json(entry.value)).collect()
            }
            Field::Object(part) => {
                let entries = self.entries(part).iter();
                let pair =
                    |entry: &Entry| (self.text(entry.key).to_owned(), self.json(entry.value));
                Value::Object(entries.map(pair).collect())
            }
        }
    }
    pub fn str(&self, field: Field) -> Option<&str> {
        match field {
            Field::Text(text) => Some(self.text(text)),
            _ => None,
        }
    }
    pub fn float(&self, field: Field) -> Option<f64> {
        match field {
            Field::Number(text) => self.text(text).parse().ok().filter(|n: &f64| n.is_finite()),
            _ => None,
        }
    }
    pub fn integer(&self, field: Field) -> Option<i64> {
        match field {
            Field::Number(text) => self.text(text).parse().ok(),
            _ => None,
        }
    }
}

/// Adds the entries of an array or object. Its place is that of no other,
/// even when it is empty.
fn end(entries: &mut Vec<Entry>, group: &[Entry]) -> Part {
    let start = entries.len();
    entries.extend_from_slice(group);
    let part = Part::new(start, entries.len());
    if group.is_empty() {
        entries.push(Entry {
            key: part,
            value: Field::Null,
        });
    }
    part
}

/// Reads what the asset file consists of; anything else gives None.
struct Reader<'a> {
    text: &'a [u8],
    at: usize,
    entries: Vec<Entry>,
    /// Entries of the arrays and objects that have not ended.
    open: Vec<Entry>,
}
impl<'a> Reader<'a> {
    fn new(text: &'a str) -> Self {
        Self {
            text: text.as_bytes(),
            at: 0,
            entries: Vec::with_capacity(text.len() / 16),
            open: Vec::with_capacity(256),
        }
    }
    fn document(&mut self) -> Option<Field> {
        let root = self.value(0)?;
        self.next();
        (self.at == self.text.len()).then_some(root)
    }
    /// The next byte that is not white space.
    #[inline]
    fn next(&mut self) -> Option<u8> {
        loop {
            let byte = *self.text.get(self.at)?;
            if !matches!(byte, b' ' | b'\n' | b'\r' | b'\t') {
                return Some(byte);
            }
            self.at += 1;
        }
    }
    fn value(&mut self, depth: u32) -> Option<Field> {
        match self.next()? {
            b'"' => self.string().map(Field::Text),
            b'{' if depth < DEPTH => self.group(b'}', depth).map(Field::Object),
            b'[' if depth < DEPTH => self.group(b']', depth).map(Field::Array),
            b'-' | b'0'..=b'9' => self.number().map(Field::Number),
            b't' => self.word(b"true", Field::Bool(true)),
            b'f' => self.word(b"false", Field::Bool(false)),
            b'n' => self.word(b"null", Field::Null),
            _ => None,
        }
    }
    fn word(&mut self, word: &[u8], field: Field) -> Option<Field> {
        self.text[self.at..].starts_with(word).then(|| {
            self.at += word.len();
            field
        })
    }
    fn string(&mut self) -> Option<Part> {
        self.at += 1;
        let start = self.at;
        loop {
            match *self.text.get(self.at)? {
                b'"' => break,
                b'\\' | 0..=31 => return None,
                _ => self.at += 1,
            }
        }
        self.at += 1;
        Some(Part::new(start, self.at - 1))
    }
    fn digits(&mut self) -> Option<()> {
        let start = self.at;
        while self.text.get(self.at).is_some_and(u8::is_ascii_digit) {
            self.at += 1;
        }
        (self.at > start).then_some(())
    }
    fn number(&mut self) -> Option<Part> {
        let start = self.at;
        self.at += usize::from(self.text[start] == b'-');
        let integer = self.at;
        self.digits()?;
        if self.text[integer] == b'0' && self.at > integer + 1 {
            return None;
        }
        if self.text.get(self.at) == Some(&b'.') {
            self.at += 1;
            self.digits()?;
        }
        if matches!(self.text.get(self.at), Some(b'e' | b'E')) {
            // Other forms are not what `serde_json` writes.
            if !matches!(self.text[self.at..], [b'e', b'+' | b'-', ..]) {
                return None;
            }
            self.at += 2;
            self.digits()?;
        }
        Some(Part::new(start, self.at))
    }
    fn group(&mut self, close: u8, depth: u32) -> Option<Part> {
        self.at += 1;
        let first = self.open.len();
        // One bit for every key so far, by its length and an end of it.
        let mut keys = 0_u64;
        if self.next()? == close {
            self.at += 1;
        } else {
            loop {
                let mut key = Part::new(0, 0);
                if close == b'}' {
                    if self.next()? != b'"' {
                        return None;
                    }
                    key = self.string()?;
                    let last = self.text[key.end as usize - 1];
                    let bit = 1 << ((key.len() * 5 + usize::from(last)) % 64);
                    let text = |part: Part| &self.text[part.start as usize..part.end as usize];
                    if keys & bit != 0
                        && self.open[first..].iter().any(|entry| {
                            entry.key.len() == key.len() && text(entry.key) == text(key)
                        })
                    {
                        return None;
                    }
                    keys |= bit;
                    if self.next()? != b':' {
                        return None;
                    }
                    self.at += 1;
                }
                let value = self.value(depth + 1)?;
                self.open.push(Entry { key, value });
                let next = self.next()?;
                self.at += 1;
                match next {
                    b',' => {}
                    _ if next == close => break,
                    _ => return None,
                }
            }
        }
        let part = end(&mut self.entries, &self.open[first..]);
        self.open.truncate(first);
        Some(part)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The reader takes what `serde_json` takes, and to be the same.
    fn check(text: &[u8]) -> bool {
        let expected = serde_json::from_slice::<Value>(text);
        let found = Document::read(text.to_vec());
        match (expected, found) {
            (Ok(expected), Ok(document)) => {
                assert_eq!(document.json(document.root), expected);
                true
            }
            (Err(expected), Err(error)) => {
                assert_eq!(error.to_string(), expected.to_string());
                false
            }
            (expected, _) => panic!("{:?} {expected:?}", String::from_utf8_lossy(text)),
        }
    }

    #[test]
    fn extracted_data_is_read_without_serde_json() {
        let text = r#"{"hashes": {"level0": "0f", "a": "1f"}, "objects": [{"id": "x:1",
            "fields": {"keys": [{"time": 0.5, "slope": -3.92e-6}, 1e+20, true, null], "": {}}}]}"#;
        assert!(Reader::new(text).document().is_some());
    }
    #[test]
    fn documents_are_what_serde_json_reads() {
        let valid = r#"{"a": [1, -2.50, 0, -0, 1e5, 2E-7, -3.25e-06, 1e+400, 12345678901234567890, true, false, null, []],
            "b": {}, "": {"$ref": "x:1"}, "c\n": "é\u0041\\", "d": {"b": [[{"a": ""}]], "a": 1}}"#;
        assert!(check(valid.as_bytes()));
        assert!(check(b" {\"a\":1,\"a\":[2],\"b\":3} "));
        for wrong in [
            "", "[", "{\"a\"}", "[1,]", "01", "-", "1.", "1e-", "1e", "[1] 2", "nul", "\"\t\"",
            "{1:2}",
        ] {
            assert!(!check(wrong.as_bytes()), "{wrong}");
        }
        assert!(!check(b"\"\xff\""));
        assert!(!check("[".repeat(200).as_bytes()));
        assert!(check(
            format!("{}{}", "[".repeat(100), "]".repeat(100)).as_bytes()
        ));
        // Every character left out, doubled or replaced in turn.
        let mut read = 0;
        for at in 0..valid.len() {
            let mut text = valid.as_bytes().to_vec();
            text.remove(at);
            read += u32::from(check(&text));
            text.insert(at, valid.as_bytes()[at]);
            text.insert(at, valid.as_bytes()[at]);
            read += u32::from(check(&text));
            for byte in *b"\"{}[],:0e.-\\ \x01\xc3" {
                text[at] = byte;
                read += u32::from(check(&text));
            }
        }
        assert!(read > 100);
    }
}
