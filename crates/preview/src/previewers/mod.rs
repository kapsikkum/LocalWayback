//! Ordered previewer registry and shared helpers.

mod archive;
mod audio;
mod epub;
mod fallback;
mod image;
mod markdown;
mod media;
mod pdf;
mod text;
mod util;
mod video;
mod warc;

use std::sync::Arc;

use crate::config::PreviewConfig;
use crate::service::Previewer;

/// Build the registry. Order matters: the first previewer that claims an input
/// wins. `fallback` is last and always claims.
pub(crate) fn registry(config: Arc<PreviewConfig>) -> Vec<Arc<dyn Previewer>> {
    vec![
        Arc::new(image::ImagePreviewer::new(Arc::clone(&config))),
        Arc::new(video::VideoPreviewer::new(Arc::clone(&config))),
        Arc::new(audio::AudioPreviewer::new(Arc::clone(&config))),
        Arc::new(pdf::PdfPreviewer::new(Arc::clone(&config))),
        Arc::new(markdown::MarkdownPreviewer::new(Arc::clone(&config))),
        Arc::new(text::TextPreviewer::new(Arc::clone(&config))),
        Arc::new(archive::ArchivePreviewer::new(Arc::clone(&config))),
        Arc::new(epub::EpubPreviewer::new(Arc::clone(&config))),
        Arc::new(warc::WarcPreviewer::new(Arc::clone(&config))),
        Arc::new(fallback::FallbackPreviewer::new(Arc::clone(&config))),
    ]
}
