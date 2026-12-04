//! Audio waveform and metadata through the optional ffmpeg sidecar.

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

use super::media;
use super::util::{mime_starts_with, new_record};

pub(crate) struct AudioPreviewer {
    config: Arc<PreviewConfig>,
}

impl AudioPreviewer {
    pub(crate) fn new(config: Arc<PreviewConfig>) -> Self {
        Self { config }
    }
}

#[async_trait]
impl Previewer for AudioPreviewer {
    fn id(&self) -> &'static str {
        "audio"
    }

    fn supports(&self, req: &PreviewRequest<'_>) -> bool {
        if media::ffmpeg(&self.config).is_none() {
            return false;
        }
        req.media_kind == "audio"
            || mime_starts_with(req.mime, "audio/")
            || (req.mime == "application/octet-stream"
                && req.filename.is_some_and(|name| {
                    Path::new(name)
                        .extension()
                        .and_then(|ext| ext.to_str())
                        .is_some_and(|ext| {
                            matches!(
                                ext.to_ascii_lowercase().as_str(),
                                "mp3"
                                    | "flac"
                                    | "ogg"
                                    | "oga"
                                    | "opus"
                                    | "wav"
                                    | "m4a"
                                    | "aac"
                                    | "wma"
                                    | "aiff"
                                    | "aif"
                            )
                        })
                }))
    }

    fn kinds(&self) -> &'static [Kind] {
        &[Kind::AudioWaveform]
    }

    async fn render(&self, input: StagedInput) -> Result<Vec<DerivativeRecord>> {
        let ffmpeg = media::ffmpeg(&self.config)
            .ok_or_else(|| PreviewError::ToolMissing("ffmpeg".into()))?
            .to_path_buf();
        let probe = media::probe(&ffmpeg, input.path(), self.config.timeouts.render).await?;

        let out = input.work_dir().join("waveform.png");
        let spec = SidecarSpec {
            program: ffmpeg.clone(),
            args: vec![
                OsString::from("-hide_banner"),
                OsString::from("-nostdin"),
                OsString::from("-loglevel"),
                OsString::from("error"),
                OsString::from("-i"),
                input.path().as_os_str().to_os_string(),
                OsString::from("-filter_complex"),
                OsString::from("[0:a]showwavespic=s=800x120:colors=0x4a90d9[v]"),
                OsString::from("-map"),
                OsString::from("[v]"),
                OsString::from("-frames:v"),
                OsString::from("1"),
                OsString::from("-threads"),
                OsString::from("1"),
                OsString::from("-y"),
                out.as_os_str().to_os_string(),
            ],
            timeout: self.config.timeouts.render,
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
        let stat = std::fs::metadata(&out).map_err(|err| {
            PreviewError::Image(format!("waveform was not written by ffmpeg: {err}"))
        })?;
        if !stat.is_file() || stat.len() == 0 {
            return Err(PreviewError::Image(
                "waveform was not written by ffmpeg".into(),
            ));
        }
        let (width, height) = image::image_dimensions(&out)
            .map_err(|err| PreviewError::Image(format!("waveform is unreadable: {err}")))?;

        let meta = json!({
            "previewer": "audio",
            "duration_secs": probe.duration_secs,
            "audio_codec": probe.audio_codec,
            "sample_rate": probe.sample_rate,
            "channels": probe.channels,
            "container": probe.format_name,
            "waveform": {"width": width, "height": height},
            // Tags are intentionally skipped: a full tag parser is not worth
            // the dependency, and the waveform is the primary preview.
            "tags": null,
            "tags_source": "not_extracted",
        });
        let mut record = new_record(Kind::AudioWaveform, out, "image/png", meta);
        record.width = Some(width);
        record.height = Some(height);
        Ok(vec![record])
    }
}
