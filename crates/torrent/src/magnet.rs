//! Magnet URI parsing (BEP 9/52 fields we archive before metadata resolves).

use crate::error::{Result, TorrentError};

const MAX_MAGNET_CHARS: usize = 8_192;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MagnetMetadata {
    pub info_hash_v1: Option<String>,
    pub info_hash_v2: Option<String>,
    pub name: Option<String>,
    pub trackers: Vec<String>,
    pub webseeds: Vec<String>,
    pub exact_length: Option<u64>,
    pub raw: String,
}

impl MagnetMetadata {
    pub fn primary_hash(&self) -> Option<&str> {
        self.info_hash_v1
            .as_deref()
            .or(self.info_hash_v2.as_deref())
    }
}

pub fn parse_magnet(uri: &str) -> Result<MagnetMetadata> {
    let uri = uri.trim();
    if uri.len() > MAX_MAGNET_CHARS {
        return Err(TorrentError::InvalidMagnet(
            "magnet URI is too long".to_string(),
        ));
    }
    let Some(rest) = uri.strip_prefix("magnet:?") else {
        return Err(TorrentError::InvalidMagnet(
            "URI must start with magnet:?".to_string(),
        ));
    };
    let mut metadata = MagnetMetadata {
        raw: uri.to_string(),
        ..MagnetMetadata::default()
    };
    let mut seen_trackers = std::collections::HashSet::new();
    let mut seen_webseeds = std::collections::HashSet::new();
    for pair in rest.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        let value = percent_decode(value)?;
        match key {
            "xt" => parse_xt(&value, &mut metadata)?,
            "dn" => {
                let name = value.trim();
                if !name.is_empty() {
                    metadata.name = Some(name.chars().take(255).collect());
                }
            }
            "tr" => {
                if let Some(tracker) = normalise_url(&value)
                    && seen_trackers.insert(tracker.clone())
                {
                    metadata.trackers.push(tracker);
                }
            }
            "ws" => {
                if let Some(webseed) = normalise_webseed(&value)
                    && seen_webseeds.insert(webseed.clone())
                {
                    metadata.webseeds.push(webseed);
                }
            }
            "xl" => {
                if let Ok(length) = value.trim().parse::<u64>() {
                    metadata.exact_length = Some(length);
                }
            }
            _ => {}
        }
    }
    if metadata.info_hash_v1.is_none() && metadata.info_hash_v2.is_none() {
        return Err(TorrentError::InvalidMagnet(
            "magnet URI has no xt=urn:btih: or xt=urn:btmh: parameter".to_string(),
        ));
    }
    Ok(metadata)
}

fn parse_xt(value: &str, metadata: &mut MagnetMetadata) -> Result<()> {
    let lower = value.to_ascii_lowercase();
    if let Some(hash) = lower.strip_prefix("urn:btih:") {
        let hash = normalise_v1(hash).ok_or_else(|| {
            TorrentError::InvalidMagnet("btih hash must be 40 hex or 32 base32 chars".to_string())
        })?;
        if metadata
            .info_hash_v1
            .as_deref()
            .is_none_or(|seen| seen == hash.as_str())
        {
            metadata.info_hash_v1 = Some(hash);
            return Ok(());
        }
        return Err(TorrentError::InvalidMagnet(
            "conflicting btih hashes".to_string(),
        ));
    }
    if let Some(hash) = lower.strip_prefix("urn:btmh:") {
        let hash = normalise_v2(hash).ok_or_else(|| {
            TorrentError::InvalidMagnet(
                "btmh hash must be a sha2-256 multihash (1220 + 64 hex)".to_string(),
            )
        })?;
        if metadata
            .info_hash_v2
            .as_deref()
            .is_none_or(|seen| seen == hash.as_str())
        {
            metadata.info_hash_v2 = Some(hash);
            return Ok(());
        }
        return Err(TorrentError::InvalidMagnet(
            "conflicting btmh hashes".to_string(),
        ));
    }
    Ok(())
}

