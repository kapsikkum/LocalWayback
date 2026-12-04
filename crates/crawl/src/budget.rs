//! Run budgets. Hitting one is a clean `aborted`, never a `failed` (§8.5.8).
//!
//! The counters are owned by a batch and updated after every fetch. The check
//! runs before every single fetch so a hard stop cannot overshoot by more than
//! the request already in flight.

use std::time::{Duration, Instant};

use crate::model::{BudgetStop, StopReason};

#[derive(Debug, Clone)]
pub struct BudgetLimits {
    pub max_pages: u64,
    pub max_bytes: u64,
    pub max_duration: Duration,
}

impl BudgetLimits {
    pub fn new(max_pages: u64, max_bytes: u64, max_duration_s: u64) -> Self {
        Self {
            max_pages,
            max_bytes,
            max_duration: Duration::from_secs(max_duration_s),
        }
    }
}

#[derive(Debug)]
pub struct Budget {
    pub limits: BudgetLimits,
    pub pages: u64,
    pub bytes: u64,
    started: Instant,
    started_ms: i64,
}

impl Budget {
    pub fn new(limits: BudgetLimits) -> Self {
        Self {
            limits,
            pages: 0,
            bytes: 0,
            started: Instant::now(),
            started_ms: localwayback_core::ids::now_ms(),
        }
    }

    /// Resume a run whose budget clock began at `started_ms` (epoch millis).
    pub fn resume(limits: BudgetLimits, pages: u64, bytes: u64, started_ms: i64) -> Self {
        let elapsed_ms = (localwayback_core::ids::now_ms() - started_ms).max(0) as u64;
        let started = Instant::now()
            .checked_sub(Duration::from_millis(elapsed_ms.min(86_400_000)))
            .unwrap_or_else(Instant::now);
        Self {
            limits,
            pages,
            bytes,
            started,
            started_ms,
        }
    }

    pub fn started_ms(&self) -> i64 {
        self.started_ms
    }

    pub fn elapsed(&self) -> Duration {
        self.started.elapsed()
    }

    /// `Some(stop)` when the next fetch must not start.
    pub fn check(&self) -> Option<BudgetStop> {
        if self.pages >= self.limits.max_pages {
            return Some(BudgetStop::new(
                StopReason::BudgetPages,
                format!(
                    "{} pages reached (cap {})",
                    self.pages, self.limits.max_pages
                ),
            ));
        }
        if self.bytes >= self.limits.max_bytes {
            return Some(BudgetStop::new(
                StopReason::BudgetBytes,
                format!(
                    "{} bytes reached (cap {})",
                    self.bytes, self.limits.max_bytes
                ),
            ));
        }
        let elapsed = self.elapsed();
        if elapsed >= self.limits.max_duration {
            return Some(BudgetStop::new(
                StopReason::BudgetTime,
                format!(
                    "{}s elapsed (cap {}s)",
                    elapsed.as_secs(),
                    self.limits.max_duration.as_secs()
                ),
            ));
        }
        None
    }

    /// Record one fetched page (or at least one request) and its wire bytes.
    pub fn record(&mut self, bytes: u64) {
        self.pages = self.pages.saturating_add(1);
        self.bytes = self.bytes.saturating_add(bytes);
    }

    /// Remaining bytes before the cap, used to trim a body read.
    pub fn bytes_left(&self) -> u64 {
        self.limits.max_bytes.saturating_sub(self.bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn budget_abort_reason_is_specific() {
        let mut budget = Budget::new(BudgetLimits::new(2, 1_000, 60));
        assert!(budget.check().is_none());
        budget.record(400);
        assert!(budget.check().is_none());
        budget.record(400);
        assert_eq!(
            budget.check().map(|stop| stop.reason),
            Some(StopReason::BudgetPages)
        );

        let mut bytes = Budget::new(BudgetLimits::new(10, 100, 60));
        bytes.record(120);
        let stop = bytes.check().expect("byte budget");
        assert_eq!(stop.reason, StopReason::BudgetBytes);
        assert_eq!(bytes.bytes_left(), 0);

        let time = Budget {
            limits: BudgetLimits::new(10, 10, 0),
            pages: 0,
            bytes: 0,
            started: Instant::now() - Duration::from_secs(1),
            started_ms: localwayback_core::ids::now_ms() - 1_000,
        };
        let stop = time.check().expect("time budget");
        assert_eq!(stop.reason, StopReason::BudgetTime);
        assert!(stop.reason.is_clean());
    }
}
