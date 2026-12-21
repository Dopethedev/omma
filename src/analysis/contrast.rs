//! WCAG 2.1 colour contrast measurement for OCR text regions.
//!
//! For each detected text bounding box, separates pixels into foreground (ink)
//! and background clusters via Otsu luminance thresholding, uses border pixels
//! to identify which cluster is the background, and computes the exact WCAG 2.1
//! relative-luminance contrast ratio (1.0–21.0) plus AA/AAA pass flags.

use image::RgbaImage;

use crate::report::{Bbox, Contrast};

/// Maximum number of pixels sampled per region so large regions stay sub-millisecond.
const MAX_SAMPLES: usize = 16_384;

/// Measure foreground-vs-background WCAG 2.1 contrast inside `bbox`.
///
/// Returns `None` when the box is empty, out of bounds, or mostly transparent.
pub fn measure(rgba: &RgbaImage, bbox: &Bbox) -> Option<Contrast> {
    let (img_w, img_h) = rgba.dimensions();
    if img_w == 0 || img_h == 0 || bbox.width == 0 || bbox.height == 0 {
        return None;
    }

    let x0 = bbox.x.min(img_w);
    let y0 = bbox.y.min(img_h);
    let x1 = bbox.x.saturating_add(bbox.width).min(img_w);
    let y1 = bbox.y.saturating_add(bbox.height).min(img_h);
    let w = x1.saturating_sub(x0);
    let h = y1.saturating_sub(y0);
    if w == 0 || h == 0 {
        return None;
    }

    let area = (w as usize).saturating_mul(h as usize);
    let step = if area > MAX_SAMPLES {
        ((area as f64) / (MAX_SAMPLES as f64)).sqrt().ceil() as u32
    } else {
        1
    }
    .max(1);

    // Collect opaque samples with their 8-bit perceptual luma (0..=255) and
    // whether they lie on the outer 1-step border of the bounding box.
    let mut samples: Vec<([u8; 3], u8, bool)> = Vec::with_capacity(area.min(MAX_SAMPLES));
    let mut hist = [0u32; 256];

    let mut y = y0;
    while y < y1 {
        let on_y_edge = y == y0 || y + step >= y1;
        let mut x = x0;
        while x < x1 {
            let px = rgba.get_pixel(x, y).0;
            if px[3] >= 128 {
                let rgb = [px[0], px[1], px[2]];
                let luma = luma_u8(rgb);
                let on_edge = on_y_edge || x == x0 || x + step >= x1;
                samples.push((rgb, luma, on_edge));
                hist[usize::from(luma)] += 1;
            }
            x += step;
        }
        y += step;
    }

    if samples.len() < 4 {
        return None;
    }

    let threshold = otsu_threshold(&hist, samples.len() as u32);

    let mut low_count = 0usize;
    let mut high_count = 0usize;
    let mut low_border = 0usize;
    let mut high_border = 0usize;

    for &(_, luma, on_edge) in &samples {
        if luma <= threshold {
            low_count += 1;
            if on_edge {
                low_border += 1;
            }
        } else {
            high_count += 1;
            if on_edge {
                high_border += 1;
            }
        }
    }

    // If all pixels fell into one flat colour, contrast is 1.0:1.
    if low_count == 0 || high_count == 0 {
        let mean = mean_rgb(samples.iter().map(|(rgb, _, _)| *rgb));
        let hex = format!("#{:02x}{:02x}{:02x}", mean[0], mean[1], mean[2]);
        return Some(Contrast {
            ratio: 1.0,
            foreground_hex: hex.clone(),
            background_hex: hex,
            aa_normal: false,
            aa_large: false,
            aaa_normal: false,
            aaa_large: false,
        });
    }

    // The cluster dominating the bounding-box perimeter is the background; ties
    // go to the larger area cluster (text glyphs occupy less area than paper/bg).
    let bg_is_low = if low_border != high_border {
        low_border > high_border
    } else {
        low_count >= high_count
    };

    let mut bg_pixels: Vec<([u8; 3], u8)> = Vec::new();
    let mut fg_pixels: Vec<([u8; 3], u8)> = Vec::new();
    for &(rgb, luma, _) in &samples {
        let is_low = luma <= threshold;
        if is_low == bg_is_low {
            bg_pixels.push((rgb, luma));
        } else {
            fg_pixels.push((rgb, luma));
        }
    }

    // For crisp ink measurement without anti-aliasing washout, pick the
    // cleanest 50% of background pixels (furthest from foreground) and the
    // cleanest 35% of foreground pixels (furthest from background).
    let bg_rgb = representative_rgb(&mut bg_pixels, bg_is_low, 0.50);
    let fg_rgb = representative_rgb(&mut fg_pixels, !bg_is_low, 0.35);

    let l_bg = relative_luminance(bg_rgb);
    let l_fg = relative_luminance(fg_rgb);
    let (hi, lo) = if l_bg >= l_fg {
        (l_bg, l_fg)
    } else {
        (l_fg, l_bg)
    };
    let ratio = ((hi + 0.05) / (lo + 0.05) * 100.0).round() / 100.0;

    Some(Contrast {
        ratio,
        foreground_hex: format!("#{:02x}{:02x}{:02x}", fg_rgb[0], fg_rgb[1], fg_rgb[2]),
        background_hex: format!("#{:02x}{:02x}{:02x}", bg_rgb[0], bg_rgb[1], bg_rgb[2]),
        aa_normal: ratio >= 4.5,
        aa_large: ratio >= 3.0,
        aaa_normal: ratio >= 7.0,
        aaa_large: ratio >= 4.5,
    })
}

