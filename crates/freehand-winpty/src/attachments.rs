//! Image preprocessing and compression before attaching to model turns.

use std::io::Cursor;

use image::imageops::FilterType;
use image::{DynamicImage, ImageFormat};

pub const MAX_INPUT_BYTES: usize = 20 * 1024 * 1024;
pub const MAX_IMAGE_DIM: u32 = 2048;

fn is_valid_encoded_image(data: &[u8]) -> bool {
    freehand_core::providers::image_mime(data).is_some()
}

fn read_exif_orientation(data: &[u8]) -> u16 {
    // Lightweight EXIF TIFF orientation parser (only for JPEG APP1 header)
    if data.len() < 14 || &data[0..2] != b"\xff\xd8" {
        return 1;
    }
    let mut i = 2;
    while i + 4 < data.len() {
        if data[i] != 0xff {
            break;
        }
        let marker = data[i + 1];
        if marker == 0xda || marker == 0xd9 {
            break;
        }
        let seg_len = u16::from_be_bytes([data[i + 2], data[i + 3]]) as usize;
        if seg_len < 2 || i + 2 + seg_len > data.len() {
            break;
        }
        if marker == 0xe1 && seg_len >= 16 && &data[i + 4..i + 10] == b"Exif\0\0" {
            let tiff = &data[i + 10..i + 2 + seg_len];
            if tiff.len() >= 8 {
                let le = &tiff[0..2] == b"II";
                let be = &tiff[0..2] == b"MM";
                if !le && !be {
                    return 1;
                }
                let u16_at = |off: usize| -> Option<u16> {
                    tiff.get(off..off + 2).map(|b| {
                        if le {
                            u16::from_le_bytes([b[0], b[1]])
                        } else {
                            u16::from_be_bytes([b[0], b[1]])
                        }
                    })
                };
                let u32_at = |off: usize| -> Option<u32> {
                    tiff.get(off..off + 4).map(|b| {
                        if le {
                            u32::from_le_bytes([b[0], b[1], b[2], b[3]])
                        } else {
                            u32::from_be_bytes([b[0], b[1], b[2], b[3]])
                        }
                    })
                };
                if let Some(ifd0) = u32_at(4).map(|v| v as usize) {
                    if let Some(count) = u16_at(ifd0) {
                        for n in 0..(count as usize) {
                            let ent = ifd0 + 2 + n * 12;
                            if u16_at(ent) == Some(0x0112) {
                                return u16_at(ent + 8).unwrap_or(1);
                            }
                        }
                    }
                }
            }
            break;
        }
        i += 2 + seg_len;
    }
    1
}

fn apply_orientation(img: DynamicImage, ori: u16) -> DynamicImage {
    match ori {
        2 => img.fliph(),
        3 => img.rotate180(),
        4 => img.flipv(),
        5 => img.rotate90().fliph(),
        6 => img.rotate90(),
        7 => img.rotate270().fliph(),
        8 => img.rotate270(),
        _ => img,
    }
}

fn encode_png(img: &DynamicImage) -> Result<Vec<u8>, String> {
    let mut buf = Cursor::new(Vec::new());
    img.write_to(&mut buf, ImageFormat::Png)
        .map_err(|e| format!("PNG encode failed: {e}"))?;
    Ok(buf.into_inner())
}

fn encode_jpeg(img: &DynamicImage, quality: u8) -> Result<Vec<u8>, String> {
    let rgb = img.to_rgb8();
    let mut buf = Vec::new();
    let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, quality);
    enc.encode(
        rgb.as_raw(),
        rgb.width(),
        rgb.height(),
        image::ColorType::Rgb8.into(),
    )
    .map_err(|e| format!("JPEG encode failed: {e}"))?;
    Ok(buf)
}

