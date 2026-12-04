//! Retry delay calculation: exponential with bounded jitter.

use std::time::Duration;

/// Base delay for the first retry.
pub const DEFAULT_BASE: Duration = Duration::from_secs(2);
/// Ceiling for a single retry delay.
pub const DEFAULT_CAP: Duration = Duration::from_secs(30 * 60);

/// Delay before retry number `attempt` (1-based, matching `jobs.attempts`).
///
/// `base * 2^(attempt-1)`, capped, then multiplied by a jitter factor in
/// `[0.8, 1.2)` so a fleet of workers does not retry in lockstep.
pub fn delay_for(attempt: i64, base: Duration, cap: Duration) -> Duration {
    let exponent = u32::try_from(attempt.saturating_sub(1).clamp(0, 20)).unwrap_or(20);
    let multiplier = 1u128 << exponent;
    let nominal = base
        .as_millis()
        .saturating_mul(multiplier)
        .min(cap.as_millis());
    let jitter: f64 = 0.8 + rand::random::<f64>() * 0.4;
    let millis = (nominal as f64 * jitter).round().max(1.0);
    Duration::from_millis(u64::try_from(millis as u128).unwrap_or(u64::MAX))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grows_exponentially_then_caps() {
        let base = Duration::from_secs(1);
        let cap = Duration::from_secs(60);
        let d1 = delay_for(1, base, cap).as_millis();
        let d4 = delay_for(4, base, cap).as_millis();
        assert!((800..=1_200).contains(&d1), "{d1}");
        assert!((6_400..=9_600).contains(&d4), "{d4}");
        let capped = delay_for(30, base, cap).as_millis();
        assert!((48_000..=72_000).contains(&capped), "{capped}");
    }

    #[test]
    fn jitter_stays_in_bounds() {
        let base = Duration::from_secs(10);
        let cap = Duration::from_secs(600);
        for _ in 0..1_000 {
            let d = delay_for(2, base, cap).as_millis();
            assert!((16_000..=24_000).contains(&d), "{d}");
        }
    }
}
