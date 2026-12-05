//! Seed schedules: a tiny, dependency-free cron subset (all times UTC).
//!
//! Supported:
//!
//! * aliases `@hourly`, `@daily` (`@midnight`), `@weekly`, `@monthly`,
//!   `@yearly` (`@annually`);
//! * five fields `minute hour day-of-month month day-of-week`, each one of
//!   `*`, a number, a range `a-b`, `*/n`, `a-b/n`, or a comma list of those;
//! * day-of-week `0`–`7` (both `0` and `7` are Sunday).
//!
//! Not supported (rejected at seed creation, never silently ignored): month
//! and weekday names (`JAN`, `MON`), `?`, `L`, `W`, `#`, `a/n` without a range,
//! `@reboot`, and a seconds or year field. When both day-of-month and
//! day-of-week are restricted, either one matching fires (classic cron).
//!
//! A schedule is a set of instants. A seed is *due* when at least one instant
//! lies in `(anchor, now]`, where the anchor is the start of its latest run (or
//! its creation time). However many instants were missed, that is one catch-up
//! run: starting a run moves the anchor to `now`.

use time::OffsetDateTime;

use crate::error::{CrawlError, Result};

const MINUTE_MS: i64 = 60_000;
const DAY_MS: i64 = 86_400_000;
/// Far enough to cross a leap-day gap (`0 0 29 2 *`).
const MAX_SCAN_DAYS: i64 = 366 * 8;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Schedule {
    minutes: u64,
    hours: u64,
    dom: u64,
    months: u64,
    dow: u64,
    dom_any: bool,
    dow_any: bool,
}

impl Schedule {
    pub fn parse(text: &str) -> Result<Self> {
        let text = text.trim();
        let expanded = match text.to_ascii_lowercase().as_str() {
            "@hourly" => "0 * * * *",
            "@daily" | "@midnight" => "0 0 * * *",
            "@weekly" => "0 0 * * 0",
            "@monthly" => "0 0 1 * *",
            "@yearly" | "@annually" => "0 0 1 1 *",
            other if other.starts_with('@') => {
                return Err(CrawlError::Invalid(format!(
                    "unsupported schedule {text:?}; use @hourly, @daily, @weekly, \
                     @monthly, @yearly or a 5-field cron"
                )));
            }
            _ => text,
        };
        let fields: Vec<&str> = expanded.split_whitespace().collect();
        if fields.len() != 5 {
            return Err(CrawlError::Invalid(format!(
                "schedule {text:?} must be an alias or 5 fields \
                 (minute hour day-of-month month day-of-week)"
            )));
        }
        let (minutes, _) = parse_field(fields[0], 0, 59, "minute")?;
        let (hours, _) = parse_field(fields[1], 0, 23, "hour")?;
        let (dom, dom_any) = parse_field(fields[2], 1, 31, "day-of-month")?;
        let (months, _) = parse_field(fields[3], 1, 12, "month")?;
        let (mut dow, dow_any) = parse_field(fields[4], 0, 7, "day-of-week")?;
        if dow & (1 << 7) != 0 {
            dow = (dow & !(1 << 7)) | 1;
        }
        Ok(Self {
            minutes,
            hours,
            dom,
            months,
            dow,
            dom_any,
            dow_any,
        })
    }

    /// The latest scheduled instant in `(after_ms, now_ms]`, in epoch ms.
    pub fn latest_in(&self, after_ms: i64, now_ms: i64) -> Option<i64> {
        if now_ms <= after_ms {
            return None;
        }
        let now_floor = now_ms.div_euclid(MINUTE_MS) * MINUTE_MS;
        let now_day = now_ms.div_euclid(DAY_MS);
        let after_day = after_ms.div_euclid(DAY_MS);
        let mut day = now_day;
        let mut scanned = 0;
        while day >= after_day && scanned < MAX_SCAN_DAYS {
            let day_start = day * DAY_MS;
            if self.day_matches(day_start) {
                let limit = if day == now_day {
                    ((now_floor - day_start) / MINUTE_MS) as u32
                } else {
                    24 * 60 - 1
                };
                if let Some(minute) = self.latest_minute_of_day(limit) {
                    let instant = day_start + i64::from(minute) * MINUTE_MS;
                    return (instant > after_ms).then_some(instant);
                }
            }
            day -= 1;
            scanned += 1;
        }
        None
    }

