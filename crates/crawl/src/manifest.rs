//! Per-run JSONL manifest (§8.5.5).
//!
//! One line per fetch: `url, status, mime, digest, size, outcome, timestamp`.
//! The manifest is a small ordinary item, so "what did I capture?" is a cheap
//! query and an easy export.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tokio::io::AsyncWriteExt;

use crate::error::Result;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManifestLine {
    pub url: String,
    pub status: Option<i64>,
    pub mime: Option<String>,
    pub digest: Option<String>,
    pub size: u64,
    /// `captured | revisited | skipped | failed | redirect | not_modified`.
    pub outcome: String,
    pub timestamp: String,
}

#[derive(Debug)]
pub struct ManifestWriter {
    path: PathBuf,
    file: Option<tokio::fs::File>,
    lines: u64,
}

impl ManifestWriter {
    pub async fn create(dir: &Path, run_id: &str) -> Result<Self> {
        tokio::fs::create_dir_all(dir).await?;
        let path = dir.join(format!("crawl-{run_id}-manifest.jsonl"));
        let file = tokio::fs::File::create(&path).await?;
        Ok(Self {
            path,
            file: Some(file),
            lines: 0,
        })
    }

    pub async fn push(&mut self, line: &ManifestLine) -> Result<()> {
        let Some(file) = self.file.as_mut() else {
            return Ok(());
        };
        let mut json = serde_json::to_vec(line)?;
        json.push(b'\n');
        file.write_all(&json).await?;
        self.lines += 1;
        Ok(())
    }

    /// Flush, fsync and return the path. The caller renames it if needed.
    pub async fn finish(mut self) -> Result<(PathBuf, u64)> {
        if let Some(mut file) = self.file.take() {
            file.flush().await?;
            file.sync_all().await?;
        }
        Ok((self.path, self.lines))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// Parse a manifest written by this module (used by tests and export).
pub fn parse_lines(text: &str) -> Vec<ManifestLine> {
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn manifest_round_trips() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut writer = ManifestWriter::create(dir.path(), "run1")
            .await
            .expect("create");
        writer
            .push(&ManifestLine {
                url: "https://example.org/".to_string(),
                status: Some(200),
                mime: Some("text/html".to_string()),
                digest: Some("sha256:abc".to_string()),
                size: 12,
                outcome: "captured".to_string(),
                timestamp: "20261102030405".to_string(),
            })
            .await
            .expect("push");
        let (path, lines) = writer.finish().await.expect("finish");
        assert_eq!(lines, 1);
        let text = std::fs::read_to_string(path).expect("read");
        let parsed = parse_lines(&text);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].status, Some(200));
    }
}
