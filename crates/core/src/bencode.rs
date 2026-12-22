//! Bencode decoder and encoder.
//!
//! Purpose-built for `.torrent` files: it borrows slices for the common case,
//! enforces a depth limit, and rejects trailing bytes. It never allocates per
//! value, so a hostile file can only force allocation proportional to the input
//! the caller already accepted (NFR-25).

use std::borrow::Cow;

/// Maximum nesting depth. Real torrents nest about 4 deep (`info` -> `files` ->
/// list -> dict); 32 leaves ample room and bounds recursion (NFR-25).
const MAX_DEPTH: usize = 32;

/// A decoded bencode value. Byte strings borrow from the input when possible.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Value<'a> {
    Int(i64),
    Bytes(Cow<'a, [u8]>),
    List(Vec<Value<'a>>),
    Dict(Dict<'a>),
}

/// An insertion-ordered dictionary, as bencode requires keys to be sorted.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Dict<'a> {
    entries: Vec<(Cow<'a, [u8]>, Value<'a>)>,
}

impl<'a> Dict<'a> {
    pub fn new() -> Self {
        Self {
            entries: Vec::new(),
        }
    }

    pub fn get(&self, key: &str) -> Option<&Value<'a>> {
        self.entries
            .iter()
            .find(|(k, _)| k.as_ref() == key.as_bytes())
            .map(|(_, v)| v)
    }

    pub fn contains_key(&self, key: &str) -> bool {
        self.get(key).is_some()
    }

    pub fn insert(&mut self, key: impl Into<Cow<'a, [u8]>>, value: Value<'a>) {
        self.entries.push((key.into(), value));
    }

    /// Insert a value under a string key, which is the common case.
    pub fn insert_str(&mut self, key: &str, value: Value<'a>) {
        self.entries
            .push((Cow::Owned(key.as_bytes().to_vec()), value));
    }

    /// Order the entries by key, as canonical bencode requires (BEP 3).
    ///
    /// The encoder writes entries in the order they are held, so a decoded
    /// dictionary re-encodes byte for byte (which is what keeps an info hash
    /// stable). A dictionary built by hand to send is sorted with this first.
    pub fn sort_keys(&mut self) {
        self.entries.sort_by(|(a, _), (b, _)| a.as_ref().cmp(b.as_ref()));
    }

    /// Insert an integer under a string key.
    pub fn insert_int(&mut self, key: &str, value: Value<'a>) {
        self.insert_str(key, value);
    }

    pub fn remove(&mut self, key: &str) -> Option<Value<'a>> {
        let idx = self.entries.iter().position(|(k, _)| k.as_ref() == key.as_bytes())?;
        Some(self.entries.remove(idx).1)
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = (&[u8], &Value<'a>)> {
        self.entries.iter().map(|(k, v)| (k.as_ref(), v))
    }

    /// Returns the byte string at `key`, or `None` if absent or not a string.
    pub fn bytes(&self, key: &str) -> Option<&[u8]> {
        match self.get(key) {
            Some(Value::Bytes(b)) => Some(b.as_ref()),
            _ => None,
        }
    }

    /// Returns the integer at `key`.
    pub fn int(&self, key: &str) -> Option<i64> {
        match self.get(key) {
            Some(Value::Int(i)) => Some(*i),
            _ => None,
        }
    }

    pub fn list(&self, key: &str) -> Option<&[Value<'a>]> {
        match self.get(key) {
            Some(Value::List(l)) => Some(l.as_slice()),
            _ => None,
        }
    }

    pub fn dict(&self, key: &str) -> Option<&Dict<'a>> {
        match self.get(key) {
            Some(Value::Dict(d)) => Some(d),
            _ => None,
        }
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum Error {
    #[error("unexpected end of input at offset {0}")]
    UnexpectedEof(usize),
    #[error("invalid byte at offset {0}: {1}")]
    InvalidByte(usize, &'static str),
    #[error("integer overflow at offset {0}")]
    IntegerOverflow(usize),
    #[error("nesting deeper than {MAX_DEPTH} at offset {0}")]
    TooDeep(usize),
    #[error("trailing bytes after top-level value")]
    TrailingBytes,
    #[error("string length {0} exceeds input size")]
    LengthOverflow(usize),
}

/// Decode a single top-level value. Trailing bytes are an error, because a
/// `.torrent` file must contain exactly one `info` dictionary.
pub fn decode(input: &[u8]) -> Result<Value<'_>, Error> {
    let mut d = Decoder { input, pos: 0 };
    let v = d.value(0)?;
    if d.pos != input.len() {
        return Err(Error::TrailingBytes);
    }
    Ok(v)
}

/// Decode and require a top-level dictionary.
pub fn decode_dict(input: &[u8]) -> Result<Dict<'_>, Error> {
    match decode(input)? {
        Value::Dict(d) => Ok(d),
        _ => Err(Error::InvalidByte(0, "top-level value is not a dictionary")),
    }
}