    /// The first scheduled instant strictly after `ts_ms`.
    pub fn next_after(&self, ts_ms: i64) -> Option<i64> {
        let start_day = ts_ms.div_euclid(DAY_MS);
        let ts_floor = ts_ms.div_euclid(MINUTE_MS) * MINUTE_MS;
        for offset in 0..MAX_SCAN_DAYS {
            let day = start_day + offset;
            let day_start = day * DAY_MS;
            if !self.day_matches(day_start) {
                continue;
            }
            let from = if offset == 0 {
                ((ts_floor - day_start) / MINUTE_MS + 1) as u32
            } else {
                0
            };
            if from >= 24 * 60 {
                continue;
            }
            if let Some(minute) = self.earliest_minute_of_day(from) {
                return Some(day_start + i64::from(minute) * MINUTE_MS);
            }
        }
        None
    }

    /// Due when an instant passed since `anchor_ms`. Any number of missed
    /// instants still answers `true` once, so callers start one catch-up run.
    pub fn is_due(&self, anchor_ms: i64, now_ms: i64) -> bool {
        self.latest_in(anchor_ms, now_ms).is_some()
    }

    fn day_matches(&self, day_start_ms: i64) -> bool {
        let Ok(dt) = OffsetDateTime::from_unix_timestamp(day_start_ms.div_euclid(1_000)) else {
            return false;
        };
        let month_ok = self.months >> (dt.month() as u8) & 1 == 1;
        let dom_hit = self.dom >> dt.day() & 1 == 1;
        let dow_hit = self.dow >> dt.weekday().number_days_from_sunday() & 1 == 1;
        let day_ok = match (self.dom_any, self.dow_any) {
            (true, true) => true,
            (true, false) => dow_hit,
            (false, true) => dom_hit,
            (false, false) => dom_hit || dow_hit,
        };
        month_ok && day_ok
    }

    fn latest_minute_of_day(&self, limit: u32) -> Option<u32> {
        let limit_hour = limit / 60;
        for hour in (0..=limit_hour).rev() {
            if self.hours >> hour & 1 == 0 {
                continue;
            }
            let max_minute = if hour == limit_hour { limit % 60 } else { 59 };
            for minute in (0..=max_minute).rev() {
                if self.minutes >> minute & 1 == 1 {
                    return Some(hour * 60 + minute);
                }
            }
        }
        None
    }

    fn earliest_minute_of_day(&self, from: u32) -> Option<u32> {
        let from_hour = from / 60;
        for hour in from_hour..24 {
            if self.hours >> hour & 1 == 0 {
                continue;
            }
            let min_minute = if hour == from_hour { from % 60 } else { 0 };
            for minute in min_minute..60 {
                if self.minutes >> minute & 1 == 1 {
                    return Some(hour * 60 + minute);
                }
            }
        }
        None
    }
}

/// Returns the value bitmask and whether the field was a bare `*`.
fn parse_field(text: &str, min: u32, max: u32, name: &str) -> Result<(u64, bool)> {
    let invalid = |detail: &str| {
        CrawlError::Invalid(format!("invalid {name} field {text:?}: {detail}"))
    };
    let mut mask = 0u64;
    for part in text.split(',') {
        let (range, step) = match part.split_once('/') {
            Some((range, step)) => {
                let step: u32 = step
                    .parse()
                    .map_err(|_| invalid("step is not a number"))?;
                if step == 0 {
                    return Err(invalid("step must be at least 1"));
                }
                (range, Some(step))
            }
            None => (part, None),
        };
        let (low, high) = if range == "*" {
            (min, max)
        } else if let Some((low, high)) = range.split_once('-') {
            (parse_number(low, &invalid)?, parse_number(high, &invalid)?)
        } else if step.is_some() {
            return Err(invalid("a step needs `*` or a range"));
        } else {
            let value = parse_number(range, &invalid)?;
            (value, value)
        };
        if low < min || high > max || low > high {
            return Err(invalid(&format!("expected {min}-{max}")));
        }
        let step = step.unwrap_or(1);
        let mut value = low;
        while value <= high {
            mask |= 1 << value;
            value += step;
        }
    }
    Ok((mask, text == "*"))
}

