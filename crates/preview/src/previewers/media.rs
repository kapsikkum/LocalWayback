//! Shared ffmpeg probing for video and audio.

use std::ffi::OsString;
use std::path::Path;
use std::time::Duration;

use crate::config::PreviewConfig;
use crate::error::{PreviewError, Result};
use crate::sidecar::{self, SidecarSpec};

#[derive(Debug, Default, Clone)]
pub(crate) struct MediaProbe {
    pub duration_secs: Option<f64>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub video_codec: Option<String>,
    pub audio_codec: Option<String>,
    pub sample_rate: Option<u32>,
    pub channels: Option<String>,
    pub format_name: Option<String>,
}

pub(crate) fn ffmpeg(config: &PreviewConfig) -> Option<&Path> {
    config.tool(config.tools.ffmpeg.as_deref())
}

/// Probe with `ffmpeg -i` and `-t 0`, which prints metadata without decoding
/// the whole stream. Parsing is deliberately forgiving: if the file is odd but
/// the poster command works, we still return a preview.
pub(crate) async fn probe(ffmpeg: &Path, input: &Path, timeout: Duration) -> Result<MediaProbe> {
    let spec = SidecarSpec {
        program: ffmpeg.to_path_buf(),
        args: vec![
            OsString::from("-hide_banner"),
            OsString::from("-nostdin"),
            OsString::from("-loglevel"),
            OsString::from("info"),
            OsString::from("-i"),
            input.as_os_str().to_os_string(),
            OsString::from("-t"),
            OsString::from("0"),
            OsString::from("-f"),
            OsString::from("null"),
            OsString::from("-"),
        ],
        timeout,
        stdout_cap: 64 * 1024,
        stderr_cap: 512 * 1024,
    };
    let output = sidecar::run(&spec).await?;
    let text = String::from_utf8_lossy(&output.stderr);
    let probe = parse_probe(&text);

    if !output.success
        && probe.duration_secs.is_none()
        && probe.width.is_none()
        && probe.audio_codec.is_none()
    {
        return Err(PreviewError::ToolFailed {
            tool: ffmpeg.display().to_string(),
            code: output.code,
            stderr: output.stderr_text(),
        });
    }
    Ok(probe)
}

fn parse_probe(text: &str) -> MediaProbe {
    let mut probe = MediaProbe::default();
    for line in text.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("Duration:") {
            let value = rest.split(',').next().unwrap_or("").trim();
            probe.duration_secs = parse_duration(value);
        }
        if let Some(idx) = line.find("Video:") {
            let rest = line[idx + "Video:".len()..].trim();
            probe.video_codec = rest
                .split([' ', ',', '('])
                .next()
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string());
            if let Some((w, h)) = find_dimensions(rest) {
                probe.width = Some(w);
                probe.height = Some(h);
            }
        }
        if let Some(idx) = line.find("Audio:") {
            let rest = line[idx + "Audio:".len()..].trim();
            probe.audio_codec = rest
                .split([' ', ',', '('])
                .next()
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string());
            let words: Vec<&str> = rest
                .split(|c: char| c == ',' || c.is_whitespace())
                .filter(|word| !word.is_empty())
                .collect();
            for pair in words.windows(2) {
                if pair[1] == "Hz"
                    && let Ok(rate) = pair[0].parse::<u32>()
                {
                    probe.sample_rate = Some(rate);
                }
            }
            for word in &words {
                if matches!(*word, "mono" | "stereo" | "quad" | "5.1" | "7.1") {
                    probe.channels = Some((*word).to_string());
                }
            }
        }
        if let Some(idx) = line.find("Input #0,") {
            let rest = line[idx + "Input #0,".len()..].trim();
            probe.format_name = rest
                .split(',')
                .next()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
        }
    }
    probe
}

fn parse_duration(value: &str) -> Option<f64> {
    let mut parts = value.split(':');
    let hours: f64 = parts.next()?.parse().ok()?;
    let minutes: f64 = parts.next()?.parse().ok()?;
    let seconds: f64 = parts.next()?.parse().ok()?;
    if !hours.is_finite() || !minutes.is_finite() || !seconds.is_finite() {
        return None;
    }
    Some(hours * 3600.0 + minutes * 60.0 + seconds)
}

fn find_dimensions(text: &str) -> Option<(u32, u32)> {
    for token in text.split([',', ' ', '[']) {
        let token = token.trim();
        let Some((left, right)) = token.split_once('x') else {
            continue;
        };
        if !(2..=5).contains(&left.len()) || !(2..=5).contains(&right.len()) {
            continue;
        }
        if left.bytes().all(|b| b.is_ascii_digit()) && right.bytes().all(|b| b.is_ascii_digit()) {
            let Ok(w) = left.parse::<u32>() else {
                continue;
            };
            let Ok(h) = right.parse::<u32>() else {
                continue;
            };
            if w > 0 && h > 0 && w <= 100_000 && h <= 100_000 {
                return Some((w, h));
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ffmpeg_banner() {
        let text = "\
Input #0, mov,mp4,m4a,3gp,3g2,mj2, from 'clip.mp4':
  Duration: 00:01:02.50, start: 0.000000, bitrate: 1200 kb/s
    Stream #0:0(und): Video: h264 (High), yuv420p, 1920x1080 [SAR 1:1 DAR 16:9], 30 fps
    Stream #0:1(und): Audio: aac (LC), 44100 Hz, stereo, fltp, 128 kb/s
";
        let probe = parse_probe(text);
        assert_eq!(probe.duration_secs, Some(62.5));
        assert_eq!(probe.width, Some(1920));
        assert_eq!(probe.height, Some(1080));
        assert_eq!(probe.video_codec.as_deref(), Some("h264"));
        assert_eq!(probe.audio_codec.as_deref(), Some("aac"));
        assert_eq!(probe.sample_rate, Some(44100));
        assert_eq!(probe.channels.as_deref(), Some("stereo"));
    }

    #[test]
    fn rejects_codec_hex_as_dimensions() {
        assert_eq!(find_dimensions("h264 (High), 0x31637661"), None);
        assert_eq!(find_dimensions("yuv420p, 640x360"), Some((640, 360)));
    }
}