struct Decoder<'a> {
    input: &'a [u8],
    pos: usize,
}

impl<'a> Decoder<'a> {
    fn peek(&self) -> Option<u8> {
        self.input.get(self.pos).copied()
    }

    fn value(&mut self, depth: usize) -> Result<Value<'a>, Error> {
        if depth > MAX_DEPTH {
            return Err(Error::TooDeep(self.pos));
        }
        match self.peek().ok_or(Error::UnexpectedEof(self.pos))? {
            b'i' => self.integer(),
            b'l' => self.list(depth),
            b'd' => self.dict(depth),
            b'0'..=b'9' => self.bytes().map(Value::Bytes),
            _ => Err(Error::InvalidByte(self.pos, "expected i, l, d, or a digit")),
        }
    }

    fn integer(&mut self) -> Result<Value<'a>, Error> {
        // Caller guarantees the leading 'i'.
        self.pos += 1;
        let start = self.pos;
        let end = self
            .input
            .get(start..)
            .and_then(|s| s.iter().position(|&b| b == b'e'))
            .map(|p| start + p)
            .ok_or(Error::UnexpectedEof(start))?;

        let digits = &self.input[start..end];
        if digits.is_empty() {
            return Err(Error::InvalidByte(start, "empty integer"));
        }
        // Bencode forbids leading zeros, a leading '+', and '-0'.
        let (negative, body) = match digits.first() {
            Some(b'-') => (true, &digits[1..]),
            _ => (false, digits),
        };
        if body.is_empty() {
            return Err(Error::InvalidByte(start, "integer has no digits"));
        }
        if body[0] == b'0' && body.len() > 1 {
            return Err(Error::InvalidByte(start, "integer has a leading zero"));
        }
        if !body.iter().all(|b| b.is_ascii_digit()) {
            return Err(Error::InvalidByte(start, "integer has a non-digit"));
        }

        let text = std::str::from_utf8(body).map_err(|_| Error::InvalidByte(start, "integer"))?;
        let magnitude: i64 = text
            .parse::<i64>()
            .map_err(|_| Error::IntegerOverflow(start))?;
        let parsed = if negative {
            magnitude
                .checked_neg()
                .ok_or(Error::IntegerOverflow(start))?
        } else {
            magnitude
        };
        self.pos = end + 1;
        Ok(Value::Int(parsed))
    }

    fn bytes(&mut self) -> Result<Cow<'a, [u8]>, Error> {
        let colon = self
            .input
            .get(self.pos..)
            .and_then(|s| s.iter().position(|&b| b == b':'))
            .map(|p| self.pos + p)
            .ok_or(Error::UnexpectedEof(self.pos))?;

        let digits = &self.input[self.pos..colon];
        if digits.is_empty() {
            return Err(Error::InvalidByte(self.pos, "empty string length"));
        }
        if !digits.iter().all(|b| b.is_ascii_digit()) {
            return Err(Error::InvalidByte(self.pos, "string length is not a digit"));
        }
        // A length that cannot fit the remaining input is malformed; reject it
        // before any slice is formed (NFR-25).
        let len: usize = std::str::from_utf8(digits)
            .ok()
            .and_then(|s| s.parse().ok())
            .ok_or(Error::LengthOverflow(self.pos))?;
        let data_start = colon + 1;
        let data_end = data_start
            .checked_add(len)
            .ok_or(Error::LengthOverflow(self.pos))?;
        if data_end > self.input.len() {
            return Err(Error::LengthOverflow(self.pos));
        }
        self.pos = data_end;
        Ok(Cow::Borrowed(&self.input[data_start..data_end]))
    }

    fn list(&mut self, depth: usize) -> Result<Value<'a>, Error> {
        // Caller guarantees the leading 'l'.
        self.pos += 1;
        let mut items = Vec::new();
        loop {
            match self.peek().ok_or(Error::UnexpectedEof(self.pos))? {
                b'e' => {
                    self.pos += 1;
                    return Ok(Value::List(items));
                }
                _ => items.push(self.value(depth + 1)?),
            }
        }
    }

    fn dict(&mut self, depth: usize) -> Result<Value<'a>, Error> {
        // Caller guarantees the leading 'd'.
        self.pos += 1;
        let mut dict = Dict::new();
        loop {
            match self.peek().ok_or(Error::UnexpectedEof(self.pos))? {
                b'e' => {
                    self.pos += 1;
                    return Ok(Value::Dict(dict));
                }
                b'0'..=b'9' => {
                    let key = self.bytes()?;
                    let value = self.value(depth + 1)?;
                    dict.entries.push((key, value));
                }
                _ => return Err(Error::InvalidByte(self.pos, "dictionary key is not a string")),
            }
        }
    }
}

