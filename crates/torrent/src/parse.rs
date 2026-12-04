//! Torrent validation and index construction.
//!
//! Every rejection carries a human-readable reason. The caller records it and
//! never inserts a `torrents` row.

use std::collections::HashSet;

use localwayback_ingest::detect;
use sha2::Digest;

use crate::bencode::{self, Value};
use crate::error::{Result, TorrentError};
use crate::model::{ParsedFile, ParsedTorrent, ParsedTracker};

pub const MAX_TORRENT_BYTES: usize = 64 * 1024 * 1024;
pub const MAX_TOTAL_BYTES: u64 = 4 * 1024 * 1024 * 1024 * 1024;
pub const MAX_FILES: usize = 100_000;
pub const MIN_PIECE_LENGTH: i64 = 16 * 1024;
pub const MAX_PIECE_LENGTH: i64 = 64 * 1024 * 1024;
const MAX_PATH_CHARS: usize = 4_096;
const MAX_URL_CHARS: usize = 2_048;

pub fn parse_torrent(data: &[u8]) -> Result<ParsedTorrent> {
    if data.len() > MAX_TORRENT_BYTES {
        return Err(TorrentError::TooLarge);
    }
    if data.is_empty() {
        return Err(TorrentError::Invalid("empty .torrent file".to_string()));
    }
    let document = bencode::parse(data)?;
    let root = document
        .root
        .as_dict()
        .ok_or_else(|| TorrentError::Invalid("top-level value is not a dictionary".to_string()))?;
    let info = value(root, "info")
        .and_then(Value::as_dict)
        .ok_or_else(|| TorrentError::Invalid("missing info dictionary".to_string()))?;

    let meta_version = value(info, "meta version").and_then(Value::as_int);
    let has_v1 = value(info, "pieces").is_some()
        || value(info, "files").is_some()
        || value(info, "length").is_some();
    let has_v2_tree = value(info, "file tree").is_some();
    let is_v2 = meta_version == Some(2) || has_v2_tree;
    if meta_version == Some(2) && !has_v2_tree {
        return Err(TorrentError::Invalid(
            "v2 info dictionary has no file tree".to_string(),
        ));
    }
    if !has_v1 && !is_v2 {
        return Err(TorrentError::Invalid(
            "info dictionary has neither v1 pieces/files nor a v2 file tree".to_string(),
        ));
    }

    let piece_length = validate_piece_length(info, has_v1)?;

    let mut files = Vec::new();
    let mut total_bytes = 0u64;
    if has_v1 {
        let (v1_files, v1_total) = parse_v1_files(info)?;
        files = v1_files;
        total_bytes = v1_total;
        validate_pieces(info, piece_length.unwrap_or(0), total_bytes)?;
    }

    if is_v2 {
        let (v2_files, v2_total) = parse_v2_file_tree(info)?;
        if v2_total > MAX_TOTAL_BYTES {
            return Err(TorrentError::Invalid(format!(
                "v2 torrent total {v2_total} bytes exceeds the 4 TiB limit"
            )));
        }
        if !has_v1 {
            files = v2_files;
            total_bytes = v2_total;
        }
    }

    if files.len() > MAX_FILES {
        return Err(TorrentError::Invalid(format!(
            "torrent lists {} files; the limit is {MAX_FILES}",
            files.len()
        )));
    }
    if total_bytes > MAX_TOTAL_BYTES {
        return Err(TorrentError::Invalid(format!(
            "torrent total {total_bytes} bytes exceeds the 4 TiB limit"
        )));
    }

    let mut seen = HashSet::with_capacity(files.len());
    for file in &files {
        if !seen.insert(file.path.clone()) {
            return Err(TorrentError::Invalid(format!(
                "duplicate file path after sanitisation: {:?}",
                file.path
            )));
        }
    }

    let (info_hash, info_hash_v2) = hashes(&document.info_raw, has_v1, is_v2);
    let name = display_name(value(info, "name").and_then(Value::as_bytes));
    let trackers = parse_trackers(root);
    let webseeds = parse_webseeds(root);
    let comment = text_field(root, "comment");
    let created_by = text_field(root, "created by");
    let creation_date = value(root, "creation date")
        .and_then(Value::as_int)
        .filter(|value| *value > 0)
        .map(|seconds| seconds.saturating_mul(1000));
    let private = value(info, "private")
        .and_then(Value::as_int)
        .is_some_and(|value| value != 0);
    let kind = classify(&files);
    let is_hybrid = has_v1 && is_v2;

    Ok(ParsedTorrent {
        info_hash,
        info_hash_v2,
        name,
        total_bytes,
        piece_length,
        files,
        trackers,
        webseeds,
        comment,
        created_by,
        creation_date,
        private,
        is_hybrid,
        kind,
    })
}

