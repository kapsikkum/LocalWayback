//! Build the preview engine from validated application config.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use localwayback_core::config::PreviewSettings;
use localwayback_preview::{PreviewConfig, PreviewService, Timeouts, ToolPaths};

/// Construct the preview service, or `None` when previews are disabled.
///
/// Relative `derived_dir` values are resolved under `data_dir`. Tool paths from
/// config win; anything unset is discovered on `PATH`.
pub fn build_preview_service(
    settings: &PreviewSettings,
    data_dir: &Path,
) -> std::result::Result<Option<Arc<PreviewService>>, String> {
    if !settings.enabled {
        tracing::info!("preview engine disabled by config");
        return Ok(None);
    }

    let derived: PathBuf = match &settings.derived_dir {
        Some(path) if path.is_absolute() => path.clone(),
        Some(path) => data_dir.join(path),
        None => data_dir.join("derived"),
    };

    let discovered = ToolPaths::discover();
    let tools = ToolPaths {
        ffmpeg: settings.tools.ffmpeg.clone().or(discovered.ffmpeg),
        pdftoppm: settings.tools.pdftoppm.clone().or(discovered.pdftoppm),
        pdftotext: settings.tools.pdftotext.clone().or(discovered.pdftotext),
        tesseract: settings.tools.tesseract.clone().or(discovered.tesseract),
    };

    let mut config = PreviewConfig::new(derived);
    config.cache_bytes = settings.cache_bytes;
    config.max_input_bytes = settings.max_input_bytes;
    config.max_image_pixels = settings.max_image_pixels;
    config.concurrency = settings.concurrency;
    config.text_limit_bytes = settings.text_limit_bytes;
    config.timeouts = Timeouts {
        render: std::time::Duration::from_secs(settings.timeouts.render_secs),
        video_poster: std::time::Duration::from_secs(settings.timeouts.video_poster_secs),
        pdf: std::time::Duration::from_secs(settings.timeouts.pdf_secs),
        queue: std::time::Duration::from_secs(settings.timeouts.queue_secs),
        kill_grace: std::time::Duration::from_secs(settings.timeouts.kill_grace_secs),
    };
    tracing::info!(
        derived_dir = %config.derived_dir.display(),
        ffmpeg = tools.ffmpeg.is_some(),
        pdftoppm = tools.pdftoppm.is_some(),
        pdftotext = tools.pdftotext.is_some(),
        "preview engine enabled"
    );
    config.tools = tools;

    PreviewService::new(config)
        .map(Arc::new)
        .map(Some)
        .map_err(|err| err.to_string())
}
