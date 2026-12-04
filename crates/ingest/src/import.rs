//! Folder import (`localwayback import dir`).

use std::path::{Path, PathBuf};

use ignore::WalkBuilder;
use serde::Serialize;

use crate::error::{IngestError, Result};
use crate::service::{IngestRequest, IngestService};

#[derive(Debug, Clone, Default)]
pub struct ImportOptions {
    pub collection_id: Option<String>,
    pub tags: Vec<String>,
    pub placement_key: Option<String>,
    pub pinned: bool,
    pub actor: String,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct ImportReport {
    pub files_seen: u64,
    pub imported: u64,
    pub duplicates: u64,
    pub errors: u64,
    pub bytes: u64,
}

/// Walk `root` respecting `.gitignore`/`.ignore`, skipping symlinks, and ingest
/// every regular file. Individual failures are counted and do not abort the run.
pub async fn import_dir(
    service: &IngestService,
    root: &Path,
    options: ImportOptions,
) -> Result<ImportReport> {
    let metadata = tokio::fs::metadata(root).await?;
    if !metadata.is_dir() {
        return Err(IngestError::InvalidFilename(
            "import path is not a directory".to_string(),
        ));
    }
    let root = tokio::fs::canonicalize(root).await?;

    let (tx, mut rx) = tokio::sync::mpsc::channel::<std::result::Result<PathBuf, String>>(64);
    let walk_root = root.clone();
    tokio::task::spawn_blocking(move || {
        let walker = WalkBuilder::new(&walk_root)
            .hidden(false)
            .git_ignore(true)
            .git_global(false)
            .git_exclude(true)
            .require_git(false)
            .follow_links(false)
            .build();
        for entry in walker {
            match entry {
                Ok(entry) => {
                    if entry
                        .file_type()
                        .map(|kind| kind.is_file())
                        .unwrap_or(false)
                        && tx.blocking_send(Ok(entry.into_path())).is_err()
                    {
                        return;
                    }
                }
                Err(err) => {
                    if tx.blocking_send(Err(err.to_string())).is_err() {
                        return;
                    }
                }
            }
        }
    });

    let mut report = ImportReport::default();
    while let Some(item) = rx.recv().await {
        let path = match item {
            Ok(path) => path,
            Err(message) => {
                tracing::warn!(error = %message, "import walk error");
                report.errors += 1;
                continue;
            }
        };
        report.files_seen += 1;
        let relative = path
            .strip_prefix(&root)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        let filename = path
            .file_name()
            .map(|name| name.to_string_lossy().to_string())
            .unwrap_or_else(|| "upload.bin".to_string());

        let request = IngestRequest {
            collection_id: options.collection_id.clone(),
            tags: options.tags.clone(),
            placement_key: options.placement_key.clone(),
            pinned: options.pinned,
            actor: if options.actor.is_empty() {
                "cli".to_string()
            } else {
                options.actor.clone()
            },
            ..IngestRequest::for_import(filename, relative)
        };

        match service.ingest_path(&path, request).await {
            Ok(outcome) => {
                report.imported += 1;
                report.bytes = report.bytes.saturating_add(outcome.size_bytes);
                if outcome.deduplicated {
                    report.duplicates += 1;
                }
            }
            Err(err) => {
                tracing::warn!(path = %path.display(), error = %err, "import failed");
                report.errors += 1;
            }
        }
    }
    Ok(report)
}
