//! Database connection, pragmas, migrations and query helpers.
//!
//! The process talks to SQLite or PostgreSQL through SQLx's `Any` driver.
//! Queries are written with `?` placeholders; [`query`] rewrites them to
//! `$1..$n` once per distinct statement so the same SQL runs on both engines.
//! PostgreSQL stores booleans as `BIGINT` (0/1) and uses [`DbBool`] at the
//! Rust boundary, because `Any` cannot decode SQLite's integer booleans.

use std::collections::HashMap;
use std::fmt::{self, Display};
use std::path::Path;
use std::str::FromStr;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{OnceLock, RwLock};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use sqlx::any::{Any, AnyArguments, AnyConnectOptions, AnyPoolOptions};
use sqlx::migrate::Migrator;
use sqlx::query::{Query, QueryAs, QueryScalar};
use sqlx::{AnyPool, Arguments, Connection, Decode, Encode, FromRow, Type};

use crate::config::DatabaseConfig;
use crate::error::{CoreError, Result};

/// SQLite migrator embedded from `migrations/sqlite/`.
pub static MIGRATOR_SQLITE: Migrator = sqlx::migrate!("../../migrations/sqlite");

/// PostgreSQL migrator embedded from `migrations/postgres/`.
pub static MIGRATOR_POSTGRES: Migrator = sqlx::migrate!("../../migrations/postgres");

/// The database engine behind an [`AnyPool`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Backend {
    Any,
    Postgres,
}

impl Backend {
    pub fn from_url(url: &str) -> Result<Self> {
        let trimmed = url.trim();
        if trimmed.starts_with("sqlite:") {
            Ok(Self::Any)
        } else if trimmed.starts_with("postgres://") || trimmed.starts_with("postgresql://") {
            Ok(Self::Postgres)
        } else {
            Err(CoreError::Config(format!(
                "unsupported database.url {:?}: use sqlite: or postgres://",
                crate::config::redact_url(trimmed)
            )))
        }
    }

    pub fn is_postgres(self) -> bool {
        self == Self::Postgres
    }
}

static BACKEND: AtomicU8 = AtomicU8::new(0);

/// The backend selected by [`connect`]. SQLite is the default until a pool is
/// opened; a process talks to exactly one database.
pub fn backend() -> Backend {
    if BACKEND.load(Ordering::Relaxed) == 1 {
        Backend::Postgres
    } else {
        Backend::Any
    }
}

pub fn is_postgres() -> bool {
    backend().is_postgres()
}

/// Boolean stored as `BIGINT` 0/1 on both engines.
///
/// SQLx's `Any` driver cannot decode SQLite's integer storage class into
/// `bool`, and PostgreSQL's native `BOOLEAN` would force every shared query to
/// use `TRUE`/`FALSE`. A small newtype keeps the wire format identical.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct DbBool(pub bool);

impl DbBool {
    pub fn get(self) -> bool {
        self.0
    }
}

impl From<bool> for DbBool {
    fn from(value: bool) -> Self {
        Self(value)
    }
}

impl From<DbBool> for bool {
    fn from(value: DbBool) -> Self {
        value.0
    }
}

