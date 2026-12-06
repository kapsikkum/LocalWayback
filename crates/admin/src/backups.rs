//! Database snapshots (`VACUUM INTO`), checksum verification and deletion.
//!
//! A backup is a single SQLite file with a recorded SHA-256. Verification
//! re-hashes the file on disk and updates the row, so the UI never shows
//! "verified" for bytes nobody checked. Restore is deliberately a CLI operation
//! (see `docs/OPERATIONS.md`); this module does not overwrite a live database.

use std::path::{Path, PathBuf};

use localwayback_core::db;
use localwayback_core::ids::{new_id, now_ms};
use serde::Serialize;
use sha2::{Digest, Sha256};
use sqlx::AnyPool;
use time::OffsetDateTime;
use time::macros::format_description;
use tokio::fs::File;
use tokio::io::AsyncReadExt;

use crate::commands;
use crate::error::{AdminError, Result};
use crate::state::AdminState;

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct BackupRecord {
    pub id: String,
    pub filename: String,
    pub path: String,
    pub size_bytes: i64,
    pub sha256_hex: String,
    pub state: String,
    pub created_at: i64,
    pub verified_at: Option<i64>,
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct VerificationResult {
    pub id: String,
    pub ok: bool,
    pub state: String,
    pub expected_sha256: String,
    pub actual_sha256: Option<String>,
    pub size_bytes: i64,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DeleteResult {
    pub id: String,
    pub deleted: bool,
    pub file_removed: bool,
}

const BACKUP_COLUMNS: &str = "id, filename, path, size_bytes, sha256_hex, state,
     created_at, verified_at, last_error";

/// Create a timestamped snapshot under `<data_dir>/backups`.
pub async fn create(state: &AdminState) -> Result<BackupRecord> {
    state.ensure_enabled()?;
    if db::is_postgres() {
        return Err(AdminError::Invalid(
            "PostgreSQL backups are created with pg_dump, not the admin snapshot button. \
             Run `pg_dump --format=custom --file=... $LW_DB_URL` from the host."
                .to_string(),
        ));
    }
    let config = state.config()?;
    let data_dir = state.data_dir()?;
    let db_path = db::file_path_from_url(&config.database.url).ok_or_else(|| {
        AdminError::Invalid(
            "database.url is not a file-backed SQLite database; VACUUM INTO needs a file"
                .to_string(),
        )
    })?;
    if !db_path.exists() {
        return Err(AdminError::Invalid(format!(
            "database file {} does not exist",
            db_path.display()
        )));
    }

    let backup_dir = data_dir.join("backups");
    tokio::fs::create_dir_all(&backup_dir)
        .await
        .map_err(io_error)?;

    let now = OffsetDateTime::now_utc();
    let stamp = now
        .format(format_description!(
            "[year][month][day]T[hour][minute][second]Z"
        ))
        .unwrap_or_else(|_| now.unix_timestamp().to_string());
    let id = new_id();
    let filename = format!(
        "localwayback-{stamp}-{}.db",
        &id[id.len().saturating_sub(8)..]
    );
    let path = backup_dir.join(&filename);
    if path.exists() {
        return Err(AdminError::Conflict(format!(
            "backup file {} already exists",
            path.display()
        )));
    }

    let path_text = path.to_string_lossy().into_owned();
    let escaped = path_text.replace('\'', "''");
    let sql = format!("VACUUM INTO '{escaped}'");
    if let Err(err) = localwayback_core::db::query(&sql)
        .execute(&state.pool)
        .await
    {
        let _ = tokio::fs::remove_file(&path).await;
        return Err(AdminError::Database(err));
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = tokio::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).await;
    }

    let metadata = tokio::fs::metadata(&path).await.map_err(io_error)?;
    let size_bytes = i64::try_from(metadata.len()).unwrap_or(i64::MAX);
    let sha256_hex = sha256_file(&path).await.map_err(io_error)?;
    let created_at = now_ms();

    localwayback_core::db::query(
        "INSERT INTO backups
             (id, filename, path, size_bytes, sha256_hex, state, created_at)
         VALUES (?, ?, ?, ?, ?, 'created', ?)",
    )
    .bind(&id)
    .bind(&filename)
    .bind(&path_text)
    .bind(size_bytes)
    .bind(&sha256_hex)
    .bind(created_at)
    .execute(&state.pool)
    .await?;

    let record = get(&state.pool, &id).await?;
    commands::audit_change(
        state,
        "backup.create",
        "backup",
        &id,
        serde_json::json!({
            "filename": filename,
            "size_bytes": size_bytes,
            "sha256": sha256_hex,
        }),
    )
    .await?;
    Ok(record)
}

/// List snapshots newest first.
pub async fn list(pool: &AnyPool) -> Result<Vec<BackupRecord>> {
    let sql = format!("SELECT {BACKUP_COLUMNS} FROM backups ORDER BY created_at DESC, id DESC");
    let rows = localwayback_core::db::query_as::<BackupRecord>(&sql)
        .fetch_all(pool)
        .await?;
    Ok(rows)
}

pub async fn get(pool: &AnyPool, id: &str) -> Result<BackupRecord> {
    let sql = format!("SELECT {BACKUP_COLUMNS} FROM backups WHERE id = ?");
    localwayback_core::db::query_as::<BackupRecord>(&sql)
        .bind(id)
        .fetch_optional(pool)
        .await?
        .ok_or_else(|| AdminError::NotFound(format!("backup {id}")))
}

/// Re-hash the file and record whether it still matches.
pub async fn verify(state: &AdminState, id: &str) -> Result<VerificationResult> {
    state.ensure_enabled()?;
    let record = get(&state.pool, id).await?;
    let path = PathBuf::from(&record.path);
    let checked_at = now_ms();

    let (state_name, actual_sha256, size_bytes, error) = match tokio::fs::metadata(&path).await {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => (
            "missing".to_string(),
            None,
            record.size_bytes,
            Some("backup file is missing on disk".to_string()),
        ),
        Err(err) => (
            "missing".to_string(),
            None,
            record.size_bytes,
            Some(format!("cannot stat backup file: {err}")),
        ),
        Ok(metadata) => {
            let size = i64::try_from(metadata.len()).unwrap_or(i64::MAX);
            match sha256_file(&path).await {
                Ok(actual) if actual == record.sha256_hex => {
                    ("verified".to_string(), Some(actual), size, None)
                }
                Ok(actual) => {
                    let error = format!(
                        "checksum mismatch: expected {}, got {}",
                        record.sha256_hex, actual
                    );
                    ("mismatch".to_string(), Some(actual), size, Some(error))
                }
                Err(err) => (
                    "missing".to_string(),
                    None,
                    size,
                    Some(format!("cannot read backup file: {err}")),
                ),
            }
        }
    };

    localwayback_core::db::query(
        "UPDATE backups SET state = ?, verified_at = ?, last_error = ? WHERE id = ?",
    )
    .bind(&state_name)
    .bind(checked_at)
    .bind(error.as_deref())
    .bind(id)
    .execute(&state.pool)
    .await?;

    commands::audit_change(
        state,
        "backup.verify",
        "backup",
        id,
        serde_json::json!({
            "ok": state_name == "verified",
            "state": state_name,
            "actual_sha256": actual_sha256,
            "error": error,
        }),
    )
    .await?;

    Ok(VerificationResult {
        id: id.to_string(),
        ok: state_name == "verified",
        state: state_name,
        expected_sha256: record.sha256_hex,
        actual_sha256,
        size_bytes,
        error,
    })
}

/// Remove the row and the file it names.
pub async fn delete(state: &AdminState, id: &str) -> Result<DeleteResult> {
    state.ensure_enabled()?;
    let record = get(&state.pool, id).await?;
    let path = PathBuf::from(&record.path);
    let file_removed = match tokio::fs::remove_file(&path).await {
        Ok(()) => true,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => false,
        Err(err) => {
            return Err(AdminError::Invalid(format!(
                "cannot remove {}: {err}",
                path.display()
            )));
        }
    };
    localwayback_core::db::query("DELETE FROM backups WHERE id = ?")
        .bind(id)
        .execute(&state.pool)
        .await?;
    commands::audit_change(
        state,
        "backup.delete",
        "backup",
        id,
        serde_json::json!({
            "filename": record.filename,
            "path": record.path,
            "file_removed": file_removed,
        }),
    )
    .await?;
    Ok(DeleteResult {
        id: id.to_string(),
        deleted: true,
        file_removed,
    })
}

async fn sha256_file(path: &Path) -> std::io::Result<String> {
    let mut file = File::open(path).await?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer).await?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hex::encode(hasher.finalize()))
}

fn io_error(err: std::io::Error) -> AdminError {
    AdminError::Invalid(format!("backup I/O failed: {err}"))
}
