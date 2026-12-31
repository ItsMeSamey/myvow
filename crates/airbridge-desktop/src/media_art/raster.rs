//! Portable JPEG/PNG normalization when the system image loaders are unavailable.
use std::io::{self, Cursor, Write};

use airbridge_core::{MAX_MEDIA_ARTWORK_BYTES, MAX_MEDIA_ARTWORK_EDGE};
use image::{
    codecs::jpeg::JpegEncoder, DynamicImage, ImageDecoder, ImageFormat, ImageReader, Limits, Rgb,
    RgbImage,
};

const MAX_DECODE_EDGE: u32 = 8192;
const MAX_DECODE_PIXELS: u64 = 16_000_000;
const JPEG_QUALITIES: [u8; 4] = [82, 65, 45, 30];

fn rgb_thumbnail(rgb: &RgbImage, edge: u32) -> Option<DynamicImage> {
    use fast_image_resize::{
        images::{TypedImage, TypedImageRef},
        pixels::U8x3,
        FilterType, ResizeAlg, ResizeOptions, Resizer,
    };
    let (w, h) = rgb.dimensions();
    let scale = f64::from(edge) / f64::from(w.max(h));
    let scaled = |n| ((f64::from(n) * scale).round() as u32).max(1);
    let (width, height) = (scaled(w), scaled(h));
    let input = TypedImageRef::<U8x3>::from_buffer(w, h, rgb.as_raw()).ok()?;
    let mut out = RgbImage::new(width, height);
    let mut dest = TypedImage::<U8x3>::from_buffer(width, height, out.as_mut()).ok()?;
    let options = ResizeOptions::new().resize_alg(ResizeAlg::Convolution(FilterType::Box));
    Resizer::new()
        .resize_typed(&input, &mut dest, &options)
        .ok()?;
    Some(DynamicImage::ImageRgb8(out))
}

pub(super) fn normalize(input: &[u8]) -> Option<Vec<u8>> {
    let format = if input.starts_with(b"\xff\xd8\xff") {
        ImageFormat::Jpeg
    } else if input.starts_with(b"\x89PNG\r\n\x1a\n") {
        ImageFormat::Png
    } else {
        return None;
    };

    let mut reader = ImageReader::with_format(Cursor::new(input), format);
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_DECODE_EDGE);
    limits.max_image_height = Some(MAX_DECODE_EDGE);
    limits.max_alloc = Some(MAX_DECODE_PIXELS * 8);
    reader.limits(limits);
    let mut decoder = reader.into_decoder().ok()?;
    let (width, height) = decoder.dimensions();
    if width == 0 || height == 0 || u64::from(width) * u64::from(height) > MAX_DECODE_PIXELS {
        return None;
    }
    let orientation = decoder.orientation().ok()?;
    let source = DynamicImage::from_decoder(decoder).ok()?;
    let edge = MAX_MEDIA_ARTWORK_EDGE as u32;
    let mut thumbnail = if width > edge || height > edge {
        source
            .as_rgb8()
            .and_then(|rgb| rgb_thumbnail(rgb, edge))
            .unwrap_or_else(|| source.thumbnail(edge, edge))
    } else {
        source
    };
    thumbnail.apply_orientation(orientation);

    let rgb = match thumbnail {
        DynamicImage::ImageRgb8(rgb) => rgb,
        other => {
            let rgba = other.into_rgba8();
            RgbImage::from_fn(rgba.width(), rgba.height(), |x, y| {
                let [red, green, blue, alpha] = rgba.get_pixel(x, y).0;
                let alpha = u16::from(alpha);
                Rgb([red, green, blue].map(|channel| {
                    // Match the native thumbnail path's opaque background.
                    ((u16::from(channel) * alpha + 32 * (255 - alpha) + 127) / 255) as u8
                }))
            })
        }
    };
    let mut output = BoundedJpeg(Vec::new());
    for quality in JPEG_QUALITIES {
        if JpegEncoder::new_with_quality(&mut output, quality)
            .encode_image(&rgb)
            .is_ok()
        {
            return Some(output.0);
        }
        output.0.clear();
    }
    None
}