/// Sort pixels by luma and average the extreme `fraction` on the dark end
/// (`take_dark == true`) or light end (`take_dark == false`).
fn representative_rgb(pixels: &mut [([u8; 3], u8)], take_dark: bool, fraction: f64) -> [u8; 3] {
    pixels.sort_unstable_by_key(|&(_, luma)| luma);
    let take = ((pixels.len() as f64) * fraction).ceil() as usize;
    let take = take.clamp(1, pixels.len());
    let slice = if take_dark {
        &pixels[..take]
    } else {
        &pixels[pixels.len() - take..]
    };
    mean_rgb(slice.iter().map(|&(rgb, _)| rgb))
}

fn mean_rgb(iter: impl Iterator<Item = [u8; 3]>) -> [u8; 3] {
    let mut sum = [0u64; 3];
    let mut count = 0u64;
    for rgb in iter {
        sum[0] += u64::from(rgb[0]);
        sum[1] += u64::from(rgb[1]);
        sum[2] += u64::from(rgb[2]);
        count += 1;
    }
    if count == 0 {
        return [0, 0, 0];
    }
    [
        ((sum[0] + count / 2) / count) as u8,
        ((sum[1] + count / 2) / count) as u8,
        ((sum[2] + count / 2) / count) as u8,
    ]
}

fn luma_u8(rgb: [u8; 3]) -> u8 {
    let l = 0.2126 * f64::from(rgb[0]) + 0.7152 * f64::from(rgb[1]) + 0.0722 * f64::from(rgb[2]);
    l.round().clamp(0.0, 255.0) as u8
}

/// Classic Otsu between-class variance maximizer on a 256-bin histogram.
fn otsu_threshold(hist: &[u32; 256], total: u32) -> u8 {
    let total_f = f64::from(total);
    let mut sum_all = 0.0f64;
    for (bin, &count) in hist.iter().enumerate() {
        sum_all += (bin as f64) * f64::from(count);
    }

    let mut w_b = 0.0f64;
    let mut sum_b = 0.0f64;
    let mut best_var = -1.0f64;
    let mut best_t = 127u8;

    for (t, &count) in hist.iter().enumerate().take(255) {
        w_b += f64::from(count);
        if w_b == 0.0 {
            continue;
        }
        let w_f = total_f - w_b;
        if w_f == 0.0 {
            break;
        }
        sum_b += (t as f64) * f64::from(count);
        let mean_b = sum_b / w_b;
        let mean_f = (sum_all - sum_b) / w_f;
        let diff = mean_b - mean_f;
        let var = w_b * w_f * diff * diff;
        if var > best_var {
            best_var = var;
            best_t = t as u8;
        }
    }
    best_t
}

/// WCAG 2.1 sRGB channel linearization.
fn linearize(channel: u8) -> f64 {
    let s = f64::from(channel) / 255.0;
    if s <= 0.04045 {
        s / 12.92
    } else {
        ((s + 0.055) / 1.055).powf(2.4)
    }
}

/// WCAG 2.1 relative luminance (0.0 for black, 1.0 for white).
pub fn relative_luminance(rgb: [u8; 3]) -> f64 {
    0.2126 * linearize(rgb[0]) + 0.7152 * linearize(rgb[1]) + 0.0722 * linearize(rgb[2])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::report::Norm;
    use image::Rgba;

    fn bbox(x: u32, y: u32, width: u32, height: u32) -> Bbox {
        Bbox {
            x,
            y,
            width,
            height,
            normalized: Norm {
                x: 0.0,
                y: 0.0,
                width: 1.0,
                height: 1.0,
            },
        }
    }

    #[test]
    fn black_text_on_white_background_scores_21_to_1_aaa() {
        let mut img = RgbaImage::from_pixel(40, 20, Rgba([255, 255, 255, 255]));
        for y in 5..15 {
            for x in 10..30 {
                img.put_pixel(x, y, Rgba([0, 0, 0, 255]));
            }
        }
        let c = measure(&img, &bbox(0, 0, 40, 20)).expect("contrast");
        assert!((c.ratio - 21.0).abs() < 0.01, "got {}", c.ratio);
        assert_eq!(c.foreground_hex, "#000000");
        assert_eq!(c.background_hex, "#ffffff");
        assert!(c.aa_normal && c.aa_large && c.aaa_normal && c.aaa_large);
    }

    #[test]
    fn light_gray_on_white_fails_aa_and_aaa() {
        let mut img = RgbaImage::from_pixel(40, 20, Rgba([255, 255, 255, 255]));
        for y in 5..15 {
            for x in 10..30 {
                img.put_pixel(x, y, Rgba([180, 180, 180, 255]));
            }
        }
        let c = measure(&img, &bbox(0, 0, 40, 20)).expect("contrast");
        assert!(c.ratio < 3.0, "expected low contrast, got {}", c.ratio);
        assert!(!c.aa_normal && !c.aa_large && !c.aaa_normal);
    }

    #[test]
    fn dark_mode_white_on_dark_slate_identifies_background_from_border() {
        let mut img = RgbaImage::from_pixel(40, 20, Rgba([18, 22, 30, 255]));
        for y in 6..14 {
            for x in 8..32 {
                img.put_pixel(x, y, Rgba([240, 244, 248, 255]));
            }
        }
        let c = measure(&img, &bbox(0, 0, 40, 20)).expect("contrast");
        assert!(c.ratio > 14.0, "got {}", c.ratio);
        assert_eq!(c.background_hex, "#12161e");
        assert_eq!(c.foreground_hex, "#f0f4f8");
        assert!(c.aaa_normal);
    }
}
