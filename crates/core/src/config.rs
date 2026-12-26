//! Configuration loading, environment overrides and startup validation.
//!
//! Secrets are wrapped in [`SecretString`], whose `Debug` and `Display`
//! implementations never reveal the value. Tier configuration persisted to the
//! database deliberately omits credentials.

use std::collections::BTreeMap;
use std::fmt;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::Duration;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::domain::{PlacementMode, TierRole};
use crate::error::{CoreError, Result};

/// A string that is redacted from `Debug`/`Display` output.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct SecretString(String);

impl SecretString {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// Reveal the secret. Callers must not log or persist the result.
    pub fn expose(&self) -> &str {
        &self.0
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl fmt::Debug for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.0.is_empty() {
            f.write_str("<unset>")
        } else {
            f.write_str("<redacted>")
        }
    }
}

impl fmt::Display for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<redacted>")
    }
}

impl<'de> Deserialize<'de> for SecretString {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        String::deserialize(deserializer).map(Self)
    }
}

impl Serialize for SecretString {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        // Refuse to serialize secret material; this is only reached if a caller
        // tries to persist a full TierConfig, which is a bug.
        serializer.serialize_str("<redacted>")
    }
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default)]
    pub server: ServerConfig,
    #[serde(default)]
    pub database: DatabaseConfig,
    #[serde(default)]
    pub storage: StorageConfig,
    #[serde(default)]
    pub logging: LoggingConfig,
    #[serde(default)]
    pub auth: AuthConfig,
    #[serde(default)]
    pub uploads: UploadConfig,
    #[serde(default)]
    pub preview: PreviewSettings,
    #[serde(default)]
    pub admin: AdminConfig,
    #[serde(default)]
    pub git: GitConfig,
    /// Torrent metadata and DHT crawling are opt-in. Both require a recorded
    /// acknowledgement in `schema_meta`; the config flag alone never enables
    /// swarm indexing.
    #[serde(default)]
    pub torrents: TorrentsConfig,
    #[serde(default)]
    pub wayback: WaybackConfig,
    #[serde(default)]
    pub crawl: CrawlConfig,
    #[serde(default)]
    pub notifications: NotificationsConfig,
    #[serde(default)]
    pub parity: ParityConfig,
    #[serde(default)]
    pub oai: OaiConfig,
    #[serde(default)]
    pub retention: RetentionConfig,
}

impl Config {
    /// Parse and validate a TOML document.
    pub fn from_toml_str(text: &str) -> Result<Self> {
        let config: Config = toml::from_str(text)
            .map_err(|err| CoreError::Config(format!("invalid TOML: {err}")))?;
        config.validate()?;
        Ok(config)
    }

    /// Load from an explicit path, `LW_CONFIG`, the system path, or defaults.
    pub fn load(explicit: Option<&Path>) -> Result<Self> {
        let path = explicit
            .map(Path::to_path_buf)
            .or_else(|| std::env::var_os("LW_CONFIG").map(PathBuf::from));

        let mut config = match path {
            Some(path) => {
                let text = std::fs::read_to_string(&path).map_err(|err| {
                    CoreError::Config(format!("cannot read config file {}: {err}", path.display()))
                })?;
                Self::from_toml_str(&text)
                    .map_err(|err| CoreError::Config(format!("{}: {err}", path.display())))?
            }
            None => {
                let system = Path::new("/etc/localwayback/config.toml");
                if system.exists() {
                    let text = std::fs::read_to_string(system).map_err(|err| {
                        CoreError::Config(format!(
                            "cannot read config file {}: {err}",
                            system.display()
                        ))
                    })?;
                    Self::from_toml_str(&text)?
                } else {
                    tracing::warn!(
                        "no config file found (looked for $LW_CONFIG and \
                         /etc/localwayback/config.toml); using built-in single-tier defaults"
                    );
                    Self::default()
                }
            }
        };

        config.apply_env()?;
        config.validate()?;
        Ok(config)
    }

    /// Apply `LW_*` environment overrides.
    pub fn apply_env(&mut self) -> Result<()> {
        if let Ok(bind) = std::env::var("LW_BIND") {
            self.server.bind = bind;
        }
        if let Ok(url) = std::env::var("LW_BASE_URL") {
            self.server.base_url = url;
        }
        if let Ok(value) = std::env::var("LW_AUTH_ENABLED") {
            self.auth.enabled = value.parse().map_err(|_| {
                CoreError::Config("LW_AUTH_ENABLED must be true or false".to_string())
            })?;
        }
        if let Ok(value) = std::env::var("LW_CRAWL_ENABLED") {
            self.crawl.enabled = value.parse().map_err(|_| {
                CoreError::Config("LW_CRAWL_ENABLED must be true or false".to_string())
            })?;
        }
        if let Ok(url) = std::env::var("LW_DB_URL") {
            self.database.url = url;
        }
        if let Ok(data) = std::env::var("LW_DATA") {
            self.storage.data_dir = PathBuf::from(data);
        }
        if let Ok(level) = std::env::var("LW_LOG") {
            self.logging.level = level;
        }
        Ok(())
    }

    /// Reject configurations that would fail or behave dangerously at runtime.
    pub fn validate(&self) -> Result<()> {
        self.server.validate()?;
        self.database.validate()?;
        self.storage.validate()?;
        self.auth.validate()?;
        self.uploads.validate()?;
        self.preview.validate()?;
        self.git.validate()?;
        self.torrents.validate()?;
        self.wayback.validate(&self.server.base_url)?;
        self.crawl.validate()?;
        self.notifications.validate()?;
        self.parity.validate()?;
        self.oai.validate()?;
        self.retention.validate()?;
        if !self.auth.enabled && !self.bind_addr()?.ip().is_loopback() {
            return Err(CoreError::Config(format!(
                "auth.enabled = false is only allowed on a loopback bind; \
                 server.bind {:?} is reachable from the network. Enable auth or \
                 bind to 127.0.0.1 / ::1",
                self.server.bind
            )));
        }
        if !self.auth.enabled
            && self.wayback.replay_enabled()
            && let Some(addr) = self.wayback.replay_bind_addr()
            && !addr.ip().is_loopback()
        {
            return Err(CoreError::Config(format!(
                "wayback.replay_bind {addr} must be a loopback address when \
                 auth.enabled = false"
            )));
        }
        if self.uploads.max_chunk_bytes.saturating_add(1_048_576)
            > self.server.request_body_limit_bytes
        {
            return Err(CoreError::Config(format!(
                "uploads.max_chunk_bytes ({}) plus framing overhead must not exceed \
                 server.request_body_limit_bytes ({})",
                self.uploads.max_chunk_bytes, self.server.request_body_limit_bytes
            )));
        }
        Ok(())
    }

    /// Bound socket address for the HTTP server.
    pub fn bind_addr(&self) -> Result<SocketAddr> {
        self.server.bind.parse().map_err(|_| {
            CoreError::Config(format!(
                "server.bind {:?} is not a valid socket address (expected IP:PORT)",
                self.server.bind
            ))
        })
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct ServerConfig {
    pub bind: String,
    /// Public origin used for Secure cookies and absolute links.
    pub base_url: String,
    /// Allow unauthenticated reads when auth is enabled.
    pub public_read: bool,
    /// Number of concurrent job handlers.
    pub workers: usize,
    pub request_body_limit_bytes: u64,
    pub header_read_timeout_secs: u64,
    pub request_timeout_secs: u64,
    pub graceful_shutdown_secs: u64,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            bind: "127.0.0.1:8420".to_string(),
            base_url: "http://127.0.0.1:8420".to_string(),
            public_read: true,
            workers: 4,
            request_body_limit_bytes: 16 * 1024 * 1024,
            header_read_timeout_secs: 15,
            request_timeout_secs: 300,
            graceful_shutdown_secs: 30,
        }
    }
}

