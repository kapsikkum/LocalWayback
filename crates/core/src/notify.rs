//! Best-effort webhook delivery for operator notifications.
//!
//! Delivery never runs on the inserting request's path. Redirects are disabled
//! outright, and the target must be `http(s)` and resolve only to public
//! addresses, so a webhook cannot be used to probe the host's private network.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::OnceLock;
use std::time::Duration;

use reqwest::Url;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use tokio::net::lookup_host;
use tracing::{debug, warn};

use crate::config::{NotificationsConfig, level_rank, redact_url};
use crate::repos::notifications::NotificationRecord;

static CONFIG: OnceLock<NotificationsConfig> = OnceLock::new();

/// Install the process-wide webhook configuration. Called once at startup.
pub fn configure(config: &NotificationsConfig) {
    let _ = CONFIG.set(config.clone());
}

fn config() -> Option<&'static NotificationsConfig> {
    CONFIG.get()
}

/// The JSON body posted to the configured endpoint.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct WebhookPayload {
    pub event: String,
    pub id: String,
    pub level: String,
    pub code: String,
    pub message: String,
    pub detail: Option<Value>,
    /// RFC 3339 UTC.
    pub created_at: String,
}

impl WebhookPayload {
    pub fn from_record(record: &NotificationRecord) -> Self {
        Self {
            event: "notification".to_string(),
            id: record.id.clone(),
            level: record.level.clone(),
            code: record.code.clone(),
            message: record.message.clone(),
            detail: record.detail(),
            created_at: rfc3339(record.created_at),
        }
    }

    pub fn test_event() -> Self {
        Self {
            event: "notification.test".to_string(),
            id: "test".to_string(),
            level: "info".to_string(),
            code: "webhook_test".to_string(),
            message: "LocalWayback webhook test".to_string(),
            detail: None,
            created_at: rfc3339(crate::ids::now_ms()),
        }
    }
}

/// Result of a test or background delivery. Never contains the URL or a
/// response body.
#[derive(Debug, Clone, Serialize)]
pub struct DeliveryOutcome {
    pub enabled: bool,
    pub delivered: bool,
    pub status: Option<u16>,
    pub attempts: u32,
    pub error: Option<String>,
}

impl DeliveryOutcome {
    fn disabled() -> Self {
        Self {
            enabled: false,
            delivered: false,
            status: None,
            attempts: 0,
            error: None,
        }
    }
}

/// Fire-and-forget delivery for an inserted row. The caller has already
/// committed the notification.
pub fn dispatch(record: &NotificationRecord) {
    let Some(config) = config() else {
        return;
    };
    if !config.enabled || config.webhook_url.trim().is_empty() {
        return;
    }
    let level = level_rank(&record.level).unwrap_or(2);
    let minimum = level_rank(&config.min_level).unwrap_or(2);
    if level < minimum {
        return;
    }
    let config = config.clone();
    let payload = WebhookPayload::from_record(record);
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        debug!("no async runtime; webhook delivery skipped");
        return;
    };
    handle.spawn(async move {
        let outcome = deliver(&config, &payload).await;
        if outcome.delivered {
            debug!(
                code = %payload.code,
                status = ?outcome.status,
                "notification webhook delivered"
            );
        } else {
            warn!(
                code = %payload.code,
                attempts = outcome.attempts,
                status = ?outcome.status,
                error = ?outcome.error,
                "notification webhook delivery failed"
            );
        }
    });
}

/// Send a synthetic event from the admin test button. This does not write a
/// notification row.
pub async fn send_test(config: &NotificationsConfig) -> DeliveryOutcome {
    if !config.enabled {
        return DeliveryOutcome::disabled();
    }
    deliver(config, &WebhookPayload::test_event()).await
}

