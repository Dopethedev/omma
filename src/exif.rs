//! Zero-dependency EXIF orientation extraction and pixel rotation.
//!
//! Reads the TIFF Orientation tag (`0x0112`, values 1–8) from JPEG (`APP1`),
//! PNG (`eXIf`), WebP (`EXIF` RIFF chunk), and TIFF containers so rotated phone
//! photos are analyzed upright while EXIF metadata itself is never re-emitted.

use image::{DynamicImage, ImageFormat};

/// Detect EXIF orientation (1..=8) from raw image bytes.
/// Returns `None` when no orientation tag is present or the value is invalid.
pub fn detect_orientation(bytes: &[u8], format: ImageFormat) -> Option<u16> {
    let tiff = match format {
        ImageFormat::Jpeg => extract_jpeg_exif(bytes)?,
        ImageFormat::Png => extract_png_exif(bytes)?,
        ImageFormat::WebP => extract_webp_exif(bytes)?,
        ImageFormat::Tiff => bytes,
        _ => return None,
    };
    parse_tiff_orientation(tiff)
}

/// Apply an EXIF orientation (1..=8) to a decoded image.
/// Returns `(image, applied_orientation)` where `applied_orientation` is `Some(o)`
/// only when `o` is in `2..=8` (meaning pixels were actually transformed).
pub fn apply_orientation(
    image: DynamicImage,
    orientation: Option<u16>,
) -> (DynamicImage, Option<u16>) {
    match orientation {
        Some(2) => (image.fliph(), Some(2)),
        Some(3) => (image.rotate180(), Some(3)),
        Some(4) => (image.flipv(), Some(4)),
        Some(5) => (image.rotate90().fliph(), Some(5)),
        Some(6) => (image.rotate90(), Some(6)),
        Some(7) => (image.rotate270().fliph(), Some(7)),
        Some(8) => (image.rotate270(), Some(8)),
        _ => (image, None),
    }
}

fn extract_jpeg_exif(bytes: &[u8]) -> Option<&[u8]> {
    if bytes.len() < 4 || bytes[0] != 0xFF || bytes[1] != 0xD8 {
        return None;
    }
    let mut pos = 2usize;
    while pos + 4 <= bytes.len() {
        if bytes[pos] != 0xFF {
            return None;
        }
        while pos < bytes.len() && bytes[pos] == 0xFF {
            pos += 1;
        }
        if pos >= bytes.len() {
            return None;
        }
        let marker = bytes[pos];
        pos += 1;
        // SOS (0xDA) or EOI (0xD9): metadata ends before image scan data.
        if marker == 0xDA || marker == 0xD9 {
            return None;
        }
        // Standalone markers with no payload length.
        if (0xD0..=0xD8).contains(&marker) || marker == 0x01 {
            continue;
        }
        if pos + 2 > bytes.len() {
            return None;
        }
        let seg_len = u16::from_be_bytes([bytes[pos], bytes[pos + 1]]) as usize;
        if seg_len < 2 || pos + seg_len > bytes.len() {
            return None;
        }
        let payload = &bytes[pos + 2..pos + seg_len];
        if marker == 0xE1 && payload.starts_with(b"Exif\0\0") {
            return Some(&payload[6..]);
        }
        pos += seg_len;
    }
    None
}

fn extract_png_exif(bytes: &[u8]) -> Option<&[u8]> {
    if bytes.len() < 8 || !bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return None;
    }
    let mut pos = 8usize;
    while pos + 12 <= bytes.len() {
        let len = u32::from_be_bytes([bytes[pos], bytes[pos + 1], bytes[pos + 2], bytes[pos + 3]])
            as usize;
        let kind = &bytes[pos + 4..pos + 8];
        let data_start = pos + 8;
        let data_end = data_start.checked_add(len)?;
        if data_end + 4 > bytes.len() {
            return None;
        }
        if kind == b"eXIf" {
            return Some(&bytes[data_start..data_end]);
        }
        if kind == b"IEND" {
            return None;
        }
        pos = data_end + 4;
    }
    None
}

fn extract_webp_exif(bytes: &[u8]) -> Option<&[u8]> {
    if bytes.len() < 12 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WEBP" {
        return None;
    }
    let mut pos = 12usize;
    while pos + 8 <= bytes.len() {
        let fourcc = &bytes[pos..pos + 4];
        let len = u32::from_le_bytes([
            bytes[pos + 4],
            bytes[pos + 5],
            bytes[pos + 6],
            bytes[pos + 7],
        ]) as usize;
        let data_start = pos + 8;
        let data_end = data_start.checked_add(len)?;
        if data_end > bytes.len() {
            return None;
        }
        if fourcc == b"EXIF" {
            let chunk = &bytes[data_start..data_end];
            return Some(chunk.strip_prefix(b"Exif\0\0").unwrap_or(chunk));
        }
        // RIFF chunks are padded to even byte offsets.
        pos = data_end + (len & 1);
    }
    None
}