impl ServerConfig {
    fn validate(&self) -> Result<()> {
        self.bind.parse::<SocketAddr>().map_err(|_| {
            CoreError::Config(format!(
                "server.bind {:?} is not a valid socket address (expected IP:PORT)",
                self.bind
            ))
        })?;
        if self.base_url.trim().is_empty() {
            return Err(CoreError::Config(
                "server.base_url must not be empty".to_string(),
            ));
        }
        if !(self.base_url.starts_with("http://") || self.base_url.starts_with("https://")) {
            return Err(CoreError::Config(format!(
                "server.base_url {:?} must start with http:// or https://",
                redact_url(&self.base_url)
            )));
        }
        if self
            .base_url
            .split_once("://")
            .map(|(_, rest)| rest.split('/').next().unwrap_or_default())
            .unwrap_or_default()
            .contains('@')
        {
            return Err(CoreError::Config(
                "server.base_url must not embed credentials".to_string(),
            ));
        }
        if !(1..=1024).contains(&self.workers) {
            return Err(CoreError::Config(format!(
                "server.workers must be between 1 and 1024, got {}",
                self.workers
            )));
        }
        if self.request_body_limit_bytes == 0 {
            return Err(CoreError::Config(
                "server.request_body_limit_bytes must be greater than zero".to_string(),
            ));
        }
        if self.header_read_timeout_secs == 0 {
            return Err(CoreError::Config(
                "server.header_read_timeout_secs must be greater than zero".to_string(),
            ));
        }
        if self.request_timeout_secs == 0 {
            return Err(CoreError::Config(
                "server.request_timeout_secs must be greater than zero".to_string(),
            ));
        }
        if self.graceful_shutdown_secs == 0 {
            return Err(CoreError::Config(
                "server.graceful_shutdown_secs must be greater than zero".to_string(),
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct DatabaseConfig {
    pub url: String,
    pub max_connections: u32,
}

impl Default for DatabaseConfig {
    fn default() -> Self {
        Self {
            url: "postgres://localwayback:localwayback@127.0.0.1:5432/localwayback".to_string(),
            max_connections: 8,
        }
    }
}

impl DatabaseConfig {
    fn validate(&self) -> Result<()> {
        if self.url.trim().is_empty() {
            return Err(CoreError::Config(
                "database.url must not be empty".to_string(),
            ));
        }
        let supported = self.url.starts_with("sqlite:")
            || self.url.starts_with("postgres://")
            || self.url.starts_with("postgresql://");
        if !supported {
            return Err(CoreError::Config(format!(
                "database.url {:?} is unsupported; use sqlite:, postgres:// or postgresql://",
                redact_url(&self.url)
            )));
        }
        if !(1..=512).contains(&self.max_connections) {
            return Err(CoreError::Config(format!(
                "database.max_connections must be between 1 and 512, got {}",
                self.max_connections
            )));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct StorageConfig {
    pub data_dir: PathBuf,
    pub trash_retention_days: u32,
    pub verify_sample_pct_per_day: u8,
    pub tiers: Vec<TierConfig>,
    pub placement: PlacementConfig,
}

impl Default for StorageConfig {
    fn default() -> Self {
        Self {
            data_dir: PathBuf::from("./data"),
            trash_retention_days: 14,
            verify_sample_pct_per_day: 2,
            tiers: vec![TierConfig {
                name: "hot".to_string(),
                backend: "local".to_string(),
                role: "hot".to_string(),
                priority: 10,
                writable: true,
                readable: true,
                high_watermark_pct: Some(85),
                low_watermark_pct: Some(70),
                max_bytes: None,
                root: Some(PathBuf::from("./data/hot")),
                ..TierConfig::default()
            }],
            placement: PlacementConfig {
                default: PlacementRule {
                    write: vec!["hot".to_string()],
                    replicate: Vec::new(),
                    mode: PlacementMode::HotThenReplicate,
                    min_bytes: 0,
                    quorum: None,
                },
                rules: BTreeMap::new(),
            },
        }
    }
}

impl StorageConfig {
    fn validate(&self) -> Result<()> {
        if self.data_dir.as_os_str().is_empty() {
            return Err(CoreError::Config(
                "storage.data_dir must not be empty".to_string(),
            ));
        }
        if self.verify_sample_pct_per_day > 100 {
            return Err(CoreError::Config(format!(
                "storage.verify_sample_pct_per_day must be 0..=100, got {}",
                self.verify_sample_pct_per_day
            )));
        }
        if self.tiers.is_empty() {
            return Err(CoreError::Config(
                "storage.tiers must define at least one tier".to_string(),
            ));
        }

        let mut names = std::collections::BTreeSet::new();
        for tier in &self.tiers {
            tier.validate()?;
            if !names.insert(tier.name.as_str()) {
                return Err(CoreError::Config(format!(
                    "storage.tiers contains duplicate tier name {:?}",
                    tier.name
                )));
            }
        }

        self.placement.validate(&names)?;

        let default = &self.placement.default;
        let writable = default.write.iter().any(|name| {
            self.tiers
                .iter()
                .any(|tier| &tier.name == name && tier.writable)
        });
        if !writable {
            return Err(CoreError::Config(
                "storage.placement.default.write must reference at least one writable tier"
                    .to_string(),
            ));
        }
        Ok(())
    }

    /// Look up a tier by name.
    pub fn tier(&self, name: &str) -> Option<&TierConfig> {
        self.tiers.iter().find(|tier| tier.name == name)
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct TierConfig {
    pub name: String,
    /// Backend kind: `local` or `s3`.
    pub backend: String,
    /// `hot`, `warm`, `cold` or `archive`.
    pub role: String,
    /// Read preference; lower is preferred.
    pub priority: i64,
    #[serde(default = "default_true")]
    pub writable: bool,
    #[serde(default = "default_true")]
    pub readable: bool,
    pub high_watermark_pct: Option<u8>,
    pub low_watermark_pct: Option<u8>,
    pub max_bytes: Option<u64>,

    // local backend
    pub root: Option<PathBuf>,

    // s3 backend
    pub bucket: Option<String>,
    pub endpoint: Option<String>,
    pub region: Option<String>,
    #[serde(default)]
    pub access_key: Option<SecretString>,
    #[serde(default)]
    pub secret_key: Option<SecretString>,
    #[serde(default)]
    pub path_style: bool,
    #[serde(default)]
    pub allow_http: bool,
    pub request_timeout_secs: Option<u64>,
    pub max_retries: Option<u32>,
}

impl Default for TierConfig {
    fn default() -> Self {
        Self {
            name: String::new(),
            backend: "local".to_string(),
            role: "hot".to_string(),
            priority: 100,
            writable: true,
            readable: true,
            high_watermark_pct: None,
            low_watermark_pct: None,
            max_bytes: None,
            root: None,
            bucket: None,
            endpoint: None,
            region: None,
            access_key: None,
            secret_key: None,
            path_style: false,
            allow_http: false,
            request_timeout_secs: None,
            max_retries: None,
        }
    }
}

impl TierConfig {
    fn validate(&self) -> Result<()> {
        if self.name.is_empty()
            || !self
                .name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            return Err(CoreError::Config(format!(
                "storage tier name {:?} must be non-empty and contain only letters, digits, '-' or '_'",
                self.name
            )));
        }
        TierRole::from_str(&self.role).map_err(|_| {
            CoreError::Config(format!(
                "storage tier {:?} has invalid role {:?}; expected hot, warm, cold or archive",
                self.name, self.role
            ))
        })?;

        match self.backend.as_str() {
            "local" => {
                let root = self.root.as_ref().ok_or_else(|| {
                    CoreError::Config(format!(
                        "storage tier {:?} uses the local backend but has no root path",
                        self.name
                    ))
                })?;
                if root.as_os_str().is_empty() {
                    return Err(CoreError::Config(format!(
                        "storage tier {:?} root must not be empty",
                        self.name
                    )));
                }
            }
            "s3" => {
                if self.bucket.as_deref().unwrap_or_default().is_empty() {
                    return Err(CoreError::Config(format!(
                        "storage tier {:?} uses the s3 backend but has no bucket",
                        self.name
                    )));
                }
                if let Some(endpoint) = self.endpoint.as_deref() {
                    let scheme_ok =
                        endpoint.starts_with("http://") || endpoint.starts_with("https://");
                    if !scheme_ok {
                        return Err(CoreError::Config(format!(
                            "storage tier {:?} endpoint must start with http:// or https://",
                            self.name
                        )));
                    }
                    let authority = endpoint
                        .split_once("://")
                        .map(|(_, rest)| rest.split('/').next().unwrap_or_default())
                        .unwrap_or_default();
                    if authority.contains('@') {
                        return Err(CoreError::Config(format!(
                            "storage tier {:?} endpoint must not embed credentials; \
                             use access_key/secret_key or environment variables",
                            self.name
                        )));
                    }
                }
            }
            other => {
                return Err(CoreError::Config(format!(
                    "storage tier {:?} has unknown backend {other:?}; expected local or s3",
                    self.name
                )));
            }
        }

        match (self.high_watermark_pct, self.low_watermark_pct) {
            (Some(high), Some(low)) => {
                if !(1..=100).contains(&high) {
                    return Err(CoreError::Config(format!(
                        "storage tier {:?} high_watermark_pct must be 1..=100",
                        self.name
                    )));
                }
                if low == 0 || low >= high {
                    return Err(CoreError::Config(format!(
                        "storage tier {:?} low_watermark_pct must be greater than zero and \
                         below high_watermark_pct ({}), got {}",
                        self.name, high, low
                    )));
                }
            }
            (None, None) => {}
            _ => {
                return Err(CoreError::Config(format!(
                    "storage tier {:?} must set both high_watermark_pct and low_watermark_pct, or neither",
                    self.name
                )));
            }
        }

        if self.max_bytes == Some(0) {
            return Err(CoreError::Config(format!(
                "storage tier {:?} max_bytes must be greater than zero",
                self.name
            )));
        }
        if self.request_timeout_secs == Some(0) {
            return Err(CoreError::Config(format!(
                "storage tier {:?} request_timeout_secs must be greater than zero",
                self.name
            )));
        }
        Ok(())
    }

    /// JSON persisted in `storage_tiers.config_json`. Credentials are omitted.
    pub fn public_config_json(&self) -> String {
        let value = serde_json::json!({
            "backend": self.backend,
            "role": self.role,
            "priority": self.priority,
            "root": self.root,
            "bucket": self.bucket,
            "endpoint": self.endpoint,
            "region": self.region,
            "path_style": self.path_style,
            "allow_http": self.allow_http,
            "has_credentials": self.access_key.as_ref().is_some_and(|s| !s.is_empty()),
        });
        value.to_string()
    }

    /// Human-readable, redacted description for `doctor`/`tier probe`.
    pub fn describe(&self) -> String {
        match self.backend.as_str() {
            "local" => format!(
                "local root={}",
                self.root
                    .as_ref()
                    .map(|p| p.display().to_string())
                    .unwrap_or_default()
            ),
            "s3" => format!(
                "s3 bucket={} endpoint={}",
                self.bucket.as_deref().unwrap_or_default(),
                self.endpoint.as_deref().unwrap_or("(aws default)")
            ),
            other => format!("backend={other}"),
        }
    }

    /// Backend request timeout.
    pub fn timeout(&self) -> Duration {
        Duration::from_secs(self.request_timeout_secs.unwrap_or(60))
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PlacementConfig {
    pub default: PlacementRule,
    #[serde(flatten)]
    pub rules: BTreeMap<String, PlacementRule>,
}

impl PlacementConfig {
    /// Resolve the rule for a placement key (e.g. `warc`, `large`), falling
    /// back to `default`.
    pub fn rule_for(&self, key: &str) -> &PlacementRule {
        self.rules.get(key).unwrap_or(&self.default)
    }

    fn validate(&self, tiers: &std::collections::BTreeSet<&str>) -> Result<()> {
        let validate_rule = |label: &str, rule: &PlacementRule| -> Result<()> {
            if rule.write.is_empty() {
                return Err(CoreError::Config(format!(
                    "storage.placement.{label}.write must list at least one tier"
                )));
            }
            for target in rule.write.iter().chain(rule.replicate.iter()) {
                if !tiers.contains(target.as_str()) {
                    return Err(CoreError::Config(format!(
                        "storage.placement.{label} references unknown tier {target:?}"
                    )));
                }
            }
            for pair in [&rule.write, &rule.replicate] {
                let unique: std::collections::BTreeSet<&String> = pair.iter().collect();
                if unique.len() != pair.len() {
                    return Err(CoreError::Config(format!(
                        "storage.placement.{label} lists the same tier more than once"
                    )));
                }
            }
            if let Some(quorum) = rule.quorum {
                let targets = rule.write.len() + rule.replicate.len();
                if quorum == 0 || quorum > targets {
                    return Err(CoreError::Config(format!(
                        "storage.placement.{label}.quorum must be 1..={targets}, got {quorum}"
                    )));
                }
            }
            Ok(())
        };

        validate_rule("default", &self.default)?;
        for (name, rule) in &self.rules {
            if name == "default" || name.is_empty() {
                return Err(CoreError::Config(
                    "storage.placement rule names must be non-empty and not 'default'".to_string(),
                ));
            }
            validate_rule(name, rule)?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PlacementRule {
    /// Tiers that must receive the write before the caller is told it worked.
    pub write: Vec<String>,
    /// Tiers replicated asynchronously after the write commits.
    #[serde(default)]
    pub replicate: Vec<String>,
    #[serde(default = "default_placement_mode")]
    pub mode: PlacementMode,
    /// Minimum blob size for this rule to apply. Rules are matched by name,
    /// so this threshold is informational for `direct_to_tier` planning.
    #[serde(default)]
    pub min_bytes: u64,
    /// Optional number of targets that must succeed in fanout mode.
    pub quorum: Option<usize>,
}

impl PlacementRule {
    /// All tiers this rule writes to synchronously.
    pub fn targets(&self) -> impl Iterator<Item = &String> {
        self.write.iter().chain(self.replicate.iter())
    }
}

fn default_placement_mode() -> PlacementMode {
    PlacementMode::HotThenReplicate
}

/// Authentication policy.
///
/// `enabled = false` keeps the single-operator mode: every request is
/// anonymous and the admin console is open. That mode is only safe on a
/// loopback bind, which [`Config::validate`] enforces.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct AuthConfig {
    pub enabled: bool,
    /// Idle session lifetime in hours, refreshed on each authenticated request.
    pub session_idle_hours: u64,
    /// Hard session lifetime in days, never extended.
    pub session_absolute_days: u64,
    /// Per-IP login attempts allowed in a rolling minute.
    pub login_attempts_per_minute: u32,
}

impl Default for AuthConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            session_idle_hours: 72,
            session_absolute_days: 30,
            login_attempts_per_minute: 10,
        }
    }
}

impl AuthConfig {
    fn validate(&self) -> Result<()> {
        if self.session_idle_hours == 0 {
            return Err(CoreError::Config(
                "auth.session_idle_hours must be greater than zero".to_string(),
            ));
        }
        if self.session_absolute_days == 0 {
            return Err(CoreError::Config(
                "auth.session_absolute_days must be greater than zero".to_string(),
            ));
        }
        if self.session_idle_hours > self.session_absolute_days.saturating_mul(24) {
            return Err(CoreError::Config(
                "auth.session_idle_hours must not exceed auth.session_absolute_days".to_string(),
            ));
        }
        if !(1..=1000).contains(&self.login_attempts_per_minute) {
            return Err(CoreError::Config(
                "auth.login_attempts_per_minute must be between 1 and 1000".to_string(),
            ));
        }
        Ok(())
    }
}

/// Derivative preview engine settings.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct PreviewSettings {
    pub enabled: bool,
    /// Cache root; relative paths are resolved under `storage.data_dir`.
    /// `None` means `<data_dir>/derived`.
    pub derived_dir: Option<PathBuf>,
    pub cache_bytes: u64,
    pub max_input_bytes: u64,
    pub max_image_pixels: u64,
    pub concurrency: usize,
    pub text_limit_bytes: usize,
    pub tools: PreviewTools,
    pub timeouts: PreviewTimeouts,
}

impl Default for PreviewSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            derived_dir: None,
            cache_bytes: 2 * 1024 * 1024 * 1024,
            max_input_bytes: 2 * 1024 * 1024 * 1024,
            max_image_pixels: 64_000_000,
            concurrency: 2,
            text_limit_bytes: 1024 * 1024,
            tools: PreviewTools::default(),
            timeouts: PreviewTimeouts::default(),
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct PreviewTools {
    pub ffmpeg: Option<PathBuf>,
    pub pdftoppm: Option<PathBuf>,
    pub pdftotext: Option<PathBuf>,
    pub tesseract: Option<PathBuf>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct PreviewTimeouts {
    pub render_secs: u64,
    pub video_poster_secs: u64,
    pub pdf_secs: u64,
    pub queue_secs: u64,
    pub kill_grace_secs: u64,
}

impl Default for PreviewTimeouts {
    fn default() -> Self {
        Self {
            render_secs: 10,
            video_poster_secs: 120,
            pdf_secs: 30,
            queue_secs: 60,
            kill_grace_secs: 2,
        }
    }
}

impl PreviewSettings {
    fn validate(&self) -> Result<()> {
        if self.cache_bytes == 0 {
            return Err(CoreError::Config(
                "preview.cache_bytes must be greater than zero".to_string(),
            ));
        }
        if self.max_input_bytes == 0 {
            return Err(CoreError::Config(
                "preview.max_input_bytes must be greater than zero".to_string(),
            ));
        }
        if self.max_image_pixels == 0 {
            return Err(CoreError::Config(
                "preview.max_image_pixels must be greater than zero".to_string(),
            ));
        }
        if !(1..=64).contains(&self.concurrency) {
            return Err(CoreError::Config(
                "preview.concurrency must be 1..=64".to_string(),
            ));
        }
        if self.text_limit_bytes == 0 {
            return Err(CoreError::Config(
                "preview.text_limit_bytes must be greater than zero".to_string(),
            ));
        }
        if self.timeouts.render_secs == 0
            || self.timeouts.video_poster_secs == 0
            || self.timeouts.pdf_secs == 0
            || self.timeouts.queue_secs == 0
            || self.timeouts.kill_grace_secs == 0
        {
            return Err(CoreError::Config(
                "preview.timeouts values must be greater than zero".to_string(),
            ));
        }
        for (name, path) in [
            ("ffmpeg", &self.tools.ffmpeg),
            ("pdftoppm", &self.tools.pdftoppm),
            ("pdftotext", &self.tools.pdftotext),
            ("tesseract", &self.tools.tesseract),
        ] {
            if let Some(path) = path
                && !path.is_absolute()
            {
                return Err(CoreError::Config(format!(
                    "preview.tools.{name} must be an absolute path: {path:?}"
                )));
            }
        }
        Ok(())
    }
}

/// Admin console policy.
///
/// Enabled by default for local, single-operator deployments. With
/// `auth.enabled = false` every admin request acts as `admin`; the server logs
/// a warning at startup so the exposure is never silent.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct AdminConfig {
    pub enabled: bool,
}

impl Default for AdminConfig {
    fn default() -> Self {
        Self { enabled: true }
    }
}

/// Git mirroring and issue/PR archival.
///
/// `binary` is invoked with argv arrays only. An absolute path is recommended
/// so a service started with a minimal `PATH` still finds the right git.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct GitConfig {
    pub binary: PathBuf,
    /// GitHub-compatible REST root (GitHub.com or a GHES installation).
    pub github_api_base: String,
    /// Attachments larger than this are recorded and skipped, not downloaded.
    pub max_attachment_bytes: u64,
    /// Transports `git` may use to reach an upstream: any of `https`, `http`,
    /// `ssh`, `git`. Passed to git as `GIT_ALLOW_PROTOCOL` and checked before
    /// a repository is registered or synced.
    pub allowed_protocols: Vec<String>,
    /// Allow local filesystem paths and `file://` upstreams. Off by default:
    /// a path can expose any repository readable by the service account.
    pub allow_local: bool,
}

impl Default for GitConfig {
    fn default() -> Self {
        Self {
            binary: PathBuf::from("git"),
            github_api_base: "https://api.github.com".to_string(),
            max_attachment_bytes: 20 * 1024 * 1024,
            allowed_protocols: ["https", "http", "ssh", "git"]
                .iter()
                .map(|protocol| (*protocol).to_string())
                .collect(),
            allow_local: false,
        }
    }
}

/// Torrent metadata archival and DHT crawler settings.
///
/// `enabled` and `dht_enabled` are *intent*, not permission. The effective
/// switch is computed from these flags plus `schema_meta` acknowledgements so
/// that copying a config file cannot silently turn swarm indexing on.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct TorrentsConfig {
    pub enabled: bool,
    pub dht_enabled: bool,
    pub bootstrap: Vec<String>,
    /// UDP listen port; 0 picks an ephemeral port.
    pub listen_port: u16,
    pub max_infohashes_per_hour: u64,
    pub max_outstanding_queries: usize,
    pub query_timeout_ms: u64,
    /// TCP peers tried for one discovery's BEP 9 fetch.
    pub metadata_peer_attempts: usize,
    /// Whole fetch attempts before a discovery becomes `failed`.
    pub metadata_attempts: i64,
    pub min_size_bytes: u64,
    pub max_size_bytes: u64,
    pub max_files: u64,
    pub observation_retention_days: u64,
    pub extension_allow: Vec<String>,
    pub extension_deny: Vec<String>,
    pub name_include: Vec<String>,
    pub name_exclude: Vec<String>,
    pub crawl_batch_size: usize,
    pub crawl_interval_secs: u64,
    pub node_refresh_secs: u64,
    pub node_bucket_size: usize,
}

impl Default for TorrentsConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            dht_enabled: false,
            bootstrap: vec![
                "router.bittorrent.com:6881".to_string(),
                "dht.transmissionbt.com:6881".to_string(),
            ],
            listen_port: 6881,
            max_infohashes_per_hour: 20_000,
            max_outstanding_queries: 256,
            query_timeout_ms: 2_000,
            metadata_peer_attempts: 8,
            metadata_attempts: 5,
            min_size_bytes: 1_048_576,
            max_size_bytes: 1_099_511_627_776,
            max_files: 100_000,
            observation_retention_days: 30,
            extension_allow: Vec::new(),
            extension_deny: Vec::new(),
            name_include: Vec::new(),
            name_exclude: Vec::new(),
            crawl_batch_size: 32,
            crawl_interval_secs: 30,
            node_refresh_secs: 900,
            node_bucket_size: 8,
        }
    }
}

impl GitConfig {
    fn validate(&self) -> Result<()> {
        if self.binary.as_os_str().is_empty() {
            return Err(CoreError::Config(
                "git.binary must name the git executable".to_string(),
            ));
        }
        if self.github_api_base.trim().is_empty() {
            return Err(CoreError::Config(
                "git.github_api_base must not be empty".to_string(),
            ));
        }
        if self.max_attachment_bytes == 0 {
            return Err(CoreError::Config(
                "git.max_attachment_bytes must be greater than zero".to_string(),
            ));
        }
        for protocol in &self.allowed_protocols {
            if !matches!(
                protocol.trim().to_ascii_lowercase().as_str(),
                "https" | "http" | "ssh" | "git"
            ) {
                return Err(CoreError::Config(format!(
                    "git.allowed_protocols entry {protocol:?} must be one of https, http, ssh, git \
                     (local paths are governed by git.allow_local)"
                )));
            }
        }
        Ok(())
    }
}

impl TorrentsConfig {
    fn validate(&self) -> Result<()> {
        if self.bootstrap.is_empty() && self.dht_enabled {
            return Err(CoreError::Config(
                "torrents.bootstrap must list at least one host:port when DHT is enabled"
                    .to_string(),
            ));
        }
        for addr in &self.bootstrap {
            let Some((host, port)) = addr.rsplit_once(':') else {
                return Err(CoreError::Config(format!(
                    "torrents.bootstrap entry {addr:?} must be host:port"
                )));
            };
            if host.trim().is_empty() || port.parse::<u16>().ok().filter(|p| *p > 0).is_none() {
                return Err(CoreError::Config(format!(
                    "torrents.bootstrap entry {addr:?} must be host:port"
                )));
            }
        }
        // listen_port == 0 is allowed: the OS picks a free UDP port.
        if self.max_outstanding_queries == 0 || self.max_outstanding_queries > 4096 {
            return Err(CoreError::Config(
                "torrents.max_outstanding_queries must be 1..=4096".to_string(),
            ));
        }
        if self.query_timeout_ms < 100 || self.query_timeout_ms > 60_000 {
            return Err(CoreError::Config(
                "torrents.query_timeout_ms must be 100..=60000".to_string(),
            ));
        }
        if self.max_infohashes_per_hour == 0 {
            return Err(CoreError::Config(
                "torrents.max_infohashes_per_hour must be greater than zero".to_string(),
            ));
        }
        if self.min_size_bytes > self.max_size_bytes {
            return Err(CoreError::Config(
                "torrents.min_size_bytes must be <= torrents.max_size_bytes".to_string(),
            ));
        }
        if self.max_files == 0 || self.max_files > 100_000 {
            return Err(CoreError::Config(
                "torrents.max_files must be 1..=100000".to_string(),
            ));
        }
        if self.metadata_peer_attempts == 0 || self.metadata_peer_attempts > 128 {
            return Err(CoreError::Config(
                "torrents.metadata_peer_attempts must be 1..=128".to_string(),
            ));
        }
        if self.metadata_attempts < 1 || self.metadata_attempts > 100 {
            return Err(CoreError::Config(
                "torrents.metadata_attempts must be 1..=100".to_string(),
            ));
        }
        if self.observation_retention_days == 0 || self.observation_retention_days > 3650 {
            return Err(CoreError::Config(
                "torrents.observation_retention_days must be 1..=3650".to_string(),
            ));
        }
        if self.crawl_batch_size == 0 || self.crawl_batch_size > 4096 {
            return Err(CoreError::Config(
                "torrents.crawl_batch_size must be 1..=4096".to_string(),
            ));
        }
        if self.crawl_interval_secs == 0 {
            return Err(CoreError::Config(
                "torrents.crawl_interval_secs must be greater than zero".to_string(),
            ));
        }
        if self.node_bucket_size == 0 || self.node_bucket_size > 256 {
            return Err(CoreError::Config(
                "torrents.node_bucket_size must be 1..=256".to_string(),
            ));
        }
        Ok(())
    }
}

/// Missing-asset behaviour for replay.
///
/// The default never touches the network. `passthrough` and `fallback_ia` are
/// explicit operator opt-ins (see `PLAN.md` §8.3).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MissingAssetPolicy {
    /// Serve an honest "not archived" page and a 404.
    #[default]
    Offline,
    /// Proxy the live URL. This is the only mode that can leak live requests.
    Passthrough,
    /// Fetch the capture from the Internet Archive, store it, then serve it.
    FallbackIa,
}

/// Wayback replay settings.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct WaybackConfig {
    pub missing_asset: MissingAssetPolicy,
    /// HTML/CSS larger than this is streamed through the rewriter instead of
    /// being buffered for a `<base href>` scan.
    pub max_rewrite_bytes: u64,
    /// Hard cap on a single replay payload read into memory.
    pub max_payload_bytes: u64,
    /// Optional host allowlist for `missing_asset = "passthrough"`. Empty means
    /// any public host is allowed.
    pub passthrough_hosts: Vec<String>,
    /// Optional second listener for archived replay content. Empty keeps
    /// replay on the UI origin with scripts blocked.
    pub replay_bind: String,
    /// Public origin of the separate replay listener, e.g.
    /// `http://127.0.0.1:8421`. Must have a different host from
    /// `server.base_url` because cookies ignore ports.
    pub replay_base_url: String,
}

impl Default for WaybackConfig {
    fn default() -> Self {
        Self {
            missing_asset: MissingAssetPolicy::Offline,
            max_rewrite_bytes: 32 * 1024 * 1024,
            max_payload_bytes: 64 * 1024 * 1024,
            passthrough_hosts: Vec::new(),
            replay_bind: String::new(),
            replay_base_url: String::new(),
        }
    }
}

fn normalized_host(host: &str) -> String {
    host.trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.')
        .to_ascii_lowercase()
}

fn host_is_ip(host: &str) -> bool {
    let trimmed = host.trim_start_matches('[').trim_end_matches(']');
    trimmed.parse::<std::net::IpAddr>().is_ok()
}

fn host_is_localhost(host: &str) -> bool {
    let host = host.trim_end_matches('.');
    host.eq_ignore_ascii_case("localhost")
}

/// Browser cookies are scoped by host and parent/sibling subdomains can share
/// them (and "site" cookies), so the replay host must be a different site.
/// IP addresses and `localhost` are all distinct from each other.
fn replay_hosts_conflict(server_host: &str, replay_host: &str) -> bool {
    let server_host = normalized_host(server_host);
    let replay_host = normalized_host(replay_host);
    if server_host.is_empty() || replay_host.is_empty() || server_host == replay_host {
        return true;
    }
    if host_is_ip(&server_host)
        || host_is_ip(&replay_host)
        || host_is_localhost(&server_host)
        || host_is_localhost(&replay_host)
    {
        return false;
    }
    if server_host.ends_with(&format!(".{replay_host}"))
        || replay_host.ends_with(&format!(".{server_host}"))
    {
        return true;
    }
    let server_labels: Vec<&str> = server_host.split('.').filter(|l| !l.is_empty()).collect();
    let replay_labels: Vec<&str> = replay_host.split('.').filter(|l| !l.is_empty()).collect();
    // Conservative registrable-site approximation without a public suffix list:
    // reject non-IP, non-localhost hosts that share their last two labels.
    server_labels.len() >= 2
        && replay_labels.len() >= 2
        && server_labels[server_labels.len() - 2..] == replay_labels[replay_labels.len() - 2..]
}

impl WaybackConfig {
    fn validate(&self, server_base_url: &str) -> Result<()> {
        if self.max_rewrite_bytes == 0 {
            return Err(CoreError::Config(
                "wayback.max_rewrite_bytes must be greater than zero".to_string(),
            ));
        }
        if self.max_payload_bytes == 0 {
            return Err(CoreError::Config(
                "wayback.max_payload_bytes must be greater than zero".to_string(),
            ));
        }
        if self.max_rewrite_bytes > self.max_payload_bytes {
            return Err(CoreError::Config(
                "wayback.max_rewrite_bytes must not exceed wayback.max_payload_bytes".to_string(),
            ));
        }
        for host in &self.passthrough_hosts {
            if host.trim().is_empty() || host.contains('/') || host.contains('@') {
                return Err(CoreError::Config(format!(
                    "wayback.passthrough_hosts entry {host:?} must be a bare host name"
                )));
            }
        }
        if self.missing_asset == MissingAssetPolicy::Passthrough {
            tracing::warn!(
                "wayback.missing_asset = \"passthrough\": unarchived assets will be fetched \
                 live. This is an explicit opt-in and can leak requests to third parties."
            );
        }
        let replay_bind = self.replay_bind.trim();
        let replay_base = self.replay_base_url.trim();
        if replay_bind.is_empty() != replay_base.is_empty() {
            return Err(CoreError::Config(
                "wayback.replay_bind and wayback.replay_base_url must be set together".to_string(),
            ));
        }
        if !replay_bind.is_empty() {
            replay_bind.parse::<SocketAddr>().map_err(|_| {
                CoreError::Config(format!(
                    "wayback.replay_bind {replay_bind:?} is not a valid socket address \
                     (expected IP:PORT)"
                ))
            })?;
            let replay = url::Url::parse(replay_base).map_err(|_| {
                CoreError::Config(format!(
                    "wayback.replay_base_url {replay_base:?} is not a valid URL"
                ))
            })?;
            if !matches!(replay.scheme(), "http" | "https") {
                return Err(CoreError::Config(
                    "wayback.replay_base_url must start with http:// or https://".to_string(),
                ));
            }
            if !replay.username().is_empty() || replay.password().is_some() {
                return Err(CoreError::Config(
                    "wayback.replay_base_url must not embed credentials".to_string(),
                ));
            }
            if replay.host_str().is_none() {
                return Err(CoreError::Config(
                    "wayback.replay_base_url must name a host".to_string(),
                ));
            }
            if !(replay.path().is_empty() || replay.path() == "/") {
                return Err(CoreError::Config(
                    "wayback.replay_base_url must be an origin without a path".to_string(),
                ));
            }
            if replay.query().is_some() || replay.fragment().is_some() {
                return Err(CoreError::Config(
                    "wayback.replay_base_url must not contain a query or fragment".to_string(),
                ));
            }
            let server = url::Url::parse(server_base_url).map_err(|_| {
                CoreError::Config(format!(
                    "server.base_url {server_base_url:?} could not be parsed for replay \
                     host comparison"
                ))
            })?;
            let server_host = server.host_str().ok_or_else(|| {
                CoreError::Config(
                    "server.base_url must name a host when replay is configured".to_string(),
                )
            })?;
            let replay_host = replay.host_str().unwrap_or_default();
            if replay_hosts_conflict(server_host, replay_host) {
                return Err(CoreError::Config(format!(
                    "wayback.replay_base_url host {replay_host:?} must not equal, be a \
                     parent/sibling of, or share a registrable site with server.base_url \
                     host {server_host:?}; cookies ignore ports and share domains"
                )));
            }
        }
        Ok(())
    }

    /// True when a separate replay listener/origin is configured.
    pub fn replay_enabled(&self) -> bool {
        !self.replay_bind.trim().is_empty() && self.replay_base_url_trimmed().is_some()
    }

    /// Trimmed replay origin without a trailing slash.
    pub fn replay_base_url_trimmed(&self) -> Option<&str> {
        let trimmed = self.replay_base_url.trim().trim_end_matches('/');
        (!trimmed.is_empty()).then_some(trimmed)
    }

    /// Bound socket address for the replay listener, when configured.
    pub fn replay_bind_addr(&self) -> Option<SocketAddr> {
        self.replay_bind.trim().parse().ok()
    }
}

/// Politeness, scope and storage limits for the live crawler (§8.5).
///
/// The crawler is **off by default**. With `enabled = false` the job handlers
/// refuse to run and the admin page says so; nothing else in the system depends
/// on it, so a default install never makes an outbound crawl request.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct CrawlConfig {
    pub enabled: bool,
    /// `None` builds `LocalWayback/<version> (+<operator_contact>)`.
    pub user_agent: Option<String>,
    /// Contact address placed in the User-Agent and the optional `From:` header.
    pub operator_contact: String,
    /// Send an RFC 7231 `From:` header as well as the User-Agent.
    pub from_header: Option<String>,
    /// Maximum in-flight fetches across all hosts.
    pub global_concurrency: usize,
    /// Fetches a single `crawl_run` batch may run at once.
    pub fetch_concurrency: usize,
    /// Concurrent fetches per host (PLAN §8.5.3 caps this at 2).
    pub per_host_concurrency: usize,
    /// Minimum gap between requests to one host, before `Crawl-delay`.
    pub default_delay_ms: u64,
    /// URLs claimed per `crawl_run` job batch.
    pub batch_urls: usize,
    /// Wall-clock ceiling for one batch before it requeues itself.
    pub batch_seconds: u64,
    pub connect_timeout_secs: u64,
    pub request_timeout_secs: u64,
    pub body_idle_timeout_secs: u64,
    pub max_redirects: usize,
    /// Largest individual response body kept.
    pub max_object_bytes: u64,
    /// Rotate a WARC segment once it would exceed this size.
    pub warc_max_bytes: u64,
    pub robots_ttl_hours: u64,
    /// How long a host is deferred after a robots.txt 5xx or timeout.
    pub robots_defer_minutes: u64,
    pub circuit_failures: u32,
    pub circuit_429s: u32,
    pub circuit_cooldown_minutes: u64,
    /// Per-host byte budget for one UTC day.
    pub max_host_bytes_per_day: u64,
    /// Pages fetched from one host in a single run before it is deferred.
    pub max_pages_per_host: u64,
    /// Optional local-time window, e.g. `"02:00-06:00"`.
    pub crawl_window: Option<String>,
    /// Private/loopback targets are only reachable when this is true **and**
    /// the host appears in `private_allowlist`.
    pub allow_private_targets: bool,
    pub private_allowlist: Vec<String>,
    /// Extra query parameters stripped at canonicalisation time.
    pub tracking_params: Vec<String>,
    /// Store each response payload as its own blob (opt-in, PLAN §8.5.5).
    pub store_payload_blobs: bool,
}

impl Default for CrawlConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            user_agent: None,
            operator_contact: String::new(),
            from_header: None,
            global_concurrency: 8,
            fetch_concurrency: 8,
            per_host_concurrency: 2,
            default_delay_ms: 1_000,
            batch_urls: 50,
            batch_seconds: 60,
            connect_timeout_secs: 10,
            request_timeout_secs: 60,
            body_idle_timeout_secs: 30,
            max_redirects: 5,
            max_object_bytes: 256 * 1024 * 1024,
            warc_max_bytes: 1024 * 1024 * 1024,
            robots_ttl_hours: 24,
            robots_defer_minutes: 30,
            circuit_failures: 5,
            circuit_429s: 3,
            circuit_cooldown_minutes: 30,
            max_host_bytes_per_day: 1024 * 1024 * 1024,
            max_pages_per_host: 500,
            crawl_window: None,
            allow_private_targets: false,
            private_allowlist: Vec::new(),
            tracking_params: Vec::new(),
            store_payload_blobs: false,
        }
    }
}