struct BoundedJpeg(Vec<u8>);

impl Write for BoundedJpeg {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > MAX_MEDIA_ARTWORK_BYTES - self.0.len() {
            return Err(io::Error::from(io::ErrorKind::FileTooLarge));
        }
        self.0.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{codecs::png::PngEncoder, ExtendedColorType, ImageEncoder};

    #[test]
    fn rgb_resize_keeps_thin_images_visible_and_channels_in_order() {
        for (w, h, expected) in [
            (8192, 1, (192, 1)),
            (1, 8192, (1, 192)),
            (701, 333, (192, 91)),
            (375, 375, (192, 192)),
        ] {
            let src = RgbImage::from_pixel(w, h, Rgb([13, 97, 230]));
            let out = rgb_thumbnail(&src, 192).unwrap().into_rgb8();
            assert_eq!(out.dimensions(), expected);
            assert!(out.pixels().all(|p| p
                .0
                .iter()
                .zip([13, 97, 230])
                .all(|(&x, y)| x.abs_diff(y) <= 1)));
        }
    }

    #[test]
    fn raster_fallback_normalizes_rgb_and_transparent_png() {
        let width = 340;
        let height = 170;
        for (color, pixel, expected) in [
            (ExtendedColorType::Rgb8, &[170, 22, 38][..], [170, 22, 38]),
            (ExtendedColorType::Rgba8, &[255, 0, 0, 0], [32, 32, 32]),
        ] {
            let mut png = Vec::new();
            PngEncoder::new(&mut png)
                .write_image(
                    &pixel.repeat(width * height),
                    width as u32,
                    height as u32,
                    color,
                )
                .unwrap();
            let output = normalize(&png).unwrap();
            assert!(output.len() <= MAX_MEDIA_ARTWORK_BYTES);
            let decoded = image::load_from_memory_with_format(&output, ImageFormat::Jpeg)
                .unwrap()
                .into_rgb8();
            assert_eq!(decoded.dimensions(), (192, 96));
            for (sample, expected) in decoded.get_pixel(10, 10).0.into_iter().zip(expected) {
                assert!(sample.abs_diff(expected) <= 3);
            }
        }
    }

    #[test]
    fn raster_fallback_normalizes_and_orients_baseline_jpeg() {
        let source = RgbImage::from_pixel(300, 200, Rgb([30, 140, 240]));
        let mut base = Vec::new();
        JpegEncoder::new(&mut base).encode_image(&source).unwrap();
        // APP1 EXIF orientation=6 requests a 90-degree clockwise rotation.
        let exif = b"\xff\xe1\x00\x22Exif\0\0II\x2a\0\x08\0\0\0\x01\0\x12\x01\x03\0\x01\0\0\0\x06\0\0\0\0\0\0\0";
        let input = [&base[..2], exif, &base[2..]].concat();
        let output = normalize(&input).unwrap();
        assert!(!output.windows(4).any(|bytes| bytes == b"Exif"));
        let decoded = image::load_from_memory_with_format(&output, ImageFormat::Jpeg)
            .unwrap()
            .into_rgb8();
        assert_eq!(decoded.dimensions(), (128, 192));
        assert!(decoded.get_pixel(10, 10)[2] > 220);
    }

    #[test]
    fn raster_fallback_keeps_small_source_dimensions() {
        let source = RgbImage::from_pixel(29, 17, Rgb([18, 138, 240]));
        let mut jpeg = Vec::new();
        JpegEncoder::new(&mut jpeg).encode_image(&source).unwrap();
        let output = normalize(&jpeg).unwrap();
        let decoded = image::load_from_memory_with_format(&output, ImageFormat::Jpeg).unwrap();
        assert_eq!((decoded.width(), decoded.height()), (29, 17));
    }

    #[test]
    fn raster_fallback_rejects_unsupported_and_truncated_inputs() {
        assert!(normalize(b"<svg/>").is_none());
        assert!(normalize(b"\xff\xd8\xff").is_none());
        assert!(normalize(b"\x89PNG\r\n\x1a\n").is_none());
    }
}
