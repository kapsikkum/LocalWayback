//! Minimal, allocation-bounded bencode decoder.
//!
//! Only what a torrent needs: integers, byte strings, lists and dictionaries.
//! Every limit is checked before allocating or recursing so malformed input is
//! rejected with a reason instead of panicking or exhausting the process.

use crate::error::{Result, TorrentError};

pub const MAX_DEPTH: usize = 32;
const MAX_COLLECTION_ITEMS: usize = 4_000_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Value {
    Int(i64),
    Bytes(Vec<u8>),
    List(Vec<Value>),
    Dict(Vec<(Vec<u8>, Value)>),
}

impl Value {
    pub fn as_int(&self) -> Option<i64> {
        match self {
            Self::Int(value) => Some(*value),
            _ => None,
        }
    }

    pub fn as_bytes(&self) -> Option<&[u8]> {
        match self {
            Self::Bytes(value) => Some(value),
            _ => None,
        }
    }

    pub fn as_list(&self) -> Option<&[Value]> {
        match self {
            Self::List(value) => Some(value),
            _ => None,
        }
    }

    pub fn as_dict(&self) -> Option<&[(Vec<u8>, Value)]> {
        match self {
            Self::Dict(value) => Some(value),
            _ => None,
        }
    }

    pub fn get(&self, key: &str) -> Option<&Value> {
        self.as_dict()?.iter().find_map(|(name, value)| {
            if name == key.as_bytes() {
                Some(value)
            } else {
                None
            }
        })
    }

    pub fn get_str(&self, key: &str) -> Option<&str> {
        std::str::from_utf8(self.get(key)?.as_bytes()?).ok()
    }

    pub fn get_int(&self, key: &str) -> Option<i64> {
        self.get(key)?.as_int()
    }
}

/// A parsed top-level document plus the exact raw span of its `info` dict.
///
/// The raw span is hashed to derive v1 (SHA-1) and v2 (SHA-256) info hashes; it
/// must not be re-encoded, because bencode canonicalisation differs in the wild.
#[derive(Debug, Clone)]
pub struct Document {
    pub root: Value,
    pub info_raw: Vec<u8>,
}

pub fn parse(data: &[u8]) -> Result<Document> {
    let mut decoder = Decoder {
        data,
        pos: 0,
        depth: 0,
    };
    let document = decoder.parse_document()?;
    if decoder.pos != data.len() {
        return Err(TorrentError::Invalid(
            "trailing bytes after the top-level dictionary".to_string(),
        ));
    }
    Ok(document)
}

/// Decode one value and return it together with the number of bytes consumed.
/// Used by BEP 9, where a metadata message is a bencoded dict followed by raw
/// piece bytes.
pub fn parse_prefix(data: &[u8]) -> Result<(Value, usize)> {
    let mut decoder = Decoder {
        data,
        pos: 0,
        depth: 0,
    };
    let value = decoder.parse_value()?;
    Ok((value, decoder.pos))
}

/// Canonical bencode encoder with dictionary keys sorted bytewise.
pub fn encode(value: &Value) -> Vec<u8> {
    let mut out = Vec::new();
    encode_into(value, &mut out);
    out
}

fn encode_into(value: &Value, out: &mut Vec<u8>) {
    match value {
        Value::Int(number) => {
            out.push(b'i');
            out.extend_from_slice(number.to_string().as_bytes());
            out.push(b'e');
        }
        Value::Bytes(bytes) => {
            out.extend_from_slice(bytes.len().to_string().as_bytes());
            out.push(b':');
            out.extend_from_slice(bytes);
        }
        Value::List(items) => {
            out.push(b'l');
            for item in items {
                encode_into(item, out);
            }
            out.push(b'e');
        }
        Value::Dict(entries) => {
            out.push(b'd');
            let mut sorted: Vec<_> = entries.iter().collect();
            sorted.sort_by(|left, right| left.0.as_slice().cmp(right.0.as_slice()));
            for (key, value) in sorted {
                out.extend_from_slice(key.len().to_string().as_bytes());
                out.push(b':');
                out.extend_from_slice(key);
                encode_into(value, out);
            }
            out.push(b'e');
        }
    }
}