impl CrawlConfig {
    fn validate(&self) -> Result<()> {
        if self.global_concurrency == 0 || self.global_concurrency > 64 {
            return Err(CoreError::Config(
                "crawl.global_concurrency must be between 1 and 64".to_string(),
            ));
        }
        if self.fetch_concurrency == 0 || self.fetch_concurrency > self.global_concurrency {
            return Err(CoreError::Config(
                "crawl.fetch_concurrency must be 1..=crawl.global_concurrency".to_string(),
            ));
        }
        if !(1..=4).contains(&self.per_host_concurrency) {
            return Err(CoreError::Config(
                "crawl.per_host_concurrency must be between 1 and 4".to_string(),
            ));
        }
        if self.default_delay_ms < 250 {
            return Err(CoreError::Config(
                "crawl.default_delay_ms must be at least 250".to_string(),
            ));
        }
        if self.batch_urls == 0 || self.batch_urls > 1_000 {
            return Err(CoreError::Config(
                "crawl.batch_urls must be between 1 and 1000".to_string(),
            ));
        }
        if self.batch_seconds == 0 || self.batch_seconds > 3_600 {
            return Err(CoreError::Config(
                "crawl.batch_seconds must be between 1 and 3600".to_string(),
            ));
        }
        if self.request_timeout_secs == 0 || self.connect_timeout_secs == 0 {
            return Err(CoreError::Config(
                "crawl timeouts must be greater than zero".to_string(),
            ));
        }
        if self.max_object_bytes == 0 {
            return Err(CoreError::Config(
                "crawl.max_object_bytes must be greater than zero".to_string(),
            ));
        }
        if self.max_pages_per_host == 0 {
            return Err(CoreError::Config(
                "crawl.max_pages_per_host must be greater than zero".to_string(),
            ));
        }
        if self.warc_max_bytes < 1024 * 1024 {
            return Err(CoreError::Config(
                "crawl.warc_max_bytes must be at least 1 MiB".to_string(),
            ));
        }
        if !(1..=168).contains(&self.robots_ttl_hours) {
            return Err(CoreError::Config(
                "crawl.robots_ttl_hours must be between 1 and 168".to_string(),
            ));
        }
        if let Some(window) = &self.crawl_window {
            parse_crawl_window(window).ok_or_else(|| {
                CoreError::Config(format!("crawl.crawl_window {window:?} must be HH:MM-HH:MM"))
            })?;
        }
        if self.allow_private_targets && self.private_allowlist.is_empty() {
            return Err(CoreError::Config(
                "crawl.allow_private_targets requires an explicit crawl.private_allowlist"
                    .to_string(),
            ));
        }
        if let Some(from) = &self.from_header
            && (from.contains('\r') || from.contains('\n'))
        {
            return Err(CoreError::Config(
                "crawl.from_header must not contain newlines".to_string(),
            ));
        }
        Ok(())
    }

