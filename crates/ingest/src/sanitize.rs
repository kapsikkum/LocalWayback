//! Filename sanitisation.
//!
//! Names are stored as metadata only. No path in this system is derived from a
//! user-supplied filename: upload temp paths use the upload ULID and blob paths
//! use the content hash.

pub const MAX_DISPLAY_CHARS: usize = 255;
pub const MAX_RAW_CHARS: usize = 8192;

#[derive(Debug, Clone)]
pub struct SanitizedFilename {
    /// Safe display name: no separators, no control characters, bounded length.
    pub display: String,
    /// Bounded original, for provenance/audit. Metadata only.
    pub raw: String,
    pub original_chars: usize,
    pub removed_separators: bool,
}

pub fn sanitize_filename(input: &str) -> SanitizedFilename {
    let original_chars = input.chars().count();
    let raw = truncate(input, MAX_RAW_CHARS);

    // Keep only the final component, regardless of separator style.
    let last = input.rsplit(['/', '\\']).next().unwrap_or(input);
    let removed_separators = last.len() != input.len();

    let cleaned: String = last
        .chars()
        .map(|c| if c.is_control() { '_' } else { c })
        .take(MAX_DISPLAY_CHARS)
        .collect();
    let trimmed = cleaned.trim().trim_matches('.').trim();
    let display = if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        "upload.bin".to_string()
    } else {
        trimmed.to_string()
    };

    SanitizedFilename {
        display,
        raw,
        original_chars,
        removed_separators,
    }
}

fn truncate(input: &str, max_chars: usize) -> String {
    input.chars().take(max_chars).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn traversal_is_flattened() {
        let name = sanitize_filename("../../etc/passwd");
        assert_eq!(name.display, "passwd");
        assert!(!name.display.contains('/'));
        assert!(!name.display.contains(".."));
        assert!(name.removed_separators);
    }

    #[test]
    fn nul_and_controls_become_underscores() {
        let name = sanitize_filename("a\0b\nc.txt");
        assert_eq!(name.display, "a_b_c.txt");
        assert!(!name.display.contains('\0'));
    }

    #[test]
    fn long_names_are_bounded() {
        let name = sanitize_filename(&"x".repeat(10_000));
        assert_eq!(name.display.chars().count(), MAX_DISPLAY_CHARS);
        assert_eq!(name.raw.chars().count(), MAX_RAW_CHARS);
        assert_eq!(name.original_chars, 10_000);
    }

    #[test]
    fn empty_and_dot_names_get_a_default() {
        assert_eq!(sanitize_filename("").display, "upload.bin");
        assert_eq!(sanitize_filename("...").display, "upload.bin");
        assert_eq!(sanitize_filename("/").display, "upload.bin");
    }
}