fn parse_number(text: &str, invalid: &dyn Fn(&str) -> CrawlError) -> Result<u32> {
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        return Err(invalid("only numbers, `*`, `-`, `,` and `/` are supported"));
    }
    text.parse().map_err(|_| invalid("number too large"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::macros::datetime;

    fn ms(dt: OffsetDateTime) -> i64 {
        dt.unix_timestamp() * 1_000
    }

    #[test]
    fn aliases_and_cron_parse() {
        for ok in [
            "@hourly",
            "@DAILY",
            "@weekly",
            "@monthly",
            "@yearly",
            "0 * * * *",
            "*/15 9-17 * * 1-5",
            "0,30 6 1,15 * *",
            "0 0 * * 7",
            " 5 4 * * * ",
        ] {
            Schedule::parse(ok).unwrap_or_else(|err| panic!("{ok}: {err}"));
        }
    }

    #[test]
    fn unsupported_syntax_is_rejected() {
        for bad in [
            "",
            "@reboot",
            "@every 5m",
            "* * * *",
            "* * * * * *",
            "60 * * * *",
            "* 24 * * *",
            "* * 0 * *",
            "* * * 13 *",
            "* * * * 8",
            "*/0 * * * *",
            "5/10 * * * *",
            "0 0 * JAN *",
            "0 0 * * MON",
            "0 0 L * *",
            "0 0 * * 1#2",
            "5-1 * * * *",
        ] {
            assert!(Schedule::parse(bad).is_err(), "{bad:?} must be rejected");
        }
    }

    #[test]
    fn latest_and_next_instants() {
        let now = ms(datetime!(2026-12-05 12:34:56 UTC));
        let hourly = Schedule::parse("@hourly").unwrap();
        assert_eq!(
            hourly.latest_in(0, now),
            Some(ms(datetime!(2026-12-05 12:00:00 UTC)))
        );
        assert_eq!(
            hourly.next_after(now),
            Some(ms(datetime!(2026-12-05 13:00:00 UTC)))
        );
        let daily = Schedule::parse("@daily").unwrap();
        assert_eq!(
            daily.latest_in(0, now),
            Some(ms(datetime!(2026-12-05 00:00:00 UTC)))
        );
        assert_eq!(
            daily.next_after(now),
            Some(ms(datetime!(2026-12-06 00:00:00 UTC)))
        );
        // 2026-12-05 is a Saturday; the last Sunday is 2026-11-29.
        let weekly = Schedule::parse("@weekly").unwrap();
        assert_eq!(
            weekly.latest_in(0, now),
            Some(ms(datetime!(2026-11-29 00:00:00 UTC)))
        );
        assert_eq!(
            weekly.next_after(now),
            Some(ms(datetime!(2026-12-06 00:00:00 UTC)))
        );
        let quarter = Schedule::parse("*/15 * * * *").unwrap();
        assert_eq!(
            quarter.latest_in(0, now),
            Some(ms(datetime!(2026-12-05 12:30:00 UTC)))
        );
    }

    #[test]
    fn due_and_not_due() {
        let daily = Schedule::parse("@daily").unwrap();
        let anchor = ms(datetime!(2026-12-05 00:00:30 UTC));
        assert!(!daily.is_due(anchor, ms(datetime!(2026-12-05 23:59:59 UTC))));
        assert!(!daily.is_due(anchor, anchor));
        assert!(daily.is_due(anchor, ms(datetime!(2026-12-06 00:00:00 UTC))));
        // The instant exactly at the anchor is already consumed.
        let on_boundary = ms(datetime!(2026-12-06 00:00:00 UTC));
        assert!(!daily.is_due(on_boundary, on_boundary + 3_600_000));
    }

    #[test]
    fn many_missed_windows_are_one_instant() {
        let hourly = Schedule::parse("@hourly").unwrap();
        let anchor = ms(datetime!(2026-12-01 03:10:00 UTC));
        let now = ms(datetime!(2026-12-05 12:34:56 UTC));
        assert_eq!(
            hourly.latest_in(anchor, now),
            Some(ms(datetime!(2026-12-05 12:00:00 UTC)))
        );
        // After a catch-up run starts at `now`, nothing is due until next hour.
        assert!(!hourly.is_due(now, now + 20 * 60_000));
        assert!(hourly.is_due(now, ms(datetime!(2026-12-05 13:00:00 UTC))));
    }

    #[test]
    fn day_of_month_and_weekday_or_rule() {
        // Fires on the 1st and on every Monday.
        let schedule = Schedule::parse("0 0 1 * 1").unwrap();
        // 2026-12-01 is a Tuesday (dom hit), 2026-12-07 a Monday (dow hit).
        assert_eq!(
            schedule.next_after(ms(datetime!(2026-11-30 00:00:00 UTC))),
            Some(ms(datetime!(2026-12-01 00:00:00 UTC)))
        );
        assert_eq!(
            schedule.next_after(ms(datetime!(2026-12-01 00:00:00 UTC))),
            Some(ms(datetime!(2026-12-07 00:00:00 UTC)))
        );
    }

    #[test]
    fn leap_day_schedule_is_found_across_years() {
        let schedule = Schedule::parse("0 0 29 2 *").unwrap();
        assert_eq!(
            schedule.next_after(ms(datetime!(2026-12-05 00:00:00 UTC))),
            Some(ms(datetime!(2028-02-29 00:00:00 UTC)))
        );
    }

    #[test]
    fn weekday_seven_is_sunday() {
        let seven = Schedule::parse("0 0 * * 7").unwrap();
        let zero = Schedule::parse("0 0 * * 0").unwrap();
        assert_eq!(seven, zero);
    }
}