    /// The User-Agent sent to every host. Never a spoofed browser UA.
    pub fn user_agent(&self) -> String {
        if let Some(ua) = &self.user_agent
            && !ua.trim().is_empty()
        {
            return ua.clone();
        }
        let contact = self.operator_contact.trim();
        if contact.is_empty() {
            concat!(
                "LocalWayback/",
                env!("CARGO_PKG_VERSION"),
                " (+contact not configured)"
            )
            .to_string()
        } else {
            format!("LocalWayback/{} (+{contact})", env!("CARGO_PKG_VERSION"))
        }
    }

    /// Parsed local-time crawl window as `(start_minutes, end_minutes)`.
    pub fn window_minutes(&self) -> Option<(u16, u16)> {
        self.crawl_window.as_deref().and_then(parse_crawl_window)
    }
}

/// Parse `"HH:MM-HH:MM"` into minutes after midnight. A window that crosses
/// midnight (e.g. `23:00-03:00`) is represented with `end < start`.
pub fn parse_crawl_window(value: &str) -> Option<(u16, u16)> {
    let (start, end) = value.trim().split_once('-')?;
    let parse = |part: &str| -> Option<u16> {
        let (hour, minute) = part.trim().split_once(':')?;
        let hour: u16 = hour.parse().ok()?;
        let minute: u16 = minute.parse().ok()?;
        (hour < 24 && minute < 60).then_some(hour * 60 + minute)
    };
    Some((parse(start)?, parse(end)?))
}