fn value<'a>(entries: &'a [(Vec<u8>, Value)], key: &str) -> Option<&'a Value> {
    entries
        .iter()
        .find_map(|(name, value)| (name.as_slice() == key.as_bytes()).then_some(value))
}

fn validate_piece_length(info: &[(Vec<u8>, Value)], has_v1: bool) -> Result<Option<i64>> {
    let Some(value) = value(info, "piece length") else {
        if has_v1 {
            return Err(TorrentError::Invalid(
                "missing piece length in the info dictionary".to_string(),
            ));
        }
        return Ok(None);
    };
    let piece_length = value
        .as_int()
        .ok_or_else(|| TorrentError::Invalid("piece length is not an integer".to_string()))?;
    if piece_length < MIN_PIECE_LENGTH || piece_length > MAX_PIECE_LENGTH {
        return Err(TorrentError::Invalid(format!(
            "piece length {piece_length} is outside {MIN_PIECE_LENGTH}..={MAX_PIECE_LENGTH}"
        )));
    }
    if piece_length & (piece_length - 1) != 0 {
        return Err(TorrentError::Invalid(format!(
            "piece length {piece_length} is not a power of two"
        )));
    }
    Ok(Some(piece_length))
}

fn parse_v1_files(info: &[(Vec<u8>, Value)]) -> Result<(Vec<ParsedFile>, u64)> {
    let mut files = Vec::new();
    let mut total = 0u64;

    if let Some(entries) = value(info, "files") {
        let entries = entries
            .as_list()
            .ok_or_else(|| TorrentError::Invalid("v1 files value is not a list".to_string()))?;
        for (idx, entry) in entries.iter().enumerate() {
            let entry = entry.as_dict().ok_or_else(|| {
                TorrentError::Invalid(format!("v1 file entry {idx} is not a dictionary"))
            })?;
            let size = non_negative(entry, "length", &format!("v1 file {idx} length"))?;
            let components = path_components(entry, idx)?;
            let path = sanitise_path(&components)?;
            total = total
                .checked_add(size)
                .ok_or_else(|| TorrentError::Invalid("total size overflow".to_string()))?;
            files.push(ParsedFile {
                idx: idx as i64,
                path,
                size_bytes: size,
            });
            if files.len() > MAX_FILES {
                return Err(TorrentError::Invalid(format!(
                    "torrent lists more than {MAX_FILES} files"
                )));
            }
        }
        return Ok((files, total));
    }

    let size = non_negative(info, "length", "v1 length")?;
    let name = value(info, "name")
        .and_then(Value::as_bytes)
        .ok_or_else(|| TorrentError::Invalid("v1 single-file torrent has no name".to_string()))?;
    let name = std::str::from_utf8(name)
        .map_err(|_| TorrentError::Invalid("torrent name is not UTF-8".to_string()))?;
    let path = sanitise_path(&[name.to_string()])?;
    files.push(ParsedFile {
        idx: 0,
        path,
        size_bytes: size,
    });
    Ok((files, size))
}