async fn deliver(config: &NotificationsConfig, payload: &WebhookPayload) -> DeliveryOutcome {
    let raw = config.webhook_url.trim();
    if raw.is_empty() {
        return DeliveryOutcome {
            enabled: true,
            delivered: false,
            status: None,
            attempts: 0,
            error: Some("webhook_url is empty".to_string()),
        };
    }
    let url = match Url::parse(raw) {
        Ok(url) => url,
        Err(_) => {
            return DeliveryOutcome {
                enabled: true,
                delivered: false,
                status: None,
                attempts: 0,
                error: Some("webhook_url is not a valid URL".to_string()),
            };
        }
    };
    let addresses = match public_target(&url).await {
        Ok(addresses) => addresses,
        Err(message) => {
            return DeliveryOutcome {
                enabled: true,
                delivered: false,
                status: None,
                attempts: 0,
                error: Some(message),
            };
        }
    };
    let host = url.host_str().unwrap_or_default().to_string();
    let timeout = Duration::from_millis(config.timeout_ms.clamp(1, 120_000));
    let mut attempts = 0u32;
    let mut last_status = None;
    let mut last_error = None;

    while attempts < config.max_attempts.clamp(1, 10) {
        attempts += 1;
        let mut builder = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(timeout)
            .user_agent(concat!(
                "LocalWayback/",
                env!("CARGO_PKG_VERSION"),
                " notification-webhook"
            ));
        if let Some(address) = addresses.first() {
            builder = builder.resolve(&host, *address);
        }
        let client = match builder.build() {
            Ok(client) => client,
            Err(_) => {
                return DeliveryOutcome {
                    enabled: true,
                    delivered: false,
                    status: None,
                    attempts,
                    error: Some("could not build the HTTP client".to_string()),
                };
            }
        };
        match client.post(url.clone()).json(payload).send().await {
            Ok(response) => {
                let status = response.status();
                last_status = Some(status.as_u16());
                if status.is_success() {
                    return DeliveryOutcome {
                        enabled: true,
                        delivered: true,
                        status: last_status,
                        attempts,
                        error: None,
                    };
                }
                last_error = Some(format!("endpoint returned HTTP {}", status.as_u16()));
            }
            Err(err) => {
                // reqwest errors can include the URL; keep only a category.
                last_error = Some(if err.is_timeout() {
                    "request timed out".to_string()
                } else if err.is_connect() {
                    "could not connect to the endpoint".to_string()
                } else {
                    "request failed".to_string()
                });
            }
        }
        if attempts < config.max_attempts.clamp(1, 10) {
            let delay = Duration::from_millis(200u64 << (attempts - 1).min(5));
            tokio::time::sleep(delay).await;
        }
    }

    DeliveryOutcome {
        enabled: true,
        delivered: false,
        status: last_status,
        attempts,
        error: last_error,
    }
}

/// Resolve a URL to public addresses or reject it. The caller pins the first
/// address in the HTTP client so the DNS answer checked here is the one used.
async fn public_target(url: &Url) -> Result<Vec<SocketAddr>, String> {
    if !matches!(url.scheme(), "http" | "https") {
        return Err("webhook_url must use http or https".to_string());
    }
    if url.host_str().is_none() {
        return Err("webhook_url has no host".to_string());
    }
    if !url.username().is_empty() || url.password().is_some() {
        // Userinfo is allowed for legacy endpoints but never logged; requiring
        // no userinfo would make the config error text need the URL.
        debug!(url = %redact_url(url.as_str()), "webhook URL carries userinfo");
    }
    let port = url.port_or_known_default().unwrap_or(443);
    if let Some(host) = url.host_str()
        && let Ok(ip) = host.parse::<IpAddr>()
    {
        if !is_public_ip(ip) {
            return Err("webhook target is a private or reserved address".to_string());
        }
        return Ok(vec![SocketAddr::new(ip, port)]);
    }
    let host = url
        .host_str()
        .ok_or_else(|| "webhook_url has no host".to_string())?;
    let resolved: Vec<SocketAddr> = lookup_host((host, port))
        .await
        .map_err(|_| "could not resolve the webhook host".to_string())?
        .collect();
    if resolved.is_empty() {
        return Err("could not resolve the webhook host".to_string());
    }
    for address in &resolved {
        if !is_public_ip(address.ip()) {
            return Err("webhook target resolves to a private or reserved address".to_string());
        }
    }
    Ok(resolved)
}

