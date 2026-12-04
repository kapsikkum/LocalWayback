//! Optional local-time crawl window (§8.5.3).
//!
//! Windows are local time on purpose: an operator says "02:00–06:00" meaning
//! their own night, not UTC. The comparison is minutes after midnight; a window
//! that crosses midnight (`23:00-03:00`) has `end < start`.

/// Is `minutes` inside `(start, end)`? `None` means always open.
pub fn in_window(window: Option<(u16, u16)>, minutes: u16) -> bool {
    let Some((start, end)) = window else {
        return true;
    };
    if start == end {
        return true;
    }
    if start < end {
        (start..end).contains(&minutes)
    } else {
        minutes >= start || minutes < end
    }
}

/// Current local time as minutes after midnight.
#[cfg(unix)]
pub fn local_minutes() -> u16 {
    let seconds = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0);
    let now = seconds as libc::time_t;
    let mut local: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: `local` is a valid writable `tm`; `localtime_r` does not retain
    // the pointer after it returns.
    let result = unsafe { libc::localtime_r(&now, &mut local) };
    if result.is_null() {
        return 0;
    }
    (u16::try_from(local.tm_hour).unwrap_or(0) * 60) + u16::try_from(local.tm_min).unwrap_or(0)
}

#[cfg(not(unix))]
pub fn local_minutes() -> u16 {
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_table() {
        assert!(in_window(None, 725));
        assert!(in_window(Some((120, 360)), 180));
        assert!(!in_window(Some((120, 360)), 60));
        assert!(!in_window(Some((120, 360)), 360));
        // Overnight window.
        assert!(in_window(Some((1380, 180)), 1_439));
        assert!(in_window(Some((1380, 180)), 60));
        assert!(!in_window(Some((1380, 180)), 600));
        // Degenerate window means open all day.
        assert!(in_window(Some((100, 100)), 300));
    }
}
