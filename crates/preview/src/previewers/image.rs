//! Image thumbnails with EXIF orientation and decompression-bomb guards.

use std::io::BufWriter;
use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use image::{DynamicImage, ImageFormat};
use serde_json::json;

use crate::config::PreviewConfig;
use crate::error::{PreviewError, Result};
use crate::input::StagedInput;
use crate::kind::Kind;
use crate::service::{DerivativeRecord, PreviewRequest, Previewer};

use super::util::{extension_in, new_record};

pub(crate) struct ImagePreviewer {
    config: Arc<PreviewConfig>,
}

impl ImagePreviewer {
    pub(crate) fn new(config: Arc<PreviewConfig>) -> Self {
        Self { config }
    }
}

#[async_trait]
impl Previewer for ImagePreviewer {
    fn id(&self) -> &'static str {
        "image"
    }

    fn supports(&self, req: &PreviewRequest<'_>) -> bool {
        // SVG, AVIF (no decoder in this build) and other formats the `image`
        // crate cannot read deliberately fall through to the fallback previewer
        // instead of producing an error record.
        let base = req.mime.split(';').next().unwrap_or(req.mime).trim();
        let mime_ok = matches!(
            base,
            "image/jpeg" | "image/png" | "image/webp" | "image/gif" | "image/bmp"
        );
        let ext_ok = extension_in(req.filename, &["jpg", "jpeg", "png", "webp", "gif", "bmp"]);
        mime_ok || (req.media_kind == "image" && ext_ok) || ext_ok
    }

    fn kinds(&self) -> &'static [Kind] {
        &[Kind::ImageThumb256, Kind::ImageThumb1024]
    }

    async fn render(&self, input: StagedInput) -> Result<Vec<DerivativeRecord>> {
        let path = input.path().to_path_buf();
        let work_dir = input.work_dir().to_path_buf();
        let max_pixels = self.config.max_image_pixels;
        let max_bytes = self.config.max_input_bytes;

        let rendered = tokio::task::spawn_blocking(move || {
            render_sync(&path, &work_dir, max_pixels, max_bytes)
        })
        .await
        .map_err(|err| PreviewError::Internal(format!("image worker panicked: {err}")))??;

        Ok(rendered)
    }
}

fn render_sync(
    path: &Path,
    work_dir: &Path,
    max_pixels: u64,
    max_bytes: u64,
) -> Result<Vec<DerivativeRecord>> {
    let stat = std::fs::metadata(path)?;
    if stat.len() > max_bytes {
        return Err(PreviewError::InputTooLarge {
            size: stat.len(),
            max: max_bytes,
        });
    }

    let (width, height, format) = read_dimensions(path)?;
    let pixels = u64::from(width).saturating_mul(u64::from(height));
    if pixels > max_pixels {
        return Err(PreviewError::Image(format!(
            "declared size {width}x{height} ({pixels} pixels) exceeds the {max_pixels} pixel limit"
        )));
    }

    let mut image = decode_with_limits(path, max_pixels)?;
    if image.width() == 0 || image.height() == 0 {
        return Err(PreviewError::Image("image has zero dimensions".into()));
    }

    let orientation = read_orientation(path).unwrap_or(1);
    image = apply_orientation(image, orientation);

    let has_alpha = image.color().has_alpha();
    let mut records = Vec::with_capacity(2);
    for (kind, edge, name) in [
        (Kind::ImageThumb256, 256u32, "thumb-256"),
        (Kind::ImageThumb1024, 1024u32, "thumb-1024"),
    ] {
        let (target_w, target_h) = fit_longest(image.width(), image.height(), edge);
        let thumb = if target_w == image.width() && target_h == image.height() {
            image.clone()
        } else {
            image.thumbnail(target_w, target_h)
        };

        let (out_path, mime) = if has_alpha {
            let out = work_dir.join(format!("{name}.png"));
            encode_png(&thumb, &out)?;
            (out, "image/png")
        } else {
            let out = work_dir.join(format!("{name}.jpg"));
            encode_jpeg(&thumb, &out)?;
            (out, "image/jpeg")
        };

        let mut record = new_record(
            kind,
            out_path,
            mime,
            json!({
                "previewer": "image",
                "source_format": format_name(format),
                "original_width": width,
                "original_height": height,
                "orientation": orientation,
                "alpha": has_alpha,
                "thumb_edge": edge,
            }),
        );
        record.width = Some(thumb.width());
        record.height = Some(thumb.height());
        records.push(record);
    }

    Ok(records)
}

fn read_dimensions(path: &Path) -> Result<(u32, u32, ImageFormat)> {
    let reader = image::ImageReader::open(path)
        .map_err(|err| PreviewError::Image(err.to_string()))?
        .with_guessed_format()
        .map_err(|err| PreviewError::Image(err.to_string()))?;
    let format = reader
        .format()
        .ok_or_else(|| PreviewError::Image("unrecognised image format".into()))?;
    let (w, h) = reader
        .into_dimensions()
        .map_err(|err| PreviewError::Image(err.to_string()))?;
    if w == 0 || h == 0 {
        return Err(PreviewError::Image("image has zero dimensions".into()));
    }
    Ok((w, h, format))
}