impl std::ops::Deref for DbBool {
    type Target = bool;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl Type<Any> for DbBool {
    fn type_info() -> <Any as sqlx::Database>::TypeInfo {
        <i64 as Type<Any>>::type_info()
    }
}

impl<'q> Encode<'q, Any> for DbBool {
    fn encode_by_ref(
        &self,
        buf: &mut <Any as sqlx::Database>::ArgumentBuffer<'q>,
    ) -> std::result::Result<sqlx::encode::IsNull, sqlx::error::BoxDynError> {
        <i64 as Encode<Any>>::encode(i64::from(self.0), buf)
    }
}

impl<'r> Decode<'r, Any> for DbBool {
    fn decode(
        value: <Any as sqlx::Database>::ValueRef<'r>,
    ) -> std::result::Result<Self, sqlx::error::BoxDynError> {
        let number = match <i64 as Decode<Any>>::decode(value.clone()) {
            Ok(number) => number,
            Err(_) => i64::from(<i32 as Decode<Any>>::decode(value)?),
        };
        Ok(Self(number != 0))
    }
}

/// Open the database, applying the pragmas required for crash safety.
pub async fn connect(config: &DatabaseConfig) -> Result<AnyPool> {
    let url = config.url.trim();
    let backend = Backend::from_url(url)?;
    BACKEND.store(u8::from(backend.is_postgres()), Ordering::Relaxed);
    sqlx::any::install_default_drivers();

    let in_memory = is_memory_url(url);

    if backend == Backend::Any
        && !in_memory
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

    // `AnyConnectOptions` is opaque, so the SQLite create flag travels in the
    // URL. PostgreSQL ignores the query string for this purpose.
    let mut connect_url = url.to_string();
    if backend == Backend::Any
        && !in_memory
        && !connect_url.contains("mode=")
        && !connect_url.contains('?')
    {
        connect_url.push_str("?mode=rwc");
    }

    let max_connections = if in_memory {
        1
    } else {
        config.max_connections.max(1)
    };

    let pool = AnyPoolOptions::new()
        .max_connections(max_connections)
        .acquire_timeout(Duration::from_secs(10))
        .after_connect(move |conn, _metadata| {
            Box::pin(async move {
                if backend == Backend::Any {
                    for pragma in [
                        "PRAGMA foreign_keys = ON",
                        "PRAGMA busy_timeout = 5000",
                        "PRAGMA synchronous = NORMAL",
                        "PRAGMA journal_mode = WAL",
                    ] {
                        sqlx::query(pragma).execute(&mut *conn).await?;
                    }
                }
                Ok(())
            })
        })
        .connect_with(
            AnyConnectOptions::from_str(&connect_url)
                .map_err(|err| CoreError::Config(format!("invalid database.url: {err}")))?,
        )
        .await
        .map_err(CoreError::Database)?;

    // The file holds password, session and token digests: owner-only.
    #[cfg(unix)]
    if backend == Backend::Any && !in_memory {
        use std::os::unix::fs::PermissionsExt;
        if let Some(path) = file_path_from_url(url) {
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
        }
    }

    Ok(pool)
}

/// The migration set for the connected backend.
pub fn migrator() -> &'static Migrator {
    if is_postgres() {
        &MIGRATOR_POSTGRES
    } else {
        &MIGRATOR_SQLITE
    }
}

/// Apply all pending migrations for the connected backend.
pub async fn migrate(pool: &AnyPool) -> Result<()> {
    migrator().run(pool).await?;
    Ok(())
}

/// Number of applied migrations.
pub async fn applied_migrations(pool: &AnyPool) -> Result<i64> {
    let count: i64 = query_scalar("SELECT COUNT(*) FROM _sqlx_migrations WHERE success = TRUE")
        .fetch_one(pool)
        .await?;
    Ok(count)
}

/// Begin a transaction that will write.
///
/// SQLite's plain `BEGIN` takes a read snapshot first and upgrades on the first
/// write. If another connection committed in between, that upgrade fails at
/// once with "database is locked" and `busy_timeout` does not apply.
/// `BEGIN IMMEDIATE` waits for the write lock up front instead.
pub async fn begin_write(pool: &AnyPool) -> Result<sqlx::Transaction<'static, Any>> {
    if is_postgres() {
        Ok(pool.begin().await?)
    } else {
        Ok(pool.begin_with("BEGIN IMMEDIATE").await?)
    }
}

/// Fail fast if the connection is unusable.
pub async fn health(pool: &AnyPool) -> Result<()> {
    query("SELECT 1").execute(pool).await?;
    Ok(())
}

/// Ensure `schema_meta` carries an instance id and first-start timestamp.
///
/// Returns the instance id.
pub async fn ensure_instance_meta(pool: &AnyPool) -> Result<String> {
    let now = crate::ids::now_ms();
    query(
        "INSERT INTO schema_meta (key, value) VALUES ('instance_id', ?)
         ON CONFLICT (key) DO NOTHING",
    )
    .bind(crate::ids::new_id())
    .execute(pool)
    .await?;
    query(
        "INSERT INTO schema_meta (key, value) VALUES ('first_started_at', ?)
         ON CONFLICT (key) DO NOTHING",
    )
    .bind(now.to_string())
    .execute(pool)
    .await?;
    query(
        "INSERT INTO schema_meta (key, value) VALUES ('schema_version', '1')
         ON CONFLICT (key) DO NOTHING",
    )
    .execute(pool)
    .await?;

    let id: String = query_scalar("SELECT value FROM schema_meta WHERE key = 'instance_id'")
        .fetch_one(pool)
        .await?;
    Ok(id)
}