/// Validates and resizes/re-encodes `data` into PNG/JPEG bytes of at most `max_bytes` (0: no limit but the input's).
pub fn prepare(data: &[u8], max_bytes: usize) -> Result<Vec<u8>, String> {
    if data.is_empty() {
        return Err("image is empty".into());
    }
    if data.len() > MAX_INPUT_BYTES {
        return Err(format!(
            "image exceeds maximum input size ({:.1} MB > {:.1} MB)",
            data.len() as f64 / 1_048_576.0,
            MAX_INPUT_BYTES as f64 / 1_048_576.0
        ));
    }

    let limit = if max_bytes == 0 { MAX_INPUT_BYTES } else { max_bytes };
    let ori = read_exif_orientation(data);

    // Fast path: already supported format, small enough, and no EXIF rotation needed
    if is_valid_encoded_image(data) && data.len() <= limit && ori <= 1 {
        if let Ok(reader) = image::ImageReader::new(Cursor::new(data)).with_guessed_format() {
            if let Ok((w, h)) = reader.into_dimensions() {
                if w <= MAX_IMAGE_DIM && h <= MAX_IMAGE_DIM {
                    return Ok(data.to_vec());
                }
            }
        } else {
            return Ok(data.to_vec());
        }
    }

    let mut img = image::load_from_memory(data).map_err(|e| format!("unsupported or corrupt image: {e}"))?;
    img = apply_orientation(img, ori);

    if img.width() > MAX_IMAGE_DIM || img.height() > MAX_IMAGE_DIM {
        img = img.resize(MAX_IMAGE_DIM, MAX_IMAGE_DIM, FilterType::Lanczos3);
    }

    let has_alpha = img.color().has_alpha();
    if has_alpha {
        let png = encode_png(&img)?;
        if png.len() <= limit {
            return Ok(png);
        }
    }

    for q in [90u8, 82, 72, 60, 48] {
        let jpg = encode_jpeg(&img, q)?;
        if jpg.len() <= limit {
            return Ok(jpg);
        }
    }

    // Downscale iteratively until fitting `limit`
    let mut cur = img;
    while cur.width() > 1 || cur.height() > 1 {
        let nw = (cur.width() * 3 / 4).max(1);
        let nh = (cur.height() * 3 / 4).max(1);
        cur = cur.resize(nw, nh, FilterType::Lanczos3);
        let jpg = encode_jpeg(&cur, 75)?;
        if jpg.len() <= limit {
            return Ok(jpg);
        }
    }

    Err(format!("image cannot be made smaller than {limit} bytes"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ImageBuffer, Rgba};

    #[test]
    fn prepares_png_and_shrinks_oversized_images() {
        let img = ImageBuffer::from_fn(800, 600, |x, y| Rgba([(x % 255) as u8, (y % 255) as u8, 90, 255]));
        let mut raw = Cursor::new(Vec::new());
        DynamicImage::ImageRgba8(img).write_to(&mut raw, ImageFormat::Png).unwrap();
        let bytes = raw.into_inner();
        let ok = prepare(&bytes, 100 * 1024).unwrap();
        assert!(ok.len() <= 100 * 1024);
        assert!(freehand_core::providers::image_mime(&ok).is_some());
    }

    /// Noise compresses badly, so only shrinking the picture can meet a small limit.
    #[test]
    fn the_byte_limit_holds_for_an_image_that_compresses_badly() {
        let mut seed = 1u32;
        let img = ImageBuffer::from_fn(900, 700, |_, _| {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let b = seed.to_le_bytes();
            Rgba([b[1], b[2], b[3], 255])
        });
        let mut raw = Cursor::new(Vec::new());
        DynamicImage::ImageRgba8(img).write_to(&mut raw, ImageFormat::Png).unwrap();
        let bytes = raw.into_inner();
        for limit in [200_000usize, 20_000, 4_000] {
            assert!(prepare(&bytes, limit).unwrap().len() <= limit, "limit {limit}");
        }
        assert!(prepare(&bytes, 10).is_err());
    }
}
