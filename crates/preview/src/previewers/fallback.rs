//! Last-resort preview: metadata plus a hex/printable peek.

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::json;
use tokio::io::AsyncReadExt;

use crate::config::PreviewConfig;
use crate::error::{PreviewError, Result};
use crate::input::StagedInput;
use crate::kind::Kind;
use crate::service::{DerivativeRecord, PreviewRequest, Previewer};

use super::util::{new_record, write_text};

const PEEK_BYTES: usize = 4096;

pub(crate) struct FallbackPreviewer {
    #[allow(dead_code)]
    config: Arc<PreviewConfig>,
}

impl FallbackPreviewer {
    pub(crate) fn new(config: Arc<PreviewConfig>) -> Self {
        Self { config }
    }
}

#[async_trait]
impl Previewer for FallbackPreviewer {
    fn id(&self) -> &'static str {
        "fallback"
    }

    fn supports(&self, _req: &PreviewRequest<'_>) -> bool {
        true
    }

    fn kinds(&self) -> &'static [Kind] {
        &[Kind::FallbackPeek]
    }

    async fn render(&self, input: StagedInput) -> Result<Vec<DerivativeRecord>> {
        let mut peek = Vec::with_capacity(PEEK_BYTES);
        let file = tokio::fs::File::open(input.path()).await?;
        file.take(PEEK_BYTES as u64).read_to_end(&mut peek).await?;

        let work_dir = input.work_dir().to_path_buf();
        let size = input.size();
        let mime = input.mime().to_string();
        let media_kind = input.media_kind().to_string();
        let filename = input.filename().unwrap_or("-").to_string();
        let peek_len = peek.len();
        // Hex dumping and printable masking are CPU-bound.
        let text = tokio::task::spawn_blocking(move || {
            format!(
                "size: {size}\nmime: {mime}\nkind: {media_kind}\nfilename: {filename}\n\nHEX:\n{}\n\nPRINTABLE:\n{}",
                hex_dump(&peek),
                printable(&peek),
            )
        })
        .await
        .map_err(|err| PreviewError::Internal(format!("fallback worker panicked: {err}")))?;

        let out = write_text(&work_dir, "peek.txt", &text).await?;
        let meta = json!({
            "previewer": "fallback",
            "size": input.size(),
            "mime": input.mime(),
            "media_kind": input.media_kind(),
            "peek_bytes": peek_len,
            "truncated": input.size() > peek_len as u64,
        });
        let mut record = new_record(Kind::FallbackPeek, out, "text/plain", meta);
        record.text = Some(text);
        Ok(vec![record])
    }
}

fn hex_dump(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 4);
    for (index, chunk) in bytes.chunks(16).enumerate() {
        out.push_str(&format!("{:08x}  ", index * 16));
        for i in 0..16 {
            if let Some(byte) = chunk.get(i) {
                out.push_str(&format!("{byte:02x} "));
            } else {
                out.push_str("   ");
            }
            if i == 7 {
                out.push(' ');
            }
        }
        out.push_str(" |");
        for byte in chunk {
            out.push(if byte.is_ascii_graphic() || *byte == b' ' {
                char::from(*byte)
            } else {
                '.'
            });
        }
        out.push_str("|\n");
    }
    out
}

fn printable(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() + bytes.len() / 64);
    for (index, byte) in bytes.iter().enumerate() {
        if *byte == b'\n' {
            out.push('\n');
        } else if *byte == b'\t' {
            out.push('\t');
        } else if byte.is_ascii_graphic() || *byte == b' ' {
            out.push(char::from(*byte));
        } else {
            out.push('.');
        }
        if index % 128 == 127 {
            out.push('\n');
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_dump_has_offsets_and_ascii() {
        let dump = hex_dump(b"hello");
        assert!(dump.starts_with("00000000  68 65 6c 6c 6f"));
        assert!(dump.contains("|hello|"));
    }

    #[test]
    fn printable_masks_binary() {
        let text = printable(b"a\0b");
        assert_eq!(text, "a.b");
    }
}