/// Rewrite `?` placeholders to `$1..$n`, caching the result.
fn rewrite_placeholders(sql: &str) -> &str {
    if !sql.contains('?') {
        return sql;
    }

    static CACHE: OnceLock<RwLock<HashMap<String, &'static str>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| RwLock::new(HashMap::new()));
    if let Some(cached) = cache.read().expect("sql cache poisoned").get(sql) {
        return cached;
    }

    let mut out = String::with_capacity(sql.len() + 8);
    let mut count = 0usize;
    let mut single = false;
    let mut double = false;
    let mut chars = sql.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\'' if !double => {
                single = !single;
                out.push(ch);
            }
            '"' if !single => {
                double = !double;
                out.push(ch);
            }
            '?' if !single && !double => {
                let mut digits = String::new();
                while let Some(next) = chars.peek().copied().filter(char::is_ascii_digit) {
                    digits.push(next);
                    chars.next();
                }
                if digits.is_empty() {
                    count += 1;
                    out.push('$');
                    out.push_str(&count.to_string());
                } else {
                    let index = digits.parse::<usize>().unwrap_or(count + 1);
                    count = count.max(index);
                    out.push('$');
                    out.push_str(&digits);
                }
            }
            _ => out.push(ch),
        }
    }

    let leaked: &'static str = Box::leak(out.into_boxed_str());
    cache
        .write()
        .expect("sql cache poisoned")
        .insert(sql.to_string(), leaked);
    leaked
}

/// A query with `?` placeholders that runs on SQLite and PostgreSQL.
pub fn query<'q>(sql: &'q str) -> Query<'q, Any, AnyArguments<'q>> {
    sqlx::query(rewrite_placeholders(sql))
}

/// A typed query with `?` placeholders that runs on both engines.
pub fn query_as<'q, O>(sql: &'q str) -> QueryAs<'q, Any, O, AnyArguments<'q>>
where
    O: for<'r> FromRow<'r, sqlx::any::AnyRow>,
{
    sqlx::query_as(rewrite_placeholders(sql))
}

/// A scalar query with `?` placeholders that runs on both engines.
pub fn query_scalar<'q, O>(sql: &'q str) -> QueryScalar<'q, Any, O, AnyArguments<'q>>
where
    (O,): for<'r> FromRow<'r, sqlx::any::AnyRow>,
{
    sqlx::query_scalar(rewrite_placeholders(sql))
}

/// Runtime query builder that emits `$1..$n` so one builder serves both
/// engines. Mirrors the subset of SQLx's `QueryBuilder` used by the repos.
pub struct QueryBuilder<'q> {
    sql: String,
    args: AnyArguments<'q>,
}

impl<'q> QueryBuilder<'q> {
    pub fn new(init: impl Into<String>) -> Self {
        Self {
            sql: init.into(),
            args: AnyArguments::default(),
        }
    }

    pub fn push(&mut self, sql: impl Display) -> &mut Self {
        self.sql.push_str(&sql.to_string());
        self
    }

    pub fn push_bind<T>(&mut self, value: T) -> &mut Self
    where
        T: 'q + Encode<'q, Any> + Type<Any>,
    {
        let index = self.args.len() + 1;
        self.sql.push('$');
        self.sql.push_str(&index.to_string());
        self.args
            .add(value)
            .expect("query builder bind value is not supported by SQLx Any");
        self
    }

