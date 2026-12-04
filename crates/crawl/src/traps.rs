//! URL trap detection (§8.5.6).
//!
//! Traps are counted and dropped before enqueue, never "fetched once to see".
//! The checks are cheap and deterministic so a frontier decision has no I/O.

use crate::canonical::Canonical;

pub const MAX_URL_LEN: usize = 2_048;
pub const MAX_PATH_SEGMENTS: usize = 40;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrapKind {
    TooLong,
    RepeatedSegment,
    TooDeep,
    CalendarSequence,
}

impl TrapKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            TrapKind::TooLong => "url_too_long",
            TrapKind::RepeatedSegment => "repeated_segment",
            TrapKind::TooDeep => "too_deep",
            TrapKind::CalendarSequence => "calendar_sequence",
        }
    }
}

/// Detect an unbounded-URL trap. `depth` is the depth of the URL being
/// considered; `max_depth` comes from the seed scope.
pub fn detect(url: &Canonical, depth: u32, max_depth: u32) -> Option<TrapKind> {
    if url.url.len() > MAX_URL_LEN {
        return Some(TrapKind::TooLong);
    }
    let path = url
        .path_and_query
        .split('?')
        .next()
        .unwrap_or(&url.path_and_query);
    let segments: Vec<&str> = path.split('/').filter(|part| !part.is_empty()).collect();
    if segments.len() > MAX_PATH_SEGMENTS {
        return Some(TrapKind::TooDeep);
    }
    if depth > max_depth {
        return Some(TrapKind::TooDeep);
    }

    // `/a/a/a` (three consecutive identical segments) or one segment repeated
    // four or more times anywhere in the path.
    let mut run = 1usize;
    for pair in segments.windows(2) {
        if pair[0].eq_ignore_ascii_case(pair[1]) && !pair[0].is_empty() {
            run += 1;
            if run >= 3 {
                return Some(TrapKind::RepeatedSegment);
            }
        } else {
            run = 1;
        }
    }
    for (index, segment) in segments.iter().enumerate() {
        if segment.is_empty() {
            continue;
        }
        let count = segments
            .iter()
            .filter(|other| other.eq_ignore_ascii_case(segment))
            .count();
        if count >= 4 && count > index {
            return Some(TrapKind::RepeatedSegment);
        }
    }

    // Calendar/permalink helpers: three or more date-like segments in a row.
    let date_like = |segment: &str| {
        segment.len() == 4 && segment.chars().all(|ch| ch.is_ascii_digit())
            || (segment.len() == 2 && segment.chars().all(|ch| ch.is_ascii_digit()))
    };
    let mut dates = 0usize;
    for segment in &segments {
        if date_like(segment) {
            dates += 1;
            if dates >= 3 {
                return Some(TrapKind::CalendarSequence);
            }
        } else {
            dates = 0;
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::canonical::Canonicalizer;

    fn canon(input: &str) -> Canonical {
        Canonicalizer::default()
            .canonicalize(input)
            .expect("canonical")
    }

    #[test]
    fn trap_detection_table() {
        let cases = [
            ("https://example.org/a", 1, None),
            (
                "https://example.org/a/a/a/a",
                1,
                Some(TrapKind::RepeatedSegment),
            ),
            (
                "https://example.org/x/y/x/y/x/y/x/y",
                1,
                Some(TrapKind::RepeatedSegment),
            ),
            (
                "https://example.org/calendar/2024/01/02/03",
                1,
                Some(TrapKind::CalendarSequence),
            ),
            ("https://example.org/deep", 9, Some(TrapKind::TooDeep)),
        ];
        for (url, depth, expected) in cases {
            assert_eq!(detect(&canon(url), depth, 6), expected, "{url}");
        }

        let long = format!("https://example.org/{}", "a".repeat(MAX_URL_LEN));
        assert_eq!(detect(&canon(&long), 0, 6), Some(TrapKind::TooLong));
    }

    #[test]
    fn legitimately_repeated_short_segments_are_not_traps() {
        // Common CMS paths repeat `index` twice; that is not an infinite trap.
        assert_eq!(
            detect(&canon("https://example.org/index/index"), 1, 6),
            None
        );
    }
}
