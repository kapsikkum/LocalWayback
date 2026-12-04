//! Read-only configuration view with redaction.
//!
//! There is no config writer in this build. The screen shows exactly what the
//! process loaded at startup, marks every key as restart-required, and replaces
//! secret-bearing values before serialisation. A secret value must never reach
//! the response body, including through error text or a database URL.

use localwayback_core::config::Config;
use serde::Serialize;
use serde_json::{Map, Value};

/// One key that cannot be changed without restarting the process.
#[derive(Debug, Clone, Serialize)]
pub struct RestartKey {
    pub key: &'static str,
    pub note: &'static str,
}

/// Response shape for `GET /api/v1/admin/config`.
#[derive(Debug, Clone, Serialize)]
pub struct ConfigView {
    pub read_only: bool,
    pub live_reload: bool,
    pub secrets_redacted: bool,
    pub valid: bool,
    pub validation_error: Option<String>,
    pub restart_required: Vec<RestartKey>,
    pub config: Value,
}

/// Build the redacted, validated configuration view.
pub fn view(config: &Config) -> ConfigView {
    let (valid, validation_error) = match config.validate() {
        Ok(()) => (true, None),
        Err(err) => (false, Some(err.to_string())),
    };
    ConfigView {
        read_only: true,
        live_reload: false,
        secrets_redacted: true,
        valid,
        validation_error,
        restart_required: restart_required(),
        config: redacted(config),
    }
}

/// Every setting is restart-required because no runtime reconfiguration path
/// exists. Keep this list explicit so the screen cannot imply otherwise.
pub fn restart_required() -> Vec<RestartKey> {
    vec![
        RestartKey {
            key: "server.bind",
            note: "listener address is bound at startup",
        },
        RestartKey {
            key: "server.workers",
            note: "job runner concurrency is fixed at startup",
        },
        RestartKey {
            key: "database.url",
            note: "the connection pool is opened once",
        },
        RestartKey {
            key: "storage.data_dir",
            note: "data and backup paths are resolved at startup",
        },
        RestartKey {
            key: "storage.tiers",
            note: "tier routing and probe results are built at startup",
        },
        RestartKey {
            key: "logging.level",
            note: "the tracing filter is installed before the server binds",
        },
        RestartKey {
            key: "auth.enabled",
            note: "auth middleware is composed at startup",
        },
        RestartKey {
            key: "uploads",
            note: "upload limits are captured by the ingest service",
        },
        RestartKey {
            key: "preview",
            note: "preview workers and cache paths are built at startup",
        },
        RestartKey {
            key: "admin.enabled",
            note: "admin routers are mounted conditionally at startup",
        },
    ]
}

/// Serialise a config and redact every secret-bearing value.
pub fn redacted(config: &Config) -> Value {
    let mut value = serde_json::to_value(config).unwrap_or(Value::Null);
    redact_value(&mut value);
    value
}