    pub fn separated<'a, Sep: Display>(&'a mut self, separator: Sep) -> Separated<'a, 'q, Sep> {
        Separated {
            builder: self,
            separator,
            first: true,
        }
    }

    pub fn build<'a>(&'a mut self) -> Query<'a, Any, AnyArguments<'a>>
    where
        'q: 'a,
    {
        let args = std::mem::take(&mut self.args);
        sqlx::query_with(&self.sql, args)
    }

    pub fn build_query_as<'a, T>(&'a mut self) -> QueryAs<'a, Any, T, AnyArguments<'a>>
    where
        T: for<'r> FromRow<'r, sqlx::any::AnyRow>,
        'q: 'a,
    {
        let args = std::mem::take(&mut self.args);
        sqlx::query_as_with(&self.sql, args)
    }

    pub fn build_query_scalar<'a, T>(&'a mut self) -> QueryScalar<'a, Any, T, AnyArguments<'a>>
    where
        (T,): for<'r> FromRow<'r, sqlx::any::AnyRow>,
        'q: 'a,
    {
        let args = std::mem::take(&mut self.args);
        sqlx::query_scalar_with(&self.sql, args)
    }

    pub fn sql(&self) -> &str {
        &self.sql
    }

    pub fn reset(&mut self) -> &mut Self {
        self.sql.clear();
        self.args = AnyArguments::default();
        self
    }
}

pub struct Separated<'a, 'q, Sep> {
    builder: &'a mut QueryBuilder<'q>,
    separator: Sep,
    first: bool,
}

impl<'a, 'q, Sep: Display> Separated<'a, 'q, Sep> {
    fn separator(&mut self) {
        if !self.first {
            let _ =
                fmt::Write::write_fmt(&mut self.builder.sql, format_args!("{}", self.separator));
        }
        self.first = false;
    }

    pub fn push(&mut self, sql: impl Display) -> &mut Self {
        self.separator();
        self.builder.push(sql);
        self
    }

    pub fn push_unseparated(&mut self, sql: impl Display) -> &mut Self {
        self.builder.push(sql);
        self
    }

    pub fn push_bind<T>(&mut self, value: T) -> &mut Self
    where
        T: 'q + Encode<'q, Any> + Type<Any>,
    {
        self.separator();
        let index = self.builder.args.len() + 1;
        self.builder.sql.push('$');
        self.builder.sql.push_str(&index.to_string());
        self.builder
            .args
            .add(value)
            .expect("query builder bind value is not supported by SQLx Any");
        self
    }

    pub fn push_bind_unseparated<T>(&mut self, value: T) -> &mut Self
    where
        T: 'q + Encode<'q, Any> + Type<Any>,
    {
        let index = self.builder.args.len() + 1;
        self.builder.sql.push('$');
        self.builder.sql.push_str(&index.to_string());
        self.builder
            .args
            .add(value)
            .expect("query builder bind value is not supported by SQLx Any");
        self
    }
}

/// A held scheduler leadership guard. PostgreSQL uses an advisory lock on a
/// dedicated connection; SQLite is single-node and always leads.
pub enum SchedulerGuard {
    Postgres(sqlx::AnyConnection),
    Sqlite,
}

impl SchedulerGuard {
    /// Release leadership, closing the advisory-lock connection.
    pub async fn release(self) -> Result<()> {
        match self {
            SchedulerGuard::Postgres(conn) => conn.close().await.map_err(CoreError::Database),
            SchedulerGuard::Sqlite => Ok(()),
        }
    }
}

/// Try to become the single crawl scheduler for this database.
pub async fn try_scheduler_guard(pool: &AnyPool) -> Result<Option<SchedulerGuard>> {
    if !is_postgres() {
        return Ok(Some(SchedulerGuard::Sqlite));
    }
    let mut conn = pool.acquire().await.map_err(CoreError::Database)?;
    let acquired: bool = query_scalar("SELECT pg_try_advisory_lock(?)")
        .bind(7_635_419_001_i64)
        .fetch_one(&mut *conn)
        .await?;
    if acquired {
        // Session advisory locks survive a return to the pool. Detach this
        // connection so it never returns to the pool, and so a small pool is
        // not permanently short one connection while leadership is held.
        Ok(Some(SchedulerGuard::Postgres(conn.detach())))
    } else {
        Ok(None)
    }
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
        assert_eq!(file_path_from_url("postgres://db/x"), None);
    }

    #[test]
    fn rewrites_placeholders_and_skips_literals() {
        let sql = "SELECT '?' AS q, a FROM t WHERE a = ? AND b = ?";
        assert_eq!(
            rewrite_placeholders(sql),
            "SELECT '?' AS q, a FROM t WHERE a = $1 AND b = $2"
        );
    }
}