/// Optional PAR2-style parity for critical blobs (§6.5).
///
/// Disabled by default: Reed–Solomon encoding and repair cost CPU, so parity is
/// only ever written when an operator asks for it (or names a collection in
/// `auto_for_collections`). Enabling the section is not consent to encode
/// anything by itself; every create is explicit.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct ParityConfig {
    /// Master switch. When false, create/verify/repair all refuse to run.
    pub enabled: bool,
    /// Number of equal data chunks a blob is split into.
    pub data_shards: usize,
    /// Number of Reed–Solomon parity chunks written beside the data chunks.
    pub parity_shards: usize,
    /// Largest blob eligible for parity, before sharding.
    pub max_blob_bytes: u64,
    /// Largest allowed chunk. A blob whose chunk would exceed this is refused.
    pub shard_max_bytes: u64,
    /// Collection slugs that opt in automatically. Empty by default.
    ///
    /// Declarative only: nothing scans collections or creates a set from this
    /// list. It records which collections are considered parity-worthy so an
    /// operator (or a future ingest hook) can act on it explicitly.
    pub auto_for_collections: Vec<String>,
}

impl Default for ParityConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            data_shards: 8,
            parity_shards: 2,
            max_blob_bytes: 256 * 1024 * 1024,
            shard_max_bytes: 64 * 1024 * 1024,
            auto_for_collections: Vec::new(),
        }
    }
}

