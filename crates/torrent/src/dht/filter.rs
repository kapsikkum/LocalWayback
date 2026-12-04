//! Cheap discovery filters applied before metadata is stored.

use std::path::Path;

use localwayback_core::config::TorrentsConfig;
use serde::Serialize;

use crate::model::ParsedTorrent;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub enum FilterDecision {
    Accept,
    Skip(String),
}

impl FilterDecision {
    pub fn is_accept(&self) -> bool {
        matches!(self, Self::Accept)
    }
}

pub fn evaluate(config: &TorrentsConfig, parsed: &ParsedTorrent) -> FilterDecision {
    if parsed.total_bytes < config.min_size_bytes {
        return FilterDecision::Skip(format!(
            "size {} below torrents.min_size_bytes {}",
            parsed.total_bytes, config.min_size_bytes
        ));
    }
    if parsed.total_bytes > config.max_size_bytes {
        return FilterDecision::Skip(format!(
            "size {} above torrents.max_size_bytes {}",
            parsed.total_bytes, config.max_size_bytes
        ));
    }
    if parsed.files.len() as u64 > config.max_files {
        return FilterDecision::Skip(format!(
            "{} files exceeds torrents.max_files {}",
            parsed.files.len(),
            config.max_files
        ));
    }
    let name = parsed.name.to_ascii_lowercase();
    if let Some(pattern) = config
        .name_exclude
        .iter()
        .find(|pattern| name.contains(&pattern.to_ascii_lowercase()))
    {
        return FilterDecision::Skip(format!("name matched name_exclude {pattern:?}"));
    }
    if !config.name_include.is_empty()
        && !config
            .name_include
            .iter()
            .any(|pattern| name.contains(&pattern.to_ascii_lowercase()))
    {
        return FilterDecision::Skip("name matched no name_include pattern".to_string());
    }

    if !config.extension_deny.is_empty()
        && parsed.files.iter().any(|file| {
            extension(&file.path).is_some_and(|ext| matches_extension(&config.extension_deny, &ext))
        })
    {
        return FilterDecision::Skip("a file extension matched extension_deny".to_string());
    }
    if !config.extension_allow.is_empty()
        && !parsed.files.iter().any(|file| {
            extension(&file.path)
                .is_some_and(|ext| matches_extension(&config.extension_allow, &ext))
        })
    {
        return FilterDecision::Skip("no file extension matched extension_allow".to_string());
    }
    FilterDecision::Accept
}

fn extension(path: &str) -> Option<String> {
    Path::new(path)
        .extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| ext.trim_start_matches('.').to_ascii_lowercase())
}

fn matches_extension(patterns: &[String], extension: &str) -> bool {
    patterns.iter().any(|pattern| {
        pattern
            .trim()
            .trim_start_matches('*')
            .trim_start_matches('.')
            .eq_ignore_ascii_case(extension)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::ParsedFile;

    fn torrent(name: &str, total: u64, files: &[(&str, u64)]) -> ParsedTorrent {
        ParsedTorrent {
            info_hash: "0".repeat(40),
            info_hash_v2: None,
            name: name.to_string(),
            total_bytes: total,
            piece_length: Some(16_384),
            files: files
                .iter()
                .enumerate()
                .map(|(idx, (path, size))| ParsedFile {
                    idx: idx as i64,
                    path: (*path).to_string(),
                    size_bytes: *size,
                })
                .collect(),
            trackers: Vec::new(),
            webseeds: Vec::new(),
            comment: None,
            created_by: None,
            creation_date: None,
            private: false,
            is_hybrid: false,
            kind: "other".to_string(),
        }
    }

    #[test]
    fn size_name_and_extension_filters_decide() {
        let mut config = TorrentsConfig {
            min_size_bytes: 10,
            max_size_bytes: 100,
            max_files: 10,
            name_exclude: vec!["camrip".to_string()],
            extension_deny: vec!["exe".to_string()],
            extension_allow: Vec::new(),
            ..TorrentsConfig::default()
        };
        assert!(evaluate(&config, &torrent("good.zip", 50, &[("a.zip", 50)])).is_accept());
        assert!(!evaluate(&config, &torrent("small", 9, &[("a.zip", 9)])).is_accept());
        assert!(!evaluate(&config, &torrent("too-big", 101, &[("a.zip", 101)])).is_accept());
        assert!(!evaluate(&config, &torrent("CAMRIP thing", 50, &[("a.zip", 50)])).is_accept());
        assert!(!evaluate(&config, &torrent("bad", 50, &[("run.exe", 50)])).is_accept());
        assert!(!evaluate(&config, &torrent("many", 50, &[("a.zip", 1); 11])).is_accept());

        config.extension_allow = vec!["*.zip".to_string()];
        assert!(evaluate(&config, &torrent("good", 50, &[("a.zip", 50)])).is_accept());
        assert!(!evaluate(&config, &torrent("bad", 50, &[("a.txt", 50)])).is_accept());
    }
}