struct Decoder<'a> {
    data: &'a [u8],
    pos: usize,
    depth: usize,
}

impl<'a> Decoder<'a> {
    fn peek(&self) -> Option<u8> {
        self.data.get(self.pos).copied()
    }

    fn expect(&mut self, byte: u8) -> Result<()> {
        if self.peek() == Some(byte) {
            self.pos += 1;
            Ok(())
        } else {
            Err(TorrentError::Invalid(format!(
                "expected {:?} at byte {}",
                byte as char, self.pos
            )))
        }
    }

    fn parse_document(&mut self) -> Result<Document> {
        if self.peek() != Some(b'd') {
            return Err(TorrentError::Invalid(
                "top-level bencode value must be a dictionary".to_string(),
            ));
        }
        self.pos += 1;
        let mut entries = Vec::new();
        let mut info_raw = None;
        while self.peek() != Some(b'e') {
            if self.peek().is_none() {
                return Err(TorrentError::Invalid(
                    "unterminated top-level dictionary".to_string(),
                ));
            }
            let key = self.parse_byte_string()?;
            let start = self.pos;
            let value = self.parse_value()?;
            let end = self.pos;
            if key == b"info" {
                if info_raw.is_some() {
                    return Err(TorrentError::Invalid(
                        "duplicate info dictionary".to_string(),
                    ));
                }
                info_raw = Some(self.data[start..end].to_vec());
            }
            entries.push((key, value));
            if entries.len() > MAX_COLLECTION_ITEMS {
                return Err(TorrentError::Invalid(
                    "top-level dictionary has too many entries".to_string(),
                ));
            }
        }
        self.pos += 1;
        let info_raw =
            info_raw.ok_or_else(|| TorrentError::Invalid("missing info dictionary".to_string()))?;
        Ok(Document {
            root: Value::Dict(entries),
            info_raw,
        })
    }

    fn parse_value(&mut self) -> Result<Value> {
        if self.depth > MAX_DEPTH {
            return Err(TorrentError::Invalid(format!(
                "bencode nesting deeper than {MAX_DEPTH}"
            )));
        }
        match self.peek() {
            Some(b'i') => self.parse_integer(),
            Some(b'l') => {
                self.pos += 1;
                self.depth += 1;
                let mut items = Vec::new();
                while self.peek() != Some(b'e') {
                    if self.peek().is_none() {
                        return Err(TorrentError::Invalid("unterminated list".to_string()));
                    }
                    items.push(self.parse_value()?);
                    if items.len() > MAX_COLLECTION_ITEMS {
                        return Err(TorrentError::Invalid(
                            "list has too many entries".to_string(),
                        ));
                    }
                }
                self.pos += 1;
                self.depth -= 1;
                Ok(Value::List(items))
            }
            Some(b'd') => {
                self.pos += 1;
                self.depth += 1;
                let mut entries = Vec::new();
                while self.peek() != Some(b'e') {
                    if self.peek().is_none() {
                        return Err(TorrentError::Invalid("unterminated dictionary".to_string()));
                    }
                    let key = self.parse_byte_string()?;
                    let value = self.parse_value()?;
                    entries.push((key, value));
                    if entries.len() > MAX_COLLECTION_ITEMS {
                        return Err(TorrentError::Invalid(
                            "dictionary has too many entries".to_string(),
                        ));
                    }
                }
                self.pos += 1;
                self.depth -= 1;
                Ok(Value::Dict(entries))
            }
            Some(byte) if byte.is_ascii_digit() => Ok(Value::Bytes(self.parse_byte_string()?)),
            Some(other) => Err(TorrentError::Invalid(format!(
                "unexpected byte {:?} at byte {}",
                other as char, self.pos
            ))),
            None => Err(TorrentError::Invalid("unexpected end of input".to_string())),
        }
    }