fn parse_v2_file_tree(info: &[(Vec<u8>, Value)]) -> Result<(Vec<ParsedFile>, u64)> {
    let tree = value(info, "file tree")
        .and_then(Value::as_dict)
        .ok_or_else(|| TorrentError::Invalid("v2 file tree is not a dictionary".to_string()))?;
    let mut files = Vec::new();
    let mut total = 0u64;
    walk_v2(tree, &mut Vec::new(), &mut files, &mut total)?;
    Ok((files, total))
}

fn walk_v2(
    entries: &[(Vec<u8>, Value)],
    prefix: &mut Vec<String>,
    files: &mut Vec<ParsedFile>,
    total: &mut u64,
) -> Result<()> {
    for (raw_name, child) in entries {
        if raw_name.is_empty() {
            continue;
        }
        let name = std::str::from_utf8(raw_name)
            .map_err(|_| TorrentError::Invalid("v2 path is not UTF-8".to_string()))?;
        validate_component(name)?;
        prefix.push(name.to_string());
        let child_entries = child.as_dict().ok_or_else(|| {
            TorrentError::Invalid(format!("v2 path {:?} is not a dictionary", name))
        })?;

        if let Some(leaf) = value(child_entries, "") {
            let leaf = leaf.as_dict().ok_or_else(|| {
                TorrentError::Invalid(format!("v2 file leaf {:?} is not a dictionary", name))
            })?;
            let size = non_negative(leaf, "length", &format!("v2 file {name} length"))?;
            *total = total
                .checked_add(size)
                .ok_or_else(|| TorrentError::Invalid("total size overflow".to_string()))?;
            files.push(ParsedFile {
                idx: files.len() as i64,
                path: prefix.join("/"),
                size_bytes: size,
            });
            if files.len() > MAX_FILES {
                prefix.pop();
                return Err(TorrentError::Invalid(format!(
                    "torrent lists more than {MAX_FILES} files"
                )));
            }
        } else {
            walk_v2(child_entries, prefix, files, total)?;
        }
        prefix.pop();
    }
    Ok(())
}

fn non_negative(entries: &[(Vec<u8>, Value)], key: &str, label: &str) -> Result<u64> {
    let value =
        value(entries, key).ok_or_else(|| TorrentError::Invalid(format!("{label} is missing")))?;
    let value = value
        .as_int()
        .ok_or_else(|| TorrentError::Invalid(format!("{label} is not an integer")))?;
    u64::try_from(value).map_err(|_| TorrentError::Invalid(format!("{label} is negative")))
}

fn path_components(entries: &[(Vec<u8>, Value)], idx: usize) -> Result<Vec<String>> {
    let path = value(entries, "path")
        .ok_or_else(|| TorrentError::Invalid(format!("v1 file {idx} has no path")))?;
    let path = path
        .as_list()
        .ok_or_else(|| TorrentError::Invalid(format!("v1 file {idx} path is not a list")))?;
    if path.is_empty() {
        return Err(TorrentError::Invalid(format!(
            "v1 file {idx} has an empty path"
        )));
    }
    let mut components = Vec::with_capacity(path.len());
    for component in path {
        let bytes = component.as_bytes().ok_or_else(|| {
            TorrentError::Invalid(format!("v1 file {idx} path component is not bytes"))
        })?;
        let text = std::str::from_utf8(bytes)
            .map_err(|_| TorrentError::Invalid(format!("v1 file {idx} path is not UTF-8")))?;
        validate_component(text)?;
        components.push(text.to_string());
    }
    Ok(components)
}

fn validate_pieces(info: &[(Vec<u8>, Value)], piece_length: i64, total: u64) -> Result<()> {
    let pieces = value(info, "pieces")
        .and_then(Value::as_bytes)
        .ok_or_else(|| TorrentError::Invalid("v1 torrent has no pieces".to_string()))?;
    if !pieces.len().is_multiple_of(20) {
        return Err(TorrentError::Invalid(format!(
            "pieces length {} is not a multiple of 20",
            pieces.len()
        )));
    }
    let piece_length = u64::try_from(piece_length)
        .map_err(|_| TorrentError::Invalid("piece length is negative".to_string()))?;
    let expected = total.div_ceil(piece_length.max(1));
    let actual = (pieces.len() / 20) as u64;
    if actual != expected {
        return Err(TorrentError::Invalid(format!(
            "pieces contains {actual} hashes but the file list needs {expected}"
        )));
    }
    Ok(())
}