fn parse_tiff_orientation(tiff: &[u8]) -> Option<u16> {
    if tiff.len() < 8 {
        return None;
    }
    let little_endian = match &tiff[0..2] {
        b"II" => true,
        b"MM" => false,
        _ => return None,
    };
    let read_u16 = |offset: usize| -> Option<u16> {
        let slice = tiff.get(offset..offset + 2)?;
        Some(if little_endian {
            u16::from_le_bytes([slice[0], slice[1]])
        } else {
            u16::from_be_bytes([slice[0], slice[1]])
        })
    };
    let read_u32 = |offset: usize| -> Option<u32> {
        let slice = tiff.get(offset..offset + 4)?;
        Some(if little_endian {
            u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]])
        } else {
            u32::from_be_bytes([slice[0], slice[1], slice[2], slice[3]])
        })
    };

    if read_u16(2)? != 42 {
        return None;
    }
    let ifd0 = read_u32(4)? as usize;
    let count = read_u16(ifd0)? as usize;
    let entries_start = ifd0.checked_add(2)?;

    for i in 0..count.min(256) {
        let entry = entries_start.checked_add(i * 12)?;
        if entry + 12 > tiff.len() {
            break;
        }
        let tag = read_u16(entry)?;
        if tag == 0x0112 {
            let field_type = read_u16(entry + 2)?;
            let value_count = read_u32(entry + 4)?;
            // Orientation is a single SHORT (type 3) stored inline in bytes 8..10.
            if field_type == 3 && value_count == 1 {
                let orientation = read_u16(entry + 8)?;
                if (1..=8).contains(&orientation) {
                    return Some(orientation);
                }
            }
            return None;
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn minimal_tiff_orientation(orientation: u16, little_endian: bool) -> Vec<u8> {
        let mut tiff = Vec::new();
        if little_endian {
            tiff.extend_from_slice(b"II");
            tiff.extend_from_slice(&42u16.to_le_bytes());
            tiff.extend_from_slice(&8u32.to_le_bytes());
            tiff.extend_from_slice(&1u16.to_le_bytes()); // 1 IFD entry
            tiff.extend_from_slice(&0x0112u16.to_le_bytes());
            tiff.extend_from_slice(&3u16.to_le_bytes()); // SHORT
            tiff.extend_from_slice(&1u32.to_le_bytes());
            tiff.extend_from_slice(&orientation.to_le_bytes());
            tiff.extend_from_slice(&0u16.to_le_bytes());
        } else {
            tiff.extend_from_slice(b"MM");
            tiff.extend_from_slice(&42u16.to_be_bytes());
            tiff.extend_from_slice(&8u32.to_be_bytes());
            tiff.extend_from_slice(&1u16.to_be_bytes());
            tiff.extend_from_slice(&0x0112u16.to_be_bytes());
            tiff.extend_from_slice(&3u16.to_be_bytes());
            tiff.extend_from_slice(&1u32.to_be_bytes());
            tiff.extend_from_slice(&orientation.to_be_bytes());
            tiff.extend_from_slice(&0u16.to_be_bytes());
        }
        tiff
    }

    #[test]
    fn parses_little_and_big_endian_tiff_orientation() {
        assert_eq!(
            parse_tiff_orientation(&minimal_tiff_orientation(6, true)),
            Some(6)
        );
        assert_eq!(
            parse_tiff_orientation(&minimal_tiff_orientation(8, false)),
            Some(8)
        );
        assert_eq!(
            parse_tiff_orientation(&minimal_tiff_orientation(99, true)),
            None
        );
    }

    #[test]
    fn extracts_orientation_from_jpeg_app1_segment() {
        let tiff = minimal_tiff_orientation(6, true);
        let mut jpeg = vec![0xFF, 0xD8, 0xFF, 0xE1];
        let seg_len = (2 + 6 + tiff.len()) as u16;
        jpeg.extend_from_slice(&seg_len.to_be_bytes());
        jpeg.extend_from_slice(b"Exif\0\0");
        jpeg.extend_from_slice(&tiff);
        jpeg.extend_from_slice(&[0xFF, 0xD9]);
        assert_eq!(detect_orientation(&jpeg, ImageFormat::Jpeg), Some(6));
    }

    #[test]
    fn apply_orientation_rotates_90_cw_for_tag_6() {
        let img = DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
            20,
            10,
            image::Rgba([255, 0, 0, 255]),
        ));
        let (rotated, applied) = apply_orientation(img, Some(6));
        assert_eq!(applied, Some(6));
        assert_eq!((rotated.width(), rotated.height()), (10, 20));
    }
}