    fn parse_integer(&mut self) -> Result<Value> {
        self.expect(b'i')?;
        let start = self.pos;
        while let Some(byte) = self.peek() {
            if byte == b'e' {
                break;
            }
            if !(byte.is_ascii_digit() || byte == b'-') {
                return Err(TorrentError::Invalid(format!(
                    "invalid integer byte at {}",
                    self.pos
                )));
            }
            self.pos += 1;
        }
        self.expect(b'e')?;
        let text = std::str::from_utf8(&self.data[start..self.pos - 1])
            .map_err(|_| TorrentError::Invalid("integer is not ASCII".to_string()))?;
        if text.is_empty() || text == "-" {
            return Err(TorrentError::Invalid("empty integer".to_string()));
        }
        if text.len() > 1 && (text.starts_with('0') || text.starts_with("-0")) {
            return Err(TorrentError::Invalid(
                "integer has a non-canonical leading zero".to_string(),
            ));
        }
        let value = text
            .parse::<i64>()
            .map_err(|_| TorrentError::Invalid(format!("integer out of range: {text:?}")))?;
        Ok(Value::Int(value))
    }

    fn parse_byte_string(&mut self) -> Result<Vec<u8>> {
        let start = self.pos;
        let mut length = 0usize;
        let mut digits = 0usize;
        while let Some(byte) = self.peek() {
            if byte == b':' {
                break;
            }
            if !byte.is_ascii_digit() {
                return Err(TorrentError::Invalid(format!(
                    "byte string length is not numeric at {start}"
                )));
            }
            length = length
                .checked_mul(10)
                .and_then(|value| value.checked_add(usize::from(byte - b'0')))
                .ok_or_else(|| TorrentError::Invalid("byte string length overflow".to_string()))?;
            digits += 1;
            self.pos += 1;
            if digits > 20 {
                return Err(TorrentError::Invalid(
                    "byte string length has too many digits".to_string(),
                ));
            }
        }
        if self.peek() != Some(b':') {
            return Err(TorrentError::Invalid(
                "unterminated byte string length".to_string(),
            ));
        }
        if digits == 0 {
            return Err(TorrentError::Invalid(
                "byte string has no length prefix".to_string(),
            ));
        }
        self.pos += 1;
        let end = self
            .pos
            .checked_add(length)
            .ok_or_else(|| TorrentError::Invalid("byte string length overflow".to_string()))?;
        if end > self.data.len() {
            return Err(TorrentError::Invalid(
                "byte string runs past the end of the input".to_string(),
            ));
        }
        let value = self.data[self.pos..end].to_vec();
        self.pos = end;
        Ok(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_a_small_torrent_shape() {
        let document = parse(b"d4:infod4:name4:teste5:hello3:abce").expect("parse");
        assert_eq!(document.info_raw, b"d4:name4:teste");
        assert_eq!(
            document.root.get("hello").and_then(Value::as_bytes),
            Some(&b"abc"[..])
        );
        assert_eq!(
            document
                .root
                .get("info")
                .and_then(|info| info.get_str("name")),
            Some("test")
        );
    }

    #[test]
    fn rejects_missing_info_and_trailing_bytes() {
        assert!(parse(b"d4:name4:teste").is_err());
        assert!(parse(b"d4:infodee").is_ok());
        assert!(parse(b"d4:infodeeX").is_err());
        assert!(parse(b"deX").is_err());
    }

    #[test]
    fn rejects_deep_nesting_without_overflowing_the_stack() {
        let mut data = vec![b'l'; 100];
        data.extend(std::iter::repeat_n(b'e', 100));
        assert!(parse(&data).is_err());
    }

    #[test]
    fn rejects_bad_integers() {
        assert!(parse(b"d4:infoi01ee").is_err());
        assert!(parse(b"d4:infoi-0ee").is_err());
        assert!(parse(b"d4:infoi999999999999999999999ee").is_err());
    }
}