impl ParityConfig {
    fn validate(&self) -> Result<()> {
        if self.data_shards == 0 || self.data_shards > 128 {
            return Err(CoreError::Config(
                "parity.data_shards must be between 1 and 128".to_string(),
            ));
        }
        if self.parity_shards == 0 || self.parity_shards > 64 {
            return Err(CoreError::Config(
                "parity.parity_shards must be between 1 and 64".to_string(),
            ));
        }
        // Reed–Solomon over GF(256) addresses at most 255 distinct shards.
        if self.data_shards.saturating_add(self.parity_shards) > 255 {
            return Err(CoreError::Config(format!(
                "parity.data_shards + parity.parity_shards must not exceed 255 \
                 (got {} + {})",
                self.data_shards, self.parity_shards
            )));
        }
        if self.max_blob_bytes == 0 {
            return Err(CoreError::Config(
                "parity.max_blob_bytes must be greater than zero".to_string(),
            ));
        }
        if self.shard_max_bytes == 0 {
            return Err(CoreError::Config(
                "parity.shard_max_bytes must be greater than zero".to_string(),
            ));
        }
        if self.enabled && !self.auto_for_collections.is_empty() {
            for slug in &self.auto_for_collections {
                if slug.trim().is_empty() || slug.trim() != slug {
                    return Err(CoreError::Config(
                        "parity.auto_for_collections entries must be non-empty slugs".to_string(),
                    ));
                }
            }
        }
        Ok(())
    }
}

/// Resumable upload limits.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct UploadConfig {
    /// Chunk size suggested to clients.
    pub chunk_size_bytes: u64,
    /// Largest single PATCH body accepted.
    pub max_chunk_bytes: u64,
    /// Largest total upload size accepted.
    pub max_upload_bytes: u64,
    /// Small-file direct multipart limit (`POST /api/v1/items`).
    pub max_direct_bytes: u64,
    /// Lifetime of an unfinished upload.
    pub expires_hours: u64,
    /// Open (unfinished, unexpired) upload sessions one user may hold at once.
    /// Admins and the auth-disabled operator are exempt.
    pub max_open_per_user: u32,
    /// Bytes one user may upload in total: declared size of open sessions
    /// plus the size of completed ones. Admins are exempt.
    pub user_quota_bytes: u64,
}

impl Default for UploadConfig {
    fn default() -> Self {
        Self {
            chunk_size_bytes: 4 * 1024 * 1024,
            max_chunk_bytes: 8 * 1024 * 1024,
            max_upload_bytes: 10 * 1024 * 1024 * 1024,
            max_direct_bytes: 8 * 1024 * 1024,
            expires_hours: 24,
            max_open_per_user: 32,
            user_quota_bytes: 1024 * 1024 * 1024 * 1024,
        }
    }
}

impl UploadConfig {
    fn validate(&self) -> Result<()> {
        if self.chunk_size_bytes < 64 * 1024 {
            return Err(CoreError::Config(
                "uploads.chunk_size_bytes must be at least 65536".to_string(),
            ));
        }
        if self.max_chunk_bytes < self.chunk_size_bytes {
            return Err(CoreError::Config(
                "uploads.max_chunk_bytes must be >= uploads.chunk_size_bytes".to_string(),
            ));
        }
        if self.max_upload_bytes < self.max_chunk_bytes {
            return Err(CoreError::Config(
                "uploads.max_upload_bytes must be >= uploads.max_chunk_bytes".to_string(),
            ));
        }
        if self.max_direct_bytes == 0 || self.max_direct_bytes > self.max_upload_bytes {
            return Err(CoreError::Config(
                "uploads.max_direct_bytes must be 1..=uploads.max_upload_bytes".to_string(),
            ));
        }
        if !(1..=720).contains(&self.expires_hours) {
            return Err(CoreError::Config(
                "uploads.expires_hours must be 1..=720".to_string(),
            ));
        }
        if self.max_open_per_user == 0 {
            return Err(CoreError::Config(
                "uploads.max_open_per_user must be at least 1".to_string(),
            ));
        }
        if self.user_quota_bytes < self.max_upload_bytes {
            return Err(CoreError::Config(
                "uploads.user_quota_bytes must be >= uploads.max_upload_bytes".to_string(),
            ));
        }
        Ok(())
    }

