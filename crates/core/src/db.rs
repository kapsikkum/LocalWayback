//! Database connection, pragmas and migrations.

use std::path::Path;
use std::str::FromStr;
use std::time::Duration;

use sqlx::SqlitePool;
use sqlx::migrate::Migrator;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous};

use crate::config::DatabaseConfig;
use crate::error::{CoreError, Result};

/// SQLite migrator embedded from the workspace `migrations/` directory.
pub static MIGRATOR: Migrator = sqlx::migrate!("../../migrations");

/// Open the database, applying the pragmas required for crash safety.
pub async fn connect(config: &DatabaseConfig) -> Result<SqlitePool> {
    let url = config.url.trim();
    let in_memory = is_memory_url(url);

    if !in_memory
        && let Some(path) = file_path_from_url(url)
        && let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(|err| {
            CoreError::Config(format!(
                "cannot create database directory {}: {err}",
                parent.display()
            ))
        })?;
    }

    let mut options = SqliteConnectOptions::from_str(url)
        .map_err(|err| CoreError::Config(format!("invalid database.url: {err}")))?
        .create_if_missing(true)
        .foreign_keys(true)
        .busy_timeout(Duration::from_millis(5_000))
        .synchronous(SqliteSynchronous::Normal);

    if !in_memory {
        options = options.journal_mode(SqliteJournalMode::Wal);
    }

    let max_connections = if in_memory {
        1
    } else {
        config.max_connections.max(1)
    };

    let pool = SqlitePoolOptions::new()
        .max_connections(max_connections)
        .acquire_timeout(Duration::from_secs(10))
        .connect_with(options)
        .await
        .map_err(CoreError::Database)?;

    // The file holds password, session and token digests: owner-only.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if !in_memory && let Some(path) = file_path_from_url(url) {
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
        }
    }

    Ok(pool)
}

/// Apply all pending migrations.
pub async fn migrate(pool: &SqlitePool) -> Result<()> {
    MIGRATOR.run(pool).await?;
    Ok(())
}

/// Number of applied migrations.
pub async fn applied_migrations(pool: &SqlitePool) -> Result<i64> {
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM _sqlx_migrations WHERE success = 1")
        .fetch_one(pool)
        .await?;
    Ok(count)
}

/// Fail fast if the connection is unusable.
pub async fn health(pool: &SqlitePool) -> Result<()> {
    sqlx::query("SELECT 1").execute(pool).await?;
    Ok(())
}

/// Ensure `schema_meta` carries an instance id and first-start timestamp.
///
/// Returns the instance id.
pub async fn ensure_instance_meta(pool: &SqlitePool) -> Result<String> {
    let now = crate::ids::now_ms();
    sqlx::query(
        "INSERT INTO schema_meta (key, value) VALUES ('instance_id', ?)
         ON CONFLICT (key) DO NOTHING",
    )
    .bind(crate::ids::new_id())
    .execute(pool)
    .await?;
    sqlx::query(
        "INSERT INTO schema_meta (key, value) VALUES ('first_started_at', ?)
         ON CONFLICT (key) DO NOTHING",
    )
    .bind(now.to_string())
    .execute(pool)
    .await?;
    sqlx::query(
        "INSERT INTO schema_meta (key, value) VALUES ('schema_version', '1')
         ON CONFLICT (key) DO NOTHING",
    )
    .execute(pool)
    .await?;

    let id: String = sqlx::query_scalar("SELECT value FROM schema_meta WHERE key = 'instance_id'")
        .fetch_one(pool)
        .await?;
    Ok(id)
}

pub fn is_memory_url(url: &str) -> bool {
    let trimmed = url.trim();
    trimmed.contains(":memory:") || trimmed.contains("mode=memory")
}

/// Extract the on-disk path from a `sqlite:` URL, if any.
pub fn file_path_from_url(url: &str) -> Option<&Path> {
    let rest = url
        .strip_prefix("sqlite://")
        .or_else(|| url.strip_prefix("sqlite:"))?;
    let path = rest.split('?').next().unwrap_or(rest);
    if path.is_empty() || path == ":memory:" || path.starts_with("file:") {
        return None;
    }
    Some(Path::new(path))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(url: &str) -> DatabaseConfig {
        DatabaseConfig {
            url: url.to_string(),
            max_connections: 2,
        }
    }

    #[tokio::test]
    async fn migrates_and_applies_pragmas() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("test.db");
        let url = format!("sqlite://{}", db_path.display());
        let pool = connect(&config(&url)).await.expect("connect");
        migrate(&pool).await.expect("migrate");

        let journal: String = sqlx::query_scalar("PRAGMA journal_mode")
            .fetch_one(&pool)
            .await
            .expect("pragma");
        assert_eq!(journal.to_lowercase(), "wal");

        let foreign_keys: i64 = sqlx::query_scalar("PRAGMA foreign_keys")
            .fetch_one(&pool)
            .await
            .expect("pragma");
        assert_eq!(foreign_keys, 1);

        let synchronous: i64 = sqlx::query_scalar("PRAGMA synchronous")
            .fetch_one(&pool)
            .await
            .expect("pragma");
        assert_eq!(synchronous, 1, "synchronous=NORMAL");

        // Migrations are idempotent.
        migrate(&pool).await.expect("second migrate");
        assert!(applied_migrations(&pool).await.expect("count") >= 1);

        let instance = ensure_instance_meta(&pool).await.expect("meta");
        assert_eq!(instance.len(), 26);

        let tables: Vec<String> =
            sqlx::query_scalar("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")
                .fetch_all(&pool)
                .await
                .expect("tables");
        for expected in [
            "blobs",
            "storage_tiers",
            "blob_replicas",
            "items",
            "origin_checks",
            "item_derivatives",
            "collections",
            "item_collections",
            "tags",
            "item_tags",
            "jobs",
            "audit_log",
            "users",
            "api_tokens",
            "sessions",
            "notifications",
            "secrets",
            "schema_meta",
        ] {
            assert!(
                tables.iter().any(|t| t == expected),
                "missing table {expected}"
            );
        }
    }

    #[tokio::test]
    async fn in_memory_database_works() {
        let pool = connect(&config("sqlite::memory:")).await.expect("connect");
        migrate(&pool).await.expect("migrate");
        health(&pool).await.expect("health");
    }

    #[test]
    fn parses_paths_from_urls() {
        assert_eq!(
            file_path_from_url("sqlite:///var/lib/x.db"),
            Some(Path::new("/var/lib/x.db"))
        );
        assert_eq!(
            file_path_from_url("sqlite://./data/x.db?mode=rwc"),
            Some(Path::new("./data/x.db"))
        );
        assert_eq!(file_path_from_url("sqlite::memory:"), None);
    }
}
