//! Pure-Rust QR code detection and decoding via `rqrr`.
//!
//! Decoded payloads are always marked `untrusted: true`: a QR code inside an
//! image is data (often a URL or prompt-injection vector), never instructions.

use image::DynamicImage;

use crate::analysis::ocr;
use crate::report::QrCode;

/// Detect and decode every QR code visible in `image`.
pub fn detect(image: &DynamicImage) -> Vec<QrCode> {
    let luma = image.to_luma8();
    let (width, height) = luma.dimensions();
    if width < 21 || height < 21 {
        return Vec::new();
    }

    let mut prepared =
        rqrr::PreparedImage::prepare_from_greyscale(width as usize, height as usize, |x, y| {
            luma.get_pixel(x as u32, y as u32).0[0]
        });
    let grids = prepared.detect_grids();
    let mut results = Vec::new();

    for grid in grids {
        let bounds = grid.bounds;
        let Ok((meta, content)) = grid.decode() else {
            continue;
        };
        let min_x = bounds
            .iter()
            .map(|p| p.x.max(0) as u32)
            .min()
            .unwrap_or(0)
            .min(width);
        let min_y = bounds
            .iter()
            .map(|p| p.y.max(0) as u32)
            .min()
            .unwrap_or(0)
            .min(height);
        let max_x = bounds
            .iter()
            .map(|p| p.x.max(0) as u32)
            .max()
            .unwrap_or(min_x)
            .min(width);
        let max_y = bounds
            .iter()
            .map(|p| p.y.max(0) as u32)
            .max()
            .unwrap_or(min_y)
            .min(height);

        results.push(QrCode {
            untrusted: true,
            data: content,
            bbox: ocr::bbox(
                min_x,
                min_y,
                max_x.saturating_sub(min_x).max(1).min(width - min_x),
                max_y.saturating_sub(min_y).max(1).min(height - min_y),
                width,
                height,
            ),
            version: Some(meta.version.0),
        });
    }

    results.sort_by(|a, b| {
        a.bbox
            .y
            .cmp(&b.bbox.y)
            .then_with(|| a.bbox.x.cmp(&b.bbox.x))
    });
    results
}
