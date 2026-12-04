//! Per-host politeness: concurrency gate, request spacing and circuit breaker.
//!
//! The global semaphore is the uplink ceiling shared by every host. Each host
//! gets its own two-permit gate and a `next_at` timestamp: the gap between
//! requests is `max(default_delay, Crawl-delay)`. A circuit opens after N
//! consecutive failures or M `429`s and closes again after the cooldown.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use parking_lot::Mutex;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::time::Instant;

use crate::error::{CrawlError, Result};

#[derive(Debug, Clone)]
pub struct PolitenessConfig {
    pub global_concurrency: usize,
    pub per_host_concurrency: usize,
    pub default_delay: Duration,
    pub circuit_failures: u32,
    pub circuit_429s: u32,
    pub cooldown: Duration,
}

impl Default for PolitenessConfig {
    fn default() -> Self {
        Self {
            global_concurrency: 8,
            per_host_concurrency: 2,
            default_delay: Duration::from_millis(1_000),
            circuit_failures: 5,
            circuit_429s: 3,
            cooldown: Duration::from_secs(30 * 60),
        }
    }
}

struct HostGate {
    permits: Arc<Semaphore>,
    next_at: Mutex<Instant>,
    failures: AtomicU32,
    rate_429: AtomicU32,
    open_until: Mutex<Option<Instant>>,
}

impl HostGate {
    fn new(concurrency: usize) -> Self {
        Self {
            permits: Arc::new(Semaphore::new(concurrency.max(1))),
            next_at: Mutex::new(Instant::now()),
            failures: AtomicU32::new(0),
            rate_429: AtomicU32::new(0),
            open_until: Mutex::new(None),
        }
    }

    fn circuit_open(&self) -> bool {
        let mut open = self.open_until.lock();
        match *open {
            Some(until) if until > Instant::now() => true,
            Some(_) => {
                *open = None;
                false
            }
            None => false,
        }
    }
}

pub struct HostPermit {
    _global: OwnedSemaphorePermit,
    _host: OwnedSemaphorePermit,
}

pub struct Politeness {
    global: Arc<Semaphore>,
    hosts: Mutex<HashMap<String, Arc<HostGate>>>,
    config: PolitenessConfig,
}

impl Politeness {
    pub fn new(config: PolitenessConfig) -> Arc<Self> {
        Arc::new(Self {
            global: Arc::new(Semaphore::new(config.global_concurrency.max(1))),
            hosts: Mutex::new(HashMap::new()),
            config,
        })
    }

    fn gate(&self, host: &str) -> Arc<HostGate> {
        self.hosts
            .lock()
            .entry(host.to_string())
            .or_insert_with(|| Arc::new(HostGate::new(self.config.per_host_concurrency)))
            .clone()
    }

    pub fn circuit_open(&self, host: &str) -> bool {
        self.gate(host).circuit_open()
    }

    pub fn default_delay(&self) -> Duration {
        self.config.default_delay
    }

    /// Wait for a slot on both the global and the host gate, then space the
    /// request from the previous one by `delay` (already `max`-ed by caller).
    pub async fn acquire(&self, host: &str, delay: Duration) -> Result<HostPermit> {
        let gate = self.gate(host);
        if gate.circuit_open() {
            return Err(CrawlError::Invalid(format!(
                "circuit open for {host}; host is deferred"
            )));
        }
        let global = self
            .global
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| CrawlError::Invalid("global crawl limiter closed".to_string()))?;
        let host_permit = gate
            .permits
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| CrawlError::Invalid("host crawl limiter closed".to_string()))?;

        let wait = {
            let mut next_at = gate.next_at.lock();
            let now = Instant::now();
            let wait = next_at.saturating_duration_since(now);
            *next_at = now + wait + delay;
            wait
        };
        if !wait.is_zero() {
            tokio::time::sleep(wait).await;
        }

        Ok(HostPermit {
            _global: global,
            _host: host_permit,
        })
    }

    /// A successful response closes the failure counters and the circuit.
    pub fn note_success(&self, host: &str) {
        let gate = self.gate(host);
        gate.failures.store(0, Ordering::Relaxed);
        gate.rate_429.store(0, Ordering::Relaxed);
        *gate.open_until.lock() = None;
    }

    /// Record a transport/5xx failure. Returns true when this tripped the
    /// breaker.
    pub fn note_failure(&self, host: &str) -> bool {
        let gate = self.gate(host);
        let failures = gate.failures.fetch_add(1, Ordering::Relaxed) + 1;
        if failures >= self.config.circuit_failures {
            *gate.open_until.lock() = Some(Instant::now() + self.config.cooldown);
            gate.failures.store(0, Ordering::Relaxed);
            return true;
        }
        false
    }

    /// Record a `429`/`503`. Returns true when this tripped the breaker.
    pub fn note_429(&self, host: &str) -> bool {
        let gate = self.gate(host);
        let count = gate.rate_429.fetch_add(1, Ordering::Relaxed) + 1;
        if count >= self.config.circuit_429s {
            *gate.open_until.lock() = Some(Instant::now() + self.config.cooldown);
            gate.rate_429.store(0, Ordering::Relaxed);
            return true;
        }
        false
    }
}