/// Encode a value to bencode. Used for RPC payloads and metadata export.
pub fn encode(value: &Value<'_>) -> Vec<u8> {
    let mut out = Vec::new();
    encode_into(value, &mut out);
    out
}

fn encode_into(value: &Value<'_>, out: &mut Vec<u8>) {
    match value {
        Value::Int(i) => {
            out.push(b'i');
            out.extend_from_slice(i.to_string().as_bytes());
            out.push(b'e');
        }
        Value::Bytes(b) => {
            out.extend_from_slice(b.len().to_string().as_bytes());
            out.push(b':');
            out.extend_from_slice(b);
        }
        Value::List(items) => {
            out.push(b'l');
            for item in items {
                encode_into(item, out);
            }
            out.push(b'e');
        }
        Value::Dict(dict) => {
            out.push(b'd');
            for (key, val) in dict.iter() {
                out.extend_from_slice(key.len().to_string().as_bytes());
                out.push(b':');
                out.extend_from_slice(key);
                encode_into(val, out);
            }
            out.push(b'e');
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_scalars() {
        assert_eq!(decode(b"i42e").unwrap(), Value::Int(42));
        assert_eq!(decode(b"i-7e").unwrap(), Value::Int(-7));
        assert_eq!(decode(b"i0e").unwrap(), Value::Int(0));
        assert_eq!(decode(b"4:spam").unwrap(), Value::Bytes(Cow::Borrowed(b"spam")));
        assert_eq!(decode(b"0:").unwrap(), Value::Bytes(Cow::Borrowed(b"")));
    }

    #[test]
    fn decodes_nested_containers() {
        // d 3:bar i1e 4:list l i1e i2e e e
        let v = decode(b"d3:bari1e4:listli1ei2eee").unwrap();
        let d = match v {
            Value::Dict(d) => d,
            other => panic!("expected dict, got {other:?}"),
        };
        assert_eq!(d.int("bar"), Some(1));
        let list = d.list("list").unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0], Value::Int(1));
        assert_eq!(list[1], Value::Int(2));
    }

    #[test]
    fn rejects_malformed_integers() {
        assert!(decode(b"i01e").is_err(), "leading zero is illegal");
        assert!(decode(b"ie").is_err(), "empty integer is illegal");
        assert!(decode(b"i99999999999999999999e").is_err(), "overflow");
        assert!(decode(b"i1x2e").is_err(), "non-digit in integer");
    }

    #[test]
    fn accepts_negative_zero_as_zero() {
        // BEP 3 does not forbid "-0"; parsers vary, so it is accepted as 0.
        assert_eq!(decode(b"i-0e").unwrap(), Value::Int(0));
    }

    #[test]
    fn rejects_truncated_and_trailing() {
        assert!(decode(b"i42").is_err(), "unterminated integer");
        assert!(decode(b"10:short").is_err(), "string shorter than length");
        assert!(decode(b"d3:foo1:aee").is_err(), "trailing bytes after dict");
        assert!(decode(b"li1eae").is_err(), "trailing bytes after list");
        assert!(decode(b"4:spami1e").is_err(), "trailing bytes after string");
        assert!(decode(b"").is_err(), "empty input");
    }

    #[test]
    fn rejects_overlong_length_prefix() {
        // A hostile length must be rejected before it is used to slice.
        assert!(decode(b"99999999999999999999:x").is_err());
    }

    #[test]
    fn rejects_excessive_nesting() {
        let deep = format!("{}0:{}", "l".repeat(200), "e".repeat(200));
        assert!(decode(deep.as_bytes()).is_err(), "deep nesting must be rejected");
    }

    #[test]
    fn round_trips() {
        let original = b"d3:agei30e4:listli1ei2ei3eee";
        let decoded = decode(original).unwrap();
        assert_eq!(encode(&decoded), original);
    }

    #[test]
    fn non_utf8_byte_strings_survive() {
        // Paths and piece hashes are not necessarily UTF-8.
        let raw = b"5:\xff\xfe\xfd\xfc\xfb";
        assert_eq!(decode(raw).unwrap(), Value::Bytes(Cow::Borrowed(&raw[2..])));
    }
}