fn normalise_v1(value: &str) -> Option<String> {
    if value.len() == 40 && value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Some(value.to_ascii_lowercase());
    }
    if value.len() != 32 {
        return None;
    }
    let bytes = base32_decode(value)?;
    (bytes.len() == 20).then(|| bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

fn normalise_v2(value: &str) -> Option<String> {
    let value = value.strip_prefix("1220")?;
    (value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .then(|| value.to_ascii_lowercase())
}

fn base32_decode(value: &str) -> Option<Vec<u8>> {
    let mut output = Vec::with_capacity(value.len() * 5 / 8);
    let mut buffer = 0u32;
    let mut bits = 0u32;
    for byte in value.bytes() {
        let digit = match byte {
            b'A'..=b'Z' => u32::from(byte - b'A'),
            b'a'..=b'z' => u32::from(byte - b'a'),
            b'2'..=b'7' => u32::from(byte - b'2') + 26,
            _ => return None,
        };
        buffer = (buffer << 5) | digit;
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            output.push(((buffer >> bits) & 0xff) as u8);
        }
    }
    Some(output)
}

fn percent_decode(value: &str) -> Result<String> {
    let bytes = value.as_bytes();
    let mut output = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'%' => {
                if index + 2 >= bytes.len() {
                    return Err(TorrentError::InvalidMagnet(
                        "truncated percent escape".to_string(),
                    ));
                }
                let high = hex_value(bytes[index + 1]).ok_or_else(|| {
                    TorrentError::InvalidMagnet("invalid percent escape".to_string())
                })?;
                let low = hex_value(bytes[index + 2]).ok_or_else(|| {
                    TorrentError::InvalidMagnet("invalid percent escape".to_string())
                })?;
                output.push((high << 4) | low);
                index += 3;
            }
            b'+' => {
                output.push(b' ');
                index += 1;
            }
            byte => {
                output.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8(output)
        .map_err(|_| TorrentError::InvalidMagnet("magnet value is not UTF-8".to_string()))
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn normalise_url(value: &str) -> Option<String> {
    let value = value.trim();
    if value.is_empty() || value.chars().count() > 2_048 || value.chars().any(char::is_control) {
        return None;
    }
    Some(value.to_string())
}

fn normalise_webseed(value: &str) -> Option<String> {
    let value = normalise_url(value)?;
    (value.starts_with("http://") || value.starts_with("https://")).then_some(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_btih_base32_and_tracker_webseed() {
        let magnet = parse_magnet(
            "magnet:?xt=urn:btih:ABCDEFGHIJKLMNOPQRSTUVWXYZ234567&dn=My%20File&tr=http%3A%2F%2Ftracker.example%2Fannounce&ws=https%3A%2F%2Fseed.example%2Ffile",
        )
        .expect("magnet");
        let hash = magnet.info_hash_v1.expect("v1");
        assert_eq!(hash.len(), 40);
        assert_eq!(magnet.name.as_deref(), Some("My File"));
        assert_eq!(magnet.trackers, vec!["http://tracker.example/announce"]);
        assert_eq!(magnet.webseeds, vec!["https://seed.example/file"]);
    }

    #[test]
    fn parses_btmh() {
        let hash = "a".repeat(64);
        let magnet =
            parse_magnet(&format!("magnet:?xt=urn:btmh:1220{hash}&xl=42")).expect("magnet");
        assert_eq!(magnet.info_hash_v2.as_deref(), Some(hash.as_str()));
        assert_eq!(magnet.exact_length, Some(42));
    }

    #[test]
    fn rejects_unsigned_magnets() {
        assert!(parse_magnet("magnet:?dn=name").is_err());
        assert!(parse_magnet("http://example/").is_err());
        assert!(parse_magnet("magnet:?xt=urn:btih:nothex").is_err());
    }
}
