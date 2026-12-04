//! In-memory per-IP login attempt limiter.

use std::collections::{HashMap, VecDeque};
use std::net::IpAddr;
use std::sync::Mutex;
use std::time::{Duration, Instant};

const WINDOW: Duration = Duration::from_secs(60);

/// Sliding one-minute window, keyed by client IP.
pub struct LoginLimiter {
    per_minute: usize,
    attempts: Mutex<HashMap<IpAddr, VecDeque<Instant>>>,
}

impl LoginLimiter {
    pub fn new(per_minute: usize) -> Self {
        Self {
            per_minute: per_minute.max(1),
            attempts: Mutex::new(HashMap::new()),
        }
    }

    /// Record an attempt and return whether it is allowed. A missing peer
    /// address shares one bucket, which is safer than disabling the limit.
    pub fn allow(&self, ip: Option<IpAddr>) -> bool {
        let key = ip.unwrap_or(IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED));
        let now = Instant::now();
        let mut guard = match self.attempts.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        let bucket = guard.entry(key).or_default();
        while bucket
            .front()
            .is_some_and(|at| now.duration_since(*at) >= WINDOW)
        {
            bucket.pop_front();
        }
        if bucket.len() >= self.per_minute {
            return false;
        }
        bucket.push_back(now);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(last: u8) -> Option<IpAddr> {
        Some(IpAddr::V4(std::net::Ipv4Addr::new(127, 0, 0, last)))
    }

    #[test]
    fn allows_ten_then_blocks() {
        let limiter = LoginLimiter::new(10);
        for _ in 0..10 {
            assert!(limiter.allow(ip(1)));
        }
        assert!(!limiter.allow(ip(1)));
        assert!(limiter.allow(ip(2)));
    }
}
