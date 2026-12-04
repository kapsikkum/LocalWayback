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
        self.wayback.validate()?;
        if !self.auth.enabled && !self.bind_addr()?.ip().is_loopback() {
            return Err(CoreError::Config(format!(
                "auth.enabled = false is only allowed on a loopback bind; \
                 server.bind {:?} is reachable from the network. Enable auth or \
                 bind to 127.0.0.1 / ::1",
                self.server.bind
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
            url: "sqlite://./data/localwayback.db".to_string(),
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
        if !self.url.starts_with("sqlite:") {
            return Err(CoreError::Config(format!(
                "database.url {:?} is unsupported in this build; only sqlite: URLs are \
                 available (Postgres is a planned feature)",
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
}

impl Default for WaybackConfig {
    fn default() -> Self {
        Self {
            missing_asset: MissingAssetPolicy::Offline,
            max_rewrite_bytes: 32 * 1024 * 1024,
            max_payload_bytes: 64 * 1024 * 1024,
            passthrough_hosts: Vec::new(),
        }
    }
}

impl WaybackConfig {
    fn validate(&self) -> Result<()> {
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
fn redact_url(url: &str) -> String {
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
}