fn sanitise_path(components: &[String]) -> Result<String> {
    if components.is_empty() {
        return Err(TorrentError::Invalid("empty file path".to_string()));
    }
    let mut path = String::new();
    for (index, component) in components.iter().enumerate() {
        validate_component(component)?;
        if index > 0 {
            path.push('/');
        }
        path.push_str(component);
    }
    if path.chars().count() > MAX_PATH_CHARS {
        return Err(TorrentError::Invalid(format!(
            "path exceeds {MAX_PATH_CHARS} characters"
        )));
    }
    Ok(path)
}

fn validate_component(component: &str) -> Result<()> {
    if component.is_empty() {
        return Err(TorrentError::Invalid("empty path component".to_string()));
    }
    if component == "." || component == ".." {
        return Err(TorrentError::Invalid(format!(
            "path traversal component {component:?}"
        )));
    }
    if component.chars().any(char::is_control) {
        return Err(TorrentError::Invalid(format!(
            "control character in path component {component:?}"
        )));
    }
    if component.contains('/') || component.contains('\\') {
        return Err(TorrentError::Invalid(format!(
            "path separator in path component {component:?}"
        )));
    }
    if is_windows_drive(component) {
        return Err(TorrentError::Invalid(format!(
            "absolute Windows drive in path component {component:?}"
        )));
    }
    if is_windows_device(component) {
        return Err(TorrentError::Invalid(format!(
            "Windows device name in path component {component:?}"
        )));
    }
    Ok(())
}