    /// Upload temp directory below the data directory.
    pub fn temp_dir(&self, data_dir: &Path) -> PathBuf {
        data_dir.join("tmp").join("uploads")
    }
}

/// OAI-PMH `Identify` settings.
///
/// `admin_email` is whatever the operator configures; an empty value omits the
/// `adminEmail` element rather than inventing an address. `base_url` overrides
/// `server.base_url` for the advertised `baseURL` only (useful when the server
/// binds one address and is published at another).
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct OaiConfig {
    pub admin_email: String,
    pub base_url: String,
}

impl OaiConfig {
    pub fn validate(&self) -> Result<()> {
        let email = self.admin_email.trim();
        if !email.is_empty() {
            let valid = email.matches('@').count() == 1
                && !email.starts_with('@')
                && !email.ends_with('@')
                && !email.chars().any(|c| c.is_whitespace() || c.is_control());
            if !valid {
                return Err(CoreError::Config(
                    "oai.admin_email must be an address containing a single @, \
                     with no whitespace or control characters"
                        .to_string(),
                ));
            }
        }
        let base = self.base_url.trim();
        if !base.is_empty() {
            if !(base.starts_with("http://") || base.starts_with("https://")) {
                return Err(CoreError::Config(
                    "oai.base_url must start with http:// or https://".to_string(),
                ));
            }
            if base.chars().any(|c| c.is_whitespace() || c.is_control()) {
                return Err(CoreError::Config(
                    "oai.base_url must not contain whitespace or control characters".to_string(),
                ));
            }
            if base
                .split_once("://")
                .map(|(_, rest)| rest.split('/').next().unwrap_or_default())
                .unwrap_or_default()
                .contains('@')
            {
                return Err(CoreError::Config(
                    "oai.base_url must not embed credentials".to_string(),
                ));
            }
        }
        Ok(())
    }

    /// The configured admin address, or `None` when the operator left it empty.
    pub fn admin_email(&self) -> Option<&str> {
        let email = self.admin_email.trim();
        (!email.is_empty()).then_some(email)
    }

    /// The `baseURL` to advertise: `oai.base_url`, else `<server.base_url>/oai`.
    pub fn endpoint_url(&self, server_base_url: &str) -> String {
        let base = self.base_url.trim();
        let base = if base.is_empty() {
            server_base_url
        } else {
            base
        };
        format!("{}/oai", base.trim_end_matches('/'))
    }
}

/// Operator notification settings.
///
/// A notification row is always written; the webhook is an optional,
/// best-effort delivery channel. `enabled = true` without a URL is rejected so
/// an operator cannot believe alerts are leaving the box when they are not.
#[derive(Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct NotificationsConfig {
    pub enabled: bool,
    /// `http` or `https` only. Userinfo is allowed but always redacted from
    /// Debug output and the admin config view.
    pub webhook_url: String,
    /// `debug`, `info`, `warn` or `error`. Lower levels are not delivered.
    pub min_level: String,
    pub timeout_ms: u64,
    pub max_attempts: u32,
}

impl Default for NotificationsConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            webhook_url: String::new(),
            min_level: "warn".to_string(),
            timeout_ms: 5_000,
            max_attempts: 3,
        }
    }
}

impl NotificationsConfig {
    pub fn validate(&self) -> Result<()> {
        if level_rank(&self.min_level).is_none() {
            return Err(CoreError::Config(format!(
                "notifications.min_level must be debug, info, warn or error: {:?}",
                self.min_level
            )));
        }
        if self.timeout_ms == 0 || self.timeout_ms > 120_000 {
            return Err(CoreError::Config(
                "notifications.timeout_ms must be between 1 and 120000".to_string(),
            ));
        }
        if self.max_attempts == 0 || self.max_attempts > 10 {
            return Err(CoreError::Config(
                "notifications.max_attempts must be between 1 and 10".to_string(),
            ));
        }
        let url = self.webhook_url.trim();
        if url.is_empty() {
            if self.enabled {
                return Err(CoreError::Config(
                    "notifications.enabled requires notifications.webhook_url".to_string(),
                ));
            }
            return Ok(());
        }
        if !(url.starts_with("http://") || url.starts_with("https://")) {
            return Err(CoreError::Config(
                "notifications.webhook_url must be an http(s) URL".to_string(),
            ));
        }
        if url.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return Err(CoreError::Config(
                "notifications.webhook_url must not contain whitespace or control characters"
                    .to_string(),
            ));
        }
        Ok(())
    }

    pub fn redacted_url(&self) -> String {
        redact_url(self.webhook_url.trim())
    }
}

impl fmt::Debug for NotificationsConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NotificationsConfig")
            .field("enabled", &self.enabled)
            .field("webhook_url", &self.redacted_url())
            .field("min_level", &self.min_level)
            .field("timeout_ms", &self.timeout_ms)
            .field("max_attempts", &self.max_attempts)
            .finish()
    }
}

/// Severity ordering used by the webhook filter.
pub fn level_rank(level: &str) -> Option<u8> {
    match level.trim().to_ascii_lowercase().as_str() {
        "debug" => Some(0),
        "info" => Some(1),
        "warn" | "warning" => Some(2),
        "error" | "critical" | "fatal" => Some(3),
        _ => None,
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct RetentionConfig {
    /// Delete terminal jobs and old audit rows in the background.
    pub enabled: bool,
    /// Keep completed jobs (succeeded, cancelled) this long.
    pub job_days: u64,
    /// Keep failed and dead-lettered jobs this long so operators can inspect
    /// and retry them before the sweep removes them.
    pub failed_job_days: u64,
    /// Keep audit-log rows this long.
    pub audit_days: u64,
    /// Rows removed per statement, to keep write locks short.
    pub batch_size: u32,
    /// How often the worker role sweeps.
    pub sweep_interval_hours: u64,
}

impl Default for RetentionConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            job_days: 30,
            failed_job_days: 90,
            audit_days: 180,
            batch_size: 5_000,
            sweep_interval_hours: 6,
        }
    }
}

