//! In-memory per-IP login attempt limiter.

use std::collections::{HashMap, VecDeque};
use std::net::IpAddr;
use std::sync::Mutex;
use std::time::{Duration, Instant};

const WINDOW: Duration = Duration::from_secs(60);

/// Distinct client addresses tracked at once. Past this, expired buckets are
/// swept; if the table is still full, new addresses share one bucket (which is
/// stricter, never looser) instead of growing the map without bound.
const MAX_TRACKED: usize = 4096;

/// Sliding one-minute window, keyed by client IP.
pub struct LoginLimiter {
    per_minute: usize,
    max_tracked: usize,
    attempts: Mutex<HashMap<IpAddr, VecDeque<Instant>>>,
}

impl LoginLimiter {
    pub fn new(per_minute: usize) -> Self {
        Self::with_capacity(per_minute, MAX_TRACKED)
    }

    fn with_capacity(per_minute: usize, max_tracked: usize) -> Self {
        Self {
            per_minute: per_minute.max(1),
            max_tracked: max_tracked.max(1),
            attempts: Mutex::new(HashMap::new()),
        }
    }

    /// Number of addresses currently tracked.
    pub fn tracked(&self) -> usize {
        match self.attempts.lock() {
            Ok(guard) => guard.len(),
            Err(poisoned) => poisoned.into_inner().len(),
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
        if guard.len() >= self.max_tracked && !guard.contains_key(&key) {
            guard.retain(|_, bucket| {
                bucket
                    .back()
                    .is_some_and(|at| now.duration_since(*at) < WINDOW)
            });
        }
        let key = if guard.len() >= self.max_tracked && !guard.contains_key(&key) {
            IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED)
        } else {
            key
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

    #[test]
    fn table_is_bounded_and_overflow_shares_a_bucket() {
        let limiter = LoginLimiter::with_capacity(2, 3);
        for last in 1..=3 {
            assert!(limiter.allow(ip(last)));
        }
        assert_eq!(limiter.tracked(), 3);
        // The table is full of live buckets: new addresses share the overflow
        // bucket, so the third newcomer is limited even from a fresh address.
        assert!(limiter.allow(ip(10)));
        assert!(limiter.allow(ip(11)));
        assert!(!limiter.allow(ip(12)));
        assert!(limiter.tracked() <= 4, "never grows past cap plus overflow");
        // Known addresses keep their own bucket.
        assert!(limiter.allow(ip(1)));
    }
}