fn redact_value(value: &mut Value) {
    match value {
        Value::Object(map) => {
            for (key, item) in map.iter_mut() {
                if is_secret_key(key) {
                    *item = Value::String("<redacted>".to_string());
                    continue;
                }
                redact_value(item);
                let is_url =
                    key.eq_ignore_ascii_case("url") || key.to_ascii_lowercase().ends_with("_url");
                if is_url && let Some(text) = item.as_str() {
                    *item = Value::String(redact_url(text));
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                redact_value(item);
            }
        }
        _ => {}
    }
}

fn is_secret_key(key: &str) -> bool {
    let key = key.to_ascii_lowercase();
    // Durations and limits are not secrets even when they name a session.
    if ["_hours", "_days", "_secs", "_bytes", "_pct", "_per_minute"]
        .iter()
        .any(|suffix| key.ends_with(suffix))
    {
        return false;
    }
    [
        "password",
        "passwd",
        "passphrase",
        "secret",
        "token",
        "api_key",
        "apikey",
        "access_key",
        "private_key",
        "credential",
        "authorization",
        "cookie",
        "session",
        // Chat webhooks (Slack, Discord, ...) carry the secret in the path.
        "webhook",
    ]
    .iter()
    .any(|needle| key.contains(needle))
}

/// Remove userinfo and secret query parameters from a URL-like string.
pub fn redact_url(url: &str) -> String {
    let mut out = String::with_capacity(url.len());
    let mut rest = url;
    while let Some(index) = rest.find("://") {
        let (before, after) = rest.split_at(index + 3);
        out.push_str(before);
        let authority_end = after.find(['/', '?', '#', ' ']).unwrap_or(after.len());
        let authority = &after[..authority_end];
        if let Some(at) = authority.rfind('@') {
            out.push_str("<redacted>@");
            out.push_str(&authority[at + 1..]);
        } else {
            out.push_str(authority);
        }
        rest = &after[authority_end..];
    }
    out.push_str(rest);

    if let Some((base, query)) = out.split_once('?') {
        let mut rebuilt = base.to_string();
        rebuilt.push('?');
        let pairs: Vec<String> = query
            .split('&')
            .map(|pair| {
                let Some((key, _)) = pair.split_once('=') else {
                    return pair.to_string();
                };
                if is_secret_key(key) {
                    format!("{key}=<redacted>")
                } else {
                    pair.to_string()
                }
            })
            .collect();
        rebuilt.push_str(&pairs.join("&"));
        rebuilt
    } else {
        out
    }
}

/// Convenience for tests and callers that want a map rather than a typed view.
pub fn redacted_map(config: &Config) -> Map<String, Value> {
    match redacted(config) {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use localwayback_core::config::{DatabaseConfig, SecretString, TierConfig};

    #[test]
    fn every_secret_value_is_absent_from_serialised_output() {
        let mut config = Config {
            database: DatabaseConfig {
                url: "sqlite:///srv/archive.db?password=database-password".to_string(),
                max_connections: 2,
            },
            ..Config::default()
        };
        config.storage.tiers[0].access_key = Some(SecretString::new("access-key-value"));
        config.storage.tiers[0].secret_key = Some(SecretString::new("s3-secret-value"));
        config.storage.tiers.push(TierConfig {
            name: "s3-cold".to_string(),
            backend: "s3".to_string(),
            role: "cold".to_string(),
            bucket: Some("archive".to_string()),
            endpoint: Some("https://s3.example.test".to_string()),
            access_key: Some(SecretString::new("cold-access-key")),
            secret_key: Some(SecretString::new("cold-secret-key")),
            ..TierConfig::default()
        });

        let text = serde_json::to_string(&view(&config)).expect("json");
        for secret in [
            "access-key-value",
            "s3-secret-value",
            "cold-access-key",
            "cold-secret-key",
            "database-password",
        ] {
            assert!(!text.contains(secret), "{secret} leaked: {text}");
        }
        assert!(text.contains("<redacted>"));
        assert!(text.contains("\"read_only\":true"));
    }

    #[test]
    fn webhook_url_path_secrets_are_redacted() {
        let mut config = Config::default();
        config.notifications.enabled = true;
        config.notifications.webhook_url =
            "https://hooks.example.test/services/T000/B000/path-secret-value".to_string();
        let text = serde_json::to_string(&view(&config)).expect("json");
        assert!(!text.contains("path-secret-value"), "{text}");
        assert!(!text.contains("hooks.example.test"), "{text}");
        assert!(is_secret_key("webhook_url"));
        assert!(!is_secret_key("timeout_ms"));
    }

    #[test]
    fn url_userinfo_is_redacted() {
        assert_eq!(
            redact_url("postgres://alice:hunter2@db.example/archive"),
            "postgres://<redacted>@db.example/archive"
        );
        assert_eq!(
            redact_url("https://example.test/path?token=abc&x=1"),
            "https://example.test/path?token=<redacted>&x=1"
        );
    }
}