fn is_windows_drive(component: &str) -> bool {
    let bytes = component.as_bytes();
    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

fn is_windows_device(component: &str) -> bool {
    let base = component
        .split('.')
        .next()
        .unwrap_or(component)
        .trim_end_matches(' ')
        .to_ascii_uppercase();
    matches!(
        base.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

fn hashes(info_raw: &[u8], has_v1: bool, is_v2: bool) -> (String, Option<String>) {
    let v1 = has_v1.then(|| format!("{:x}", sha1::Sha1::digest(info_raw)));
    let v2 = is_v2.then(|| format!("{:x}", sha2::Sha256::digest(info_raw)));
    match (v1, v2) {
        (Some(v1), v2) => (v1, v2),
        (None, Some(v2)) => (v2.clone(), Some(v2)),
        (None, None) => unreachable!("validation requires v1 or v2"),
    }
}

fn parse_trackers(root: &[(Vec<u8>, Value)]) -> Vec<ParsedTracker> {
    let mut trackers = Vec::new();
    let mut seen = HashSet::new();
    if let Some(url) = value(root, "announce")
        .and_then(Value::as_bytes)
        .and_then(valid_url)
        && seen.insert(url.clone())
    {
        trackers.push(ParsedTracker {
            url,
            tier: 0,
            kind: "announce".to_string(),
        });
    }
    if let Some(groups) = value(root, "announce-list").and_then(Value::as_list) {
        for (tier, group) in groups.iter().enumerate() {
            let Some(group) = group.as_list() else {
                continue;
            };
            for entry in group {
                let Some(url) = entry.as_bytes().and_then(valid_url) else {
                    continue;
                };
                if seen.insert(url.clone()) {
                    trackers.push(ParsedTracker {
                        url,
                        tier: i64::try_from(tier).unwrap_or(i64::MAX),
                        kind: "announce-list".to_string(),
                    });
                }
            }
        }
    }
    trackers
}

fn parse_webseeds(root: &[(Vec<u8>, Value)]) -> Vec<String> {
    let mut webseeds = Vec::new();
    let mut seen = HashSet::new();
    let Some(value) = value(root, "url-list") else {
        return webseeds;
    };
    let entries: Vec<&Value> = match value {
        Value::Bytes(_) => vec![value],
        Value::List(items) => items.iter().collect(),
        _ => return webseeds,
    };
    for entry in entries {
        let Some(url) = entry.as_bytes().and_then(valid_url) else {
            continue;
        };
        if (url.starts_with("http://") || url.starts_with("https://")) && seen.insert(url.clone()) {
            webseeds.push(url);
        }
    }
    webseeds
}

fn valid_url(bytes: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(bytes).ok()?.trim();
    if text.is_empty() || text.chars().count() > MAX_URL_CHARS || text.chars().any(char::is_control)
    {
        return None;
    }
    Some(text.to_string())
}

fn text_field(root: &[(Vec<u8>, Value)], key: &str) -> Option<String> {
    let text = std::str::from_utf8(value(root, key)?.as_bytes()?).ok()?;
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| trimmed.chars().take(4_096).collect())
}

fn display_name(raw: Option<&[u8]>) -> String {
    let name = raw
        .and_then(|bytes| std::str::from_utf8(bytes).ok())
        .unwrap_or("unnamed torrent");
    let cleaned: String = name
        .chars()
        .map(|ch| if ch.is_control() { '_' } else { ch })
        .take(255)
        .collect();
    let cleaned = cleaned.trim();
    if cleaned.is_empty() {
        "unnamed torrent".to_string()
    } else {
        cleaned.to_string()
    }
}

fn classify(files: &[ParsedFile]) -> String {
    use std::collections::HashMap;
    let mut counts: HashMap<&'static str, usize> = HashMap::new();
    for file in files {
        let detected = detect(&[], &file.path, None);
        let kind = detected.media_kind.as_str();
        if kind != "other" {
            *counts.entry(kind).or_default() += 1;
        }
    }
    counts
        .into_iter()
        .max_by(|left, right| left.1.cmp(&right.1).then_with(|| right.0.cmp(left.0)))
        .map(|(kind, _)| kind.to_string())
        .unwrap_or_else(|| "other".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(name: &str, length: u64, piece_length: i64, pieces: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(b"d4:name");
        out.extend_from_slice(format!("{}:{}", name.len(), name).as_bytes());
        out.extend_from_slice(format!("12:piece lengthi{piece_length}e").as_bytes());
        out.extend_from_slice(format!("6:pieces{}:", pieces.len()).as_bytes());
        out.extend_from_slice(pieces);
        out.extend_from_slice(format!("6:lengthi{length}ee").as_bytes());
        out
    }

    fn torrent(info: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(b"d4:info");
        out.extend_from_slice(info);
        out.extend_from_slice(b"e");
        out
    }

    #[test]
    fn parses_v1_and_hashes_the_raw_info_dict() {
        let info = info("hello.bin", 32768, 16384, &[0u8; 40]);
        let parsed = parse_torrent(&torrent(&info)).expect("valid");
        assert_eq!(parsed.files.len(), 1);
        assert_eq!(parsed.files[0].path, "hello.bin");
        assert_eq!(parsed.total_bytes, 32768);
        assert_eq!(parsed.info_hash.len(), 40);
        assert!(parsed.info_hash_v2.is_none());
        assert_eq!(parsed.info_hash, format!("{:x}", sha1::Sha1::digest(&info)));
    }

    #[test]
    fn rejects_path_traversal_and_nul() {
        let mut info = Vec::new();
        info.extend_from_slice(b"d5:filesld6:lengthi1e4:pathl2:..3:etc6:passwdeee");
        info.extend_from_slice(b"12:piece lengthi16384e");
        info.extend_from_slice(b"6:pieces20:");
        info.extend_from_slice(&[0u8; 20]);
        info.extend_from_slice(b"4:name4:teste");
        let error = parse_torrent(&torrent(&info)).expect_err("traversal");
        assert!(error.to_string().contains("traversal"), "{error}");
    }
}
