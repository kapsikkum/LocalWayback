//! SSRF guard (§8.5.4, §15.4).
//!
//! Resolve the name **once**, reject every non-public address in the answer,
//! then pin the chosen address for the connection while the original `Host`
//! header is still sent. This defeats DNS rebinding: a second lookup by the
//! HTTP stack would see the pinned address, not a new private one.
//!
//! Redirects are re-validated by the fetch loop. `allow_private_targets` only
//! permits a host that is explicitly in `private_allowlist`.

use std::net::{IpAddr, SocketAddr};

use url::Url;

use localwayback_ia::client::is_public_ip;

use crate::error::{CrawlError, Result};

#[derive(Debug, Clone, Default)]
pub struct TargetPolicy {
    pub allow_private: bool,
    pub allowlist: Vec<String>,
}

impl TargetPolicy {
    pub fn is_allowlisted(&self, host: &str) -> bool {
        let host = host
            .trim_matches(|ch| ch == '[' || ch == ']')
            .to_ascii_lowercase();
        self.allowlist
            .iter()
            .any(|entry| entry.trim().eq_ignore_ascii_case(&host))
    }
}

#[derive(Debug, Clone)]
pub struct PinnedTarget {
    pub host: String,
    pub port: u16,
    pub addr: SocketAddr,
    pub private_allowed: bool,
}

/// Reject loopback, RFC1918, link-local, CGNAT, multicast and the cloud
/// metadata address. IPv4-mapped IPv6 is unwrapped first.
pub fn is_blocked_ip(ip: IpAddr) -> bool {
    if !is_public_ip(ip) {
        return true;
    }
    match ip {
        IpAddr::V4(ip) => {
            let octets = ip.octets();
            // 0.0.0.0/8 "this network" and 169.254.169.254 metadata.
            octets[0] == 0 || octets == [169, 254, 169, 254]
        }
        IpAddr::V6(ip) => {
            if let Some(mapped) = ip.to_ipv4_mapped() {
                let octets = mapped.octets();
                return octets[0] == 0 || octets == [169, 254, 169, 254];
            }
            let segments = ip.segments();
            // IPv4-compatible ::/96 and documentation 2001:db8::/32.
            segments[0] == 0
                || (segments[0] == 0x2001 && segments[1] == 0x0db8)
                // 6to4 / teredo can tunnel to private v4; treat as unsafe.
                || segments[0] == 0x2002
                || (segments[0] == 0x2001 && segments[1] == 0x0000)
        }
    }
}

/// Resolve a URL to one validated, pinned socket address.
pub async fn resolve(url: &Url, policy: &TargetPolicy) -> Result<PinnedTarget> {
    if !matches!(url.scheme(), "http" | "https") {
        return Err(CrawlError::Invalid(format!(
            "unsupported scheme {:?}",
            url.scheme()
        )));
    }
    let host = url
        .host_str()
        .ok_or_else(|| CrawlError::Invalid("URL has no host".to_string()))?
        .to_ascii_lowercase();
    if host.is_empty() {
        return Err(CrawlError::Invalid("URL has an empty host".to_string()));
    }
    let port = url.port_or_known_default().unwrap_or(80);
    let private_allowed = policy.allow_private && policy.is_allowlisted(&host);

    if !private_allowed {
        if host == "localhost" || host.ends_with(".localhost") {
            return Err(CrawlError::PrivateTarget(host));
        }
        if let Ok(ip) = host
            .trim_matches(|ch| ch == '[' || ch == ']')
            .parse::<IpAddr>()
        {
            if is_blocked_ip(ip) {
                return Err(CrawlError::PrivateTarget(ip.to_string()));
            }
            return Ok(PinnedTarget {
                host,
                port,
                addr: SocketAddr::new(ip, port),
                private_allowed,
            });
        }
    }

    let addresses: Vec<SocketAddr> = tokio::net::lookup_host((host.as_str(), port))
        .await
        .map_err(|err| CrawlError::Http {
            url: url.to_string(),
            message: format!("cannot resolve {host}: {err}"),
        })?
        .collect();
    if addresses.is_empty() {
        return Err(CrawlError::Http {
            url: url.to_string(),
            message: format!("{host} resolved to nothing"),
        });
    }
    if !private_allowed {
        for address in &addresses {
            if is_blocked_ip(address.ip()) {
                return Err(CrawlError::PrivateTarget(address.ip().to_string()));
            }
        }
    }
    Ok(PinnedTarget {
        host,
        port,
        addr: addresses[0],
        private_allowed,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ssrf_block_table() {
        let blocked = [
            "127.0.0.1",
            "127.1.2.3",
            "10.1.2.3",
            "172.16.0.9",
            "172.31.255.255",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "100.127.255.255",
            "0.0.0.0",
            "0.1.2.3",
            "224.0.0.1",
            "255.255.255.255",
            "198.18.0.1",
            "192.0.0.8",
            "::1",
            "::",
            "fc00::1",
            "fd12:3456::1",
            "fe80::1",
            "ff02::1",
            "2001:db8::1",
            "::ffff:127.0.0.1",
            "::ffff:169.254.169.254",
        ];
        for value in blocked {
            let ip: IpAddr = value.parse().expect("ip");
            assert!(is_blocked_ip(ip), "{value} must be blocked");
        }

        let allowed = ["8.8.8.8", "1.1.1.1", "93.184.216.34", "2606:2800:220:1::1"];
        for value in allowed {
            let ip: IpAddr = value.parse().expect("ip");
            assert!(!is_blocked_ip(ip), "{value} must be allowed");
        }
    }

    #[tokio::test]
    async fn literal_private_targets_are_rejected() {
        let url = Url::parse("http://169.254.169.254/latest/meta-data").expect("url");
        let err = resolve(&url, &TargetPolicy::default())
            .await
            .expect_err("must reject");
        assert!(matches!(err, CrawlError::PrivateTarget(_)));

        let url = Url::parse("http://[::1]:8080/").expect("url");
        assert!(resolve(&url, &TargetPolicy::default()).await.is_err());
    }

    #[tokio::test]
    async fn allowlist_only_permits_explicit_hosts() {
        let policy = TargetPolicy {
            allow_private: true,
            allowlist: vec!["127.0.0.1".to_string()],
        };
        let url = Url::parse("http://127.0.0.1:8450/").expect("url");
        let target = resolve(&url, &policy).await.expect("allowlisted");
        assert!(target.private_allowed);

        let other = Url::parse("http://127.0.0.2:8450/").expect("url");
        assert!(resolve(&other, &policy).await.is_err());
    }
}
