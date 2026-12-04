//! Configuration for the preview engine.

use std::path::{Path, PathBuf};
use std::time::Duration;

/// Limits applied while reading archive central directories / tar headers.
///
/// These are hard guards against decompression bombs. They apply per render and
/// are deliberately conservative; the server may raise them, but doing so is a
/// deliberate risk decision.
#[derive(Debug, Clone)]
pub struct ArchiveLimits {
    /// Maximum number of entries inspected in one archive.
    pub max_entries: usize,
    /// Maximum sum of declared uncompressed entry sizes (4 GiB by default).
    pub max_total_uncompressed: u64,
    /// Maximum uncompressed:compressed ratio for one entry / the archive.
    pub max_ratio: u64,
    /// Maximum number of path components in an entry name.
    pub max_path_depth: usize,
    /// Maximum number of rejected entries recorded in the derivative metadata.
    pub max_reported_rejections: usize,
}

impl Default for ArchiveLimits {
    fn default() -> Self {
        Self {
            max_entries: 50_000,
            max_total_uncompressed: 4 * 1024 * 1024 * 1024,
            max_ratio: 100,
            max_path_depth: 16,
            max_reported_rejections: 200,
        }
    }
}

/// Per-render wall-clock budgets. A render that exceeds its budget is cancelled
/// and any sidecar process group is killed.
#[derive(Debug, Clone)]
pub struct Timeouts {
    /// Default for pure-Rust previewers and short sidecar work.
    pub render: Duration,
    /// Video poster extraction (seeking and decoding a frame).
    pub video_poster: Duration,
    /// PDF rasterisation / text extraction.
    pub pdf: Duration,
    /// How long a request may wait for a concurrency slot.
    pub queue: Duration,
    /// Grace period after killing a sidecar before giving up on `wait`.
    pub kill_grace: Duration,
}

impl Default for Timeouts {
    fn default() -> Self {
        Self {
            render: Duration::from_secs(10),
            video_poster: Duration::from_secs(120),
            pdf: Duration::from_secs(30),
            queue: Duration::from_secs(60),
            kill_grace: Duration::from_secs(2),
        }
    }
}

/// Absolute paths to optional external tools. `None` means the tool is not
/// configured and the corresponding previewer advertises no support, so the
/// fallback previewer handles the item.
#[derive(Debug, Clone, Default)]
pub struct ToolPaths {
    pub ffmpeg: Option<PathBuf>,
    pub pdftotext: Option<PathBuf>,
    pub pdftoppm: Option<PathBuf>,
    /// Reserved for an OCR previewer; not used yet.
    pub tesseract: Option<PathBuf>,
}

impl ToolPaths {
    /// Build tool paths from the current `PATH`.
    ///
    /// The returned paths are absolute. This is a convenience for startup
    /// configuration; production config should still pin explicit paths.
    pub fn discover() -> Self {
        Self {
            ffmpeg: find_in_path("ffmpeg"),
            pdftotext: find_in_path("pdftotext"),
            pdftoppm: find_in_path("pdftoppm"),
            tesseract: find_in_path("tesseract"),
        }
    }
}

/// Locate an executable on `PATH`, returning an absolute path.
pub fn find_in_path(name: &str) -> Option<PathBuf> {
    if name.contains(std::path::MAIN_SEPARATOR) {
        let p = PathBuf::from(name);
        return p.is_absolute().then_some(p);
    }
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        let candidate = if dir.is_absolute() {
            dir.join(name)
        } else {
            match std::env::current_dir() {
                Ok(cwd) => cwd.join(&dir).join(name),
                Err(_) => continue,
            }
        };
        if candidate.is_file() {
            return std::fs::canonicalize(&candidate).ok().or(Some(candidate));
        }
    }
    None
}

/// Engine configuration.
#[derive(Debug, Clone)]
pub struct PreviewConfig {
    /// Root of the derivative cache. Everything the engine writes lives below
    /// this directory.
    pub derived_dir: PathBuf,
    /// Soft limit for the derivative cache, in bytes. LRU eviction runs after
    /// every successful commit.
    pub cache_bytes: u64,
    /// Reject blobs larger than this before spooling.
    pub max_input_bytes: u64,
    /// Reject images whose declared pixel count exceeds this (decompression
    /// bomb guard). 64 megapixels by default.
    pub max_image_pixels: u64,
    pub timeouts: Timeouts,
    pub tools: ToolPaths,
    /// Maximum concurrent renders. Bounded by a semaphore inside the service.
    pub concurrency: usize,
    /// Display/extraction cap for text previews (1 MiB by default).
    pub text_limit_bytes: usize,
    pub archive: ArchiveLimits,
}

impl PreviewConfig {
    /// Construct a config with conservative defaults.
    pub fn new(derived_dir: impl Into<PathBuf>) -> Self {
        Self {
            derived_dir: derived_dir.into(),
            cache_bytes: 2 * 1024 * 1024 * 1024,
            max_input_bytes: 2 * 1024 * 1024 * 1024,
            max_image_pixels: 64_000_000,
            timeouts: Timeouts::default(),
            tools: ToolPaths::default(),
            concurrency: 2,
            text_limit_bytes: 1024 * 1024,
            archive: ArchiveLimits::default(),
        }
    }

    /// Wall-clock budget for a previewer id.
    pub fn timeout_for(&self, previewer_id: &str) -> Duration {
        match previewer_id {
            "video" => self.timeouts.video_poster,
            "pdf" => self.timeouts.pdf,
            _ => self.timeouts.render,
        }
    }

    /// Validate invariants that would otherwise corrupt the cache or weaken
    /// guards. Called once by [`crate::PreviewService::new`].
    pub fn validate(&self) -> Result<(), String> {
        if self.derived_dir.as_os_str().is_empty() {
            return Err("derived_dir must not be empty".into());
        }
        if self.cache_bytes == 0 {
            return Err("cache_bytes must be greater than zero".into());
        }
        if self.max_input_bytes == 0 {
            return Err("max_input_bytes must be greater than zero".into());
        }
        if self.max_image_pixels == 0 {
            return Err("max_image_pixels must be greater than zero".into());
        }
        if self.concurrency == 0 {
            return Err("concurrency must be greater than zero".into());
        }
        if self.text_limit_bytes == 0 {
            return Err("text_limit_bytes must be greater than zero".into());
        }
        if self.archive.max_entries == 0 {
            return Err("archive.max_entries must be greater than zero".into());
        }
        if self.archive.max_ratio == 0 {
            return Err("archive.max_ratio must be greater than zero".into());
        }
        if self.archive.max_path_depth == 0 {
            return Err("archive.max_path_depth must be greater than zero".into());
        }
        for (name, path) in [
            ("ffmpeg", &self.tools.ffmpeg),
            ("pdftotext", &self.tools.pdftotext),
            ("pdftoppm", &self.tools.pdftoppm),
            ("tesseract", &self.tools.tesseract),
        ] {
            if let Some(path) = path
                && !path.is_absolute()
            {
                return Err(format!("tool `{name}` path must be absolute: {path:?}"));
            }
        }
        Ok(())
    }

    /// True when a configured tool path exists and points at a file.
    pub(crate) fn tool<'a>(&self, path: Option<&'a Path>) -> Option<&'a Path> {
        path.filter(|p| p.is_absolute() && p.is_file())
    }
}