/// True only for globally routable unicast addresses.
pub fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => is_public_ipv4(ip),
        IpAddr::V6(ip) => is_public_ipv6(ip),
    }
}

fn is_public_ipv4(ip: Ipv4Addr) -> bool {
    let octets = ip.octets();
    !(ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_multicast()
        || ip.is_unspecified()
        || octets[0] == 0
        || (octets[0] == 100 && (64..=127).contains(&octets[1]))
        || (octets[0] == 192 && octets[1] == 0 && octets[2] == 0)
        || (octets[0] == 192 && octets[1] == 0 && octets[2] == 2)
        || (octets[0] == 192 && octets[1] == 88 && octets[2] == 99)
        || (octets[0] == 198 && (octets[1] == 18 || octets[1] == 19))
        || (octets[0] == 198 && octets[1] == 51 && octets[2] == 100)
        || (octets[0] == 203 && octets[1] == 0 && octets[2] == 113)
        || octets[0] >= 240)
}

fn is_public_ipv6(ip: Ipv6Addr) -> bool {
    if ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_multicast()
        || ip.is_unique_local()
        || ip.is_unicast_link_local()
    {
        return false;
    }
    let segments = ip.segments();
    // Documentation, 6to4, Teredo and other special-purpose prefixes.
    if (segments[0] & 0xfff0) == 0x3ff0
        || segments[0] == 0x2002
        || (segments[0] == 0x0064 && segments[1] == 0xff9b)
        || (segments[0] == 0x2001
            && (segments[1] == 0
                || segments[1] == 0x0002
                || segments[1] == 0x0db8
                || (segments[1] & 0xfff0) == 0x0010))
        || (segments[0] == 0x0100 && segments[1] == 0)
    {
        return false;
    }
    if let Some(ipv4) = ip.to_ipv4_mapped() {
        return is_public_ipv4(ipv4);
    }
    true
}

/// Render epoch milliseconds as RFC 3339 UTC with a `Z` suffix.
pub fn rfc3339(ms: i64) -> String {
    let seconds = ms.div_euclid(1000);
    let nanos = (ms.rem_euclid(1000) * 1_000_000) as u32;
    OffsetDateTime::from_unix_timestamp(seconds)
        .ok()
        .and_then(|datetime| {
            datetime
                .replace_nanosecond(nanos)
                .ok()
                .and_then(|value| value.format(&Rfc3339).ok())
        })
        .map(|value| value.replace("+00:00", "Z"))
        .unwrap_or_else(|| "1970-01-01T00:00:00Z".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn payload_shape_is_stable() {
        let record = NotificationRecord {
            id: "01TEST".to_string(),
            level: "error".to_string(),
            code: "job_failed".to_string(),
            message: "job failed".to_string(),
            detail_json: Some(r#"{"job_id":"abc"}"#.to_string()),
            acknowledged: false,
            created_at: 1_700_000_000_000,
        };
        let payload = WebhookPayload::from_record(&record);
        let json = serde_json::to_value(&payload).expect("json");
        assert_eq!(json["event"], "notification");
        assert_eq!(json["id"], "01TEST");
        assert_eq!(json["level"], "error");
        assert_eq!(json["code"], "job_failed");
        assert_eq!(json["detail"]["job_id"], "abc");
        assert_eq!(json["created_at"], "2023-11-14T22:13:20Z");
    }

    #[test]
    fn private_and_reserved_addresses_are_rejected() {
        for ip in [
            "127.0.0.1",
            "10.0.0.1",
            "192.168.1.1",
            "172.16.0.1",
            "169.254.169.254",
            "::1",
            "fe80::1",
            "fd00::1",
        ] {
            assert!(!is_public_ip(ip.parse().expect("ip")), "{ip}");
        }
        assert!(is_public_ip("8.8.8.8".parse().expect("ip")));
        assert!(is_public_ip("2001:4860:4860::8888".parse().expect("ip")));
    }
}