impl RetentionConfig {
    fn validate(&self) -> Result<()> {
        if !(1..=3650).contains(&self.job_days) {
            return Err(CoreError::Config(
                "retention.job_days must be between 1 and 3650".to_string(),
            ));
        }
        if !(1..=3650).contains(&self.failed_job_days) {
            return Err(CoreError::Config(
                "retention.failed_job_days must be between 1 and 3650".to_string(),
            ));
        }
        if !(1..=3650).contains(&self.audit_days) {
            return Err(CoreError::Config(
                "retention.audit_days must be between 1 and 3650".to_string(),
            ));
        }
        if !(100..=100_000).contains(&self.batch_size) {
            return Err(CoreError::Config(
                "retention.batch_size must be between 100 and 100000".to_string(),
            ));
        }
        if !(1..=168).contains(&self.sweep_interval_hours) {
            return Err(CoreError::Config(
                "retention.sweep_interval_hours must be between 1 and 168".to_string(),
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct LoggingConfig {
    pub level: String,
    pub format: LogFormat,
}

impl Default for LoggingConfig {
    fn default() -> Self {
        Self {
            level: "info".to_string(),
            format: LogFormat::Pretty,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LogFormat {
    Pretty,
    Json,
}

fn default_true() -> bool {
    true
}

/// Remove embedded userinfo from a URL before it appears in an error message.
pub fn redact_url(url: &str) -> String {
    match url.split_once("://") {
        Some((scheme, rest)) => {
            let (authority, tail) = match rest.find('/') {
                Some(idx) => (&rest[..idx], &rest[idx..]),
                None => (rest, ""),
            };
            let authority = match authority.split_once('@') {
                Some((_, host)) => format!("<redacted>@{host}"),
                None => authority.to_string(),
            };
            format!("{scheme}://{authority}{tail}")
        }
        None => url.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MINIMAL: &str = r#"
[storage]
data_dir = "/tmp/lw"

[[storage.tiers]]
name = "hot"
backend = "local"
role = "hot"
priority = 10
root = "/tmp/lw/hot"

[storage.placement]
default = { write = ["hot"], replicate = [], mode = "hot_then_replicate" }
"#;

    #[test]
    fn minimal_config_parses() {
        let config = Config::from_toml_str(MINIMAL).expect("valid config");
        assert_eq!(config.storage.tiers.len(), 1);
        assert_eq!(
            config.bind_addr().ok(),
            Some("127.0.0.1:8420".parse().unwrap())
        );
    }

    #[test]
    fn unknown_fields_are_rejected() {
        let err = Config::from_toml_str("[server]\nbanana = 1\n").err();
        assert!(err.is_some());
    }

    #[test]
    fn bad_bind_is_rejected_with_clear_message() {
        let text = MINIMAL.replace("127.0.0.1", "");
        let mut config = Config::from_toml_str(&text).expect("valid");
        config.server.bind = "localhost".to_string();
        let message = config
            .validate()
            .err()
            .map(|e| e.to_string())
            .unwrap_or_default();
        assert!(message.contains("server.bind"));
    }

    #[test]
    fn unknown_placement_tier_is_rejected() {
        let text = MINIMAL.replace(
            "default = { write = [\"hot\"], replicate = [], mode = \"hot_then_replicate\" }",
            "default = { write = [\"hot\"], replicate = [\"nope\"], mode = \"hot_then_replicate\" }",
        );
        let message = Config::from_toml_str(&text)
            .err()
            .map(|e| e.to_string())
            .unwrap_or_default();
        assert!(message.contains("unknown tier \"nope\""), "{message}");
    }

    #[test]
    fn watermarks_must_be_ordered() {
        let mut config = Config::from_toml_str(MINIMAL).expect("valid");
        config.storage.tiers[0].high_watermark_pct = Some(50);
        config.storage.tiers[0].low_watermark_pct = Some(60);
        let message = config
            .validate()
            .err()
            .map(|e| e.to_string())
            .unwrap_or_default();
        assert!(message.contains("low_watermark_pct"), "{message}");
    }

    #[test]
    fn secret_strings_are_redacted() {
        let secret = SecretString::new("hunter2");
        assert_eq!(format!("{secret:?}"), "<redacted>");
        assert_eq!(format!("{secret}"), "<redacted>");
        assert!(!format!("{secret:?}").contains("hunter2"));
        assert_eq!(
            serde_json::to_string(&secret).unwrap_or_default(),
            "\"<redacted>\""
        );
    }

    #[test]
    fn endpoint_credentials_are_rejected() {
        let mut config = Config::from_toml_str(MINIMAL).expect("valid");
        config.storage.tiers[0].backend = "s3".to_string();
        config.storage.tiers[0].bucket = Some("bucket".to_string());
        config.storage.tiers[0].endpoint = Some("https://user:pass@example.com".to_string());
        let message = config
            .validate()
            .err()
            .map(|e| e.to_string())
            .unwrap_or_default();
        assert!(message.contains("must not embed credentials"), "{message}");
        assert!(!message.contains("pass"));
    }

    #[test]
    fn url_redaction_removes_userinfo() {
        assert_eq!(
            redact_url("postgres://user:pass@db:5432/x"),
            "postgres://<redacted>@db:5432/x"
        );
    }

    #[test]
    fn auth_enabled_is_accepted() {
        let mut config = Config::from_toml_str(MINIMAL).expect("valid");
        config.auth.enabled = true;
        assert!(config.validate().is_ok());
    }

    #[test]
    fn auth_disabled_requires_a_loopback_bind() {
        let mut config = Config::from_toml_str(MINIMAL).expect("valid");
        config.auth.enabled = false;
        config.server.bind = "0.0.0.0:8420".to_string();
        let message = config
            .validate()
            .err()
            .map(|err| err.to_string())
            .unwrap_or_default();
        assert!(message.contains("loopback bind"), "{message}");

        // With auth enabled, a public bind is fine.
        config.auth.enabled = true;
        assert!(config.validate().is_ok());
    }

    #[test]
    fn base_url_must_be_http() {
        let mut config = Config::from_toml_str(MINIMAL).expect("valid");
        config.server.base_url = "ftp://example.com".to_string();
        let message = config
            .validate()
            .err()
            .map(|err| err.to_string())
            .unwrap_or_default();
        assert!(message.contains("server.base_url"), "{message}");
    }

    #[test]
    fn public_tier_json_omits_credentials() {
        let tier = TierConfig {
            name: "s3".to_string(),
            backend: "s3".to_string(),
            bucket: Some("b".to_string()),
            access_key: Some(SecretString::new("AKIA")),
            secret_key: Some(SecretString::new("SECRET")),
            ..TierConfig::default()
        };
        let json = tier.public_config_json();
        assert!(!json.contains("AKIA"));
        assert!(!json.contains("SECRET"));
        assert!(json.contains("\"has_credentials\":true"));
    }

    #[test]
    fn oai_config_defaults_omit_admin_email_and_validate_input() {
        let defaults = OaiConfig::default();
        assert!(defaults.admin_email().is_none());
        assert!(defaults.validate().is_ok());
        assert_eq!(
            defaults.endpoint_url("http://archive.test/"),
            "http://archive.test/oai"
        );

        let good = OaiConfig {
            admin_email: "ops@example.org".to_string(),
            base_url: "https://wayback.example.org/".to_string(),
        };
        assert!(good.validate().is_ok());
        assert_eq!(good.admin_email(), Some("ops@example.org"));
        assert_eq!(
            good.endpoint_url("http://127.0.0.1:8420"),
            "https://wayback.example.org/oai"
        );

        for bad in [
            "no-at-sign",
            "a b@example.org",
            "a@b@c",
            "@example.org",
            "ops@",
            "a@b\n.org",
        ] {
            let config = OaiConfig {
                admin_email: bad.to_string(),
                base_url: String::new(),
            };
            assert!(config.validate().is_err(), "{bad:?} must be rejected");
        }
        for bad in ["ftp://x", "http://u:p@host/", "https://a b/"] {
            let config = OaiConfig {
                admin_email: String::new(),
                base_url: bad.to_string(),
            };
            assert!(config.validate().is_err(), "{bad:?} must be rejected");
        }
        let bad = format!("{MINIMAL}\n[oai]\nadmin_email = \"bad\"\n");
        assert!(Config::from_toml_str(&bad).is_err());
        let ok = format!("{MINIMAL}\n[oai]\nadmin_email = \"ops@example.org\"\n");
        assert!(Config::from_toml_str(&ok).is_ok());
    }

    #[test]
    fn notification_config_defaults_and_validation() {
        let defaults = NotificationsConfig::default();
        assert!(!defaults.enabled);
        assert!(defaults.webhook_url.is_empty());
        assert_eq!(defaults.min_level, "warn");
        assert_eq!(defaults.timeout_ms, 5_000);
        assert_eq!(defaults.max_attempts, 3);
        assert!(defaults.validate().is_ok());

        let mut enabled_without_url = defaults.clone();
        enabled_without_url.enabled = true;
        assert!(enabled_without_url.validate().is_err());

        let mut bad_scheme = defaults.clone();
        bad_scheme.enabled = true;
        bad_scheme.webhook_url = "file:///etc/passwd".to_string();
        assert!(bad_scheme.validate().is_err());

        let mut valid = defaults;
        valid.enabled = true;
        valid.webhook_url = "https://hooks.example.test/notify".to_string();
        assert!(valid.validate().is_ok());
    }

    #[test]
    fn notification_debug_redacts_url_userinfo() {
        let config = NotificationsConfig {
            enabled: true,
            webhook_url: "https://alice:hunter2@hooks.example.test/x".to_string(),
            ..NotificationsConfig::default()
        };
        let debug = format!("{config:?}");
        assert!(!debug.contains("alice"), "{debug}");
        assert!(!debug.contains("hunter2"), "{debug}");
        assert!(debug.contains("<redacted>@hooks.example.test"));
    }
    #[test]
    fn replay_origin_must_be_configured_together_and_on_another_host() {
        let mut config = Config::from_toml_str(MINIMAL).expect("valid");
        config.wayback.replay_bind = "127.0.0.1:8421".to_string();
        let message = config
            .validate()
            .err()
            .map(|e| e.to_string())
            .unwrap_or_default();
        assert!(message.contains("set together"), "{message}");
        config.wayback.replay_base_url = "http://127.0.0.1:8421".to_string();
        // server.base_url is http://127.0.0.1:8420 by default: same host, different port.
        let message = config
            .validate()
            .err()
            .map(|e| e.to_string())
            .unwrap_or_default();
        assert!(message.contains("cookies ignore ports"), "{message}");
        config.wayback.replay_base_url = "http://localhost:8421".to_string();
        assert!(config.validate().is_ok());
        config.wayback.replay_base_url = "http://localhost:8421/path".to_string();
        assert!(config.validate().is_err());

        // Same site/parent/sibling domains are rejected; distinct sites and IPs pass.
        let mut site = Config::from_toml_str(MINIMAL).expect("valid");
        site.server.base_url = "https://example.com".to_string();
        site.wayback.replay_bind = "127.0.0.1:8421".to_string();
        site.wayback.replay_base_url = "https://a.example.com".to_string();
        assert!(site.validate().is_err());
        site.wayback.replay_base_url = "https://b.example.com".to_string();
        assert!(site.validate().is_err());
        site.wayback.replay_base_url = "https://example.org".to_string();
        assert!(site.validate().is_ok());
        site.server.base_url = "not a url".to_string();
        site.wayback.replay_base_url = "http://localhost:8421".to_string();
        assert!(site.validate().is_err());
        let mut ips = Config::from_toml_str(MINIMAL).expect("valid");
        ips.server.base_url = "http://127.0.0.1:8420".to_string();
        ips.wayback.replay_bind = "127.0.0.1:8421".to_string();
        ips.wayback.replay_base_url = "http://127.0.0.2:8421".to_string();
        assert!(ips.validate().is_ok());
        ips.wayback.replay_base_url = "http://localhost:8421".to_string();
        assert!(ips.validate().is_ok());
        // Non-loopback replay listener with auth disabled is refused.
        let mut exposed = Config::from_toml_str(MINIMAL).expect("valid");
        exposed.wayback.replay_bind = "0.0.0.0:8421".to_string();
        exposed.wayback.replay_base_url = "http://localhost:8421".to_string();
        assert!(exposed.validate().is_err());
    }
}
