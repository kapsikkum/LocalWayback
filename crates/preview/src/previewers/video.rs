//! Video poster frames through the optional ffmpeg sidecar.

use std::ffi::OsString;
use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::json;

use crate::config::PreviewConfig;
use crate::error::{PreviewError, Result};
use crate::input::StagedInput;
use crate::kind::Kind;
use crate::service::{DerivativeRecord, PreviewRequest, Previewer};
use crate::sidecar::{self, SidecarSpec};

use super::media::{self, MediaProbe};
use super::util::{mime_starts_with, new_record};

pub(crate) struct VideoPreviewer {
    config: Arc<PreviewConfig>,
}

impl VideoPreviewer {
    pub(crate) fn new(config: Arc<PreviewConfig>) -> Self {
        Self { config }
    }
}

#[async_trait]
impl Previewer for VideoPreviewer {
    fn id(&self) -> &'static str {
        "video"
    }

    fn supports(&self, req: &PreviewRequest<'_>) -> bool {
        if media::ffmpeg(&self.config).is_none() {
            return false;
        }
        req.media_kind == "video"
            || mime_starts_with(req.mime, "video/")
            || (req.mime == "application/octet-stream"
                && req.filename.is_some_and(|name| {
                    Path::new(name)
                        .extension()
                        .and_then(|ext| ext.to_str())
                        .is_some_and(|ext| {
                            matches!(
                                ext.to_ascii_lowercase().as_str(),
                                "mp4" | "m4v" | "mov" | "mkv" | "webm" | "avi" | "ogv" | "flv"
                            )
                        })
                }))
    }

    fn kinds(&self) -> &'static [Kind] {
        &[Kind::VideoPoster]
    }

    async fn render(&self, input: StagedInput) -> Result<Vec<DerivativeRecord>> {
        let ffmpeg = media::ffmpeg(&self.config)
            .ok_or_else(|| PreviewError::ToolMissing("ffmpeg".into()))?
            .to_path_buf();
        let probe_timeout = self.config.timeouts.render;
        let poster_timeout = self.config.timeouts.video_poster;
        let probe = media::probe(&ffmpeg, input.path(), probe_timeout).await?;

        let duration = probe.duration_secs.unwrap_or(0.0);
        let mut seek = if duration > 0.0 && duration < 1.0 {
            0.0
        } else if duration >= 10.0 {
            (duration * 0.1).min(300.0)
        } else {
            1.0
        };

        let out = input.work_dir().join("poster.jpg");
        match extract_poster(&ffmpeg, input.path(), &out, seek, poster_timeout).await {
            Ok(()) => {}
            Err(_) if seek > 0.0 => {
                seek = 0.0;
                extract_poster(&ffmpeg, input.path(), &out, seek, poster_timeout).await?;
            }
            Err(err) => return Err(err),
        }

        let (width, height) = image::image_dimensions(&out)
            .map_err(|err| PreviewError::Image(format!("poster is unreadable: {err}")))?;
        if width == 0 || height == 0 {
            return Err(PreviewError::Image("poster has zero dimensions".into()));
        }

        let meta = poster_meta(&probe, seek, width, height);
        let mut record = new_record(Kind::VideoPoster, out, "image/jpeg", meta);
        record.width = Some(width);
        record.height = Some(height);
        Ok(vec![record])
    }
}

async fn extract_poster(
    ffmpeg: &Path,
    input: &Path,
    output: &Path,
    seek: f64,
    timeout: std::time::Duration,
) -> Result<()> {
    let spec = SidecarSpec {
        program: ffmpeg.to_path_buf(),
        args: vec![
            OsString::from("-hide_banner"),
            OsString::from("-nostdin"),
            OsString::from("-loglevel"),
            OsString::from("error"),
            OsString::from("-ss"),
            OsString::from(format!("{seek:.3}")),
            OsString::from("-i"),
            input.as_os_str().to_os_string(),
            OsString::from("-map"),
            OsString::from("0:v:0"),
            OsString::from("-frames:v"),
            OsString::from("1"),
            OsString::from("-vf"),
            // No shell: this is one argument. Quotes are understood by the
            // ffmpeg filter parser.
            OsString::from(
                "scale='min(1024,iw)':'min(1024,ih)':force_original_aspect_ratio=decrease",
            ),
            OsString::from("-q:v"),
            OsString::from("3"),
            OsString::from("-threads"),
            OsString::from("1"),
            OsString::from("-f"),
            OsString::from("image2"),
            OsString::from("-y"),
            output.as_os_str().to_os_string(),
        ],
        timeout,
        stdout_cap: 64 * 1024,
        stderr_cap: 256 * 1024,
    };
    let result = sidecar::run(&spec).await?;
    if !result.success {
        return Err(PreviewError::ToolFailed {
            tool: ffmpeg.display().to_string(),
            code: result.code,
            stderr: result.stderr_text(),
        });
    }
    let stat = std::fs::metadata(output)
        .map_err(|err| PreviewError::Image(format!("poster was not written by ffmpeg: {err}")))?;
    if !stat.is_file() || stat.len() == 0 {
        return Err(PreviewError::Image(
            "poster was not written by ffmpeg".into(),
        ));
    }
    Ok(())
}

fn poster_meta(probe: &MediaProbe, seek: f64, width: u32, height: u32) -> serde_json::Value {
    json!({
        "previewer": "video",
        "duration_secs": probe.duration_secs,
        "seek_secs": seek,
        "width": probe.width.unwrap_or(width),
        "height": probe.height.unwrap_or(height),
        "video_codec": probe.video_codec,
        "audio_codec": probe.audio_codec,
        "container": probe.format_name,
        "poster_width": width,
        "poster_height": height,
        "tags": null,
        "tags_source": "not_extracted",
    })
}