fn decode_with_limits(path: &Path, max_pixels: u64) -> Result<DynamicImage> {
    let mut reader = image::ImageReader::open(path)
        .map_err(|err| PreviewError::Image(err.to_string()))?
        .with_guessed_format()
        .map_err(|err| PreviewError::Image(err.to_string()))?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(100_000);
    limits.max_image_height = Some(100_000);
    limits.max_alloc = Some(max_pixels.saturating_mul(8).max(64 * 1024 * 1024));
    reader.limits(limits);
    reader
        .decode()
        .map_err(|err| PreviewError::Image(err.to_string()))
}

fn read_orientation(path: &Path) -> Option<u32> {
    let file = std::fs::File::open(path).ok()?;
    let mut reader = std::io::BufReader::new(file);
    let exif = exif::Reader::new().read_from_container(&mut reader).ok()?;
    let field = exif.get_field(exif::Tag::Orientation, exif::In::PRIMARY)?;
    field.value.get_uint(0)
}

/// Apply EXIF orientation. Values outside 1..=8 are treated as identity.
fn apply_orientation(image: DynamicImage, orientation: u32) -> DynamicImage {
    match orientation {
        2 => image.fliph(),
        3 => image.rotate180(),
        4 => image.flipv(),
        5 => image.rotate90().fliph(),
        6 => image.rotate90(),
        7 => image.rotate90().flipv(),
        8 => image.rotate270(),
        _ => image,
    }
}

fn fit_longest(width: u32, height: u32, edge: u32) -> (u32, u32) {
    let longest = width.max(height);
    if longest <= edge {
        return (width, height);
    }
    let scale = f64::from(edge) / f64::from(longest);
    let w = (f64::from(width) * scale).round().max(1.0) as u32;
    let h = (f64::from(height) * scale).round().max(1.0) as u32;
    (w.min(width).max(1), h.min(height).max(1))
}

fn encode_png(image: &DynamicImage, path: &Path) -> Result<()> {
    let file = std::fs::File::create(path)?;
    let mut writer = BufWriter::new(file);
    image
        .write_to(&mut writer, ImageFormat::Png)
        .map_err(|err| PreviewError::Image(err.to_string()))?;
    use std::io::Write;
    writer.flush()?;
    Ok(())
}

fn encode_jpeg(image: &DynamicImage, path: &Path) -> Result<()> {
    let file = std::fs::File::create(path)?;
    let mut writer = BufWriter::new(file);
    let rgb = image.to_rgb8();
    let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut writer, 82);
    encoder
        .encode_image(&rgb)
        .map_err(|err| PreviewError::Image(err.to_string()))?;
    use std::io::Write;
    writer.flush()?;
    Ok(())
}

fn format_name(format: ImageFormat) -> &'static str {
    match format {
        ImageFormat::Png => "png",
        ImageFormat::Jpeg => "jpeg",
        ImageFormat::WebP => "webp",
        ImageFormat::Gif => "gif",
        ImageFormat::Bmp => "bmp",
        ImageFormat::Tiff => "tiff",
        _ => "other",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{GenericImageView, Rgb, RgbImage};

    #[test]
    fn orientation_values_transform_dimensions() {
        let img = DynamicImage::ImageRgb8(RgbImage::new(3, 2));
        assert_eq!(apply_orientation(img.clone(), 1).dimensions(), (3, 2));
        assert_eq!(apply_orientation(img.clone(), 2).dimensions(), (3, 2));
        assert_eq!(apply_orientation(img.clone(), 3).dimensions(), (3, 2));
        assert_eq!(apply_orientation(img.clone(), 4).dimensions(), (3, 2));
        assert_eq!(apply_orientation(img.clone(), 5).dimensions(), (2, 3));
        assert_eq!(apply_orientation(img.clone(), 6).dimensions(), (2, 3));
        assert_eq!(apply_orientation(img.clone(), 7).dimensions(), (2, 3));
        assert_eq!(apply_orientation(img, 8).dimensions(), (2, 3));
    }

    #[test]
    fn thumbnails_fit_longest_edge() {
        assert_eq!(fit_longest(4000, 3000, 256), (256, 192));
        assert_eq!(fit_longest(4000, 3000, 1024), (1024, 768));
        assert_eq!(fit_longest(100, 50, 256), (100, 50));
        assert_eq!(fit_longest(50, 100, 256), (50, 100));
    }

    #[test]
    fn checkerboard_has_expected_pixels() {
        let mut img = RgbImage::new(4, 4);
        for (x, y, p) in img.enumerate_pixels_mut() {
            *p = if (x + y) % 2 == 0 {
                Rgb([0, 0, 0])
            } else {
                Rgb([255, 255, 255])
            };
        }
        assert_eq!(img.get_pixel(0, 0).0, [0, 0, 0]);
        assert_eq!(img.get_pixel(1, 0).0, [255, 255, 255]);
    }
}
