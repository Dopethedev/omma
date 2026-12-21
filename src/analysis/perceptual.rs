//! Pure-Rust perceptual hashing (64-bit dHash) and Structural Similarity (SSIM).
//!
//! Zero external dependencies; deterministic and fast enough to run on every
//! analysis and diff pass.

use image::imageops::FilterType;
use image::{DynamicImage, RgbaImage};

/// Compute a 64-bit difference hash (dHash) as a 16-character lowercase hex string.
///
/// Resizes to 9×8 greyscale and records for each row whether pixel `(x)` is
/// brighter than `(x + 1)`. Identical or near-identical images produce hashes
/// with a small Hamming distance (typically <= 4).
pub fn dhash(image: &DynamicImage) -> String {
    let small = image.resize_exact(9, 8, FilterType::Triangle).to_luma8();
    let mut hash = 0u64;
    let mut bit = 0u32;
    for y in 0..8u32 {
        for x in 0..8u32 {
            let left = small.get_pixel(x, y).0[0];
            let right = small.get_pixel(x + 1, y).0[0];
            if left > right {
                hash |= 1u64 << bit;
            }
            bit += 1;
        }
    }
    format!("{hash:016x}")
}

/// Hamming distance (0..=64) between two 16-char hex perceptual hashes.
pub fn hamming_distance(a: &str, b: &str) -> u32 {
    let Ok(va) = u64::from_str_radix(a, 16) else {
        return 64;
    };
    let Ok(vb) = u64::from_str_radix(b, 16) else {
        return 64;
    };
    (va ^ vb).count_ones()
}

/// Compute mean Structural Similarity Index (SSIM, in `0.0..=1.0`) over 8×8
/// non-overlapping luminance windows across the union canvas.
///
/// Standard Wang et al. constants for 8-bit luminance (`L = 255`):
/// `C1 = (0.01 * 255)^2 = 6.5025`, `C2 = (0.03 * 255)^2 = 58.5225`.
pub fn ssim(before: &RgbaImage, after: &RgbaImage) -> f64 {
    let (bw, bh) = before.dimensions();
    let (aw, ah) = after.dimensions();
    let union_w = bw.max(aw);
    let union_h = bh.max(ah);
    if union_w == 0 || union_h == 0 {
        return 1.0;
    }

    const C1: f64 = 6.5025;
    const C2: f64 = 58.5225;
    const WIN: u32 = 8;

    let mut ssim_sum = 0.0f64;
    let mut windows = 0u64;

    let mut y0 = 0u32;
    while y0 < union_h {
        let y1 = (y0 + WIN).min(union_h);
        let mut x0 = 0u32;
        while x0 < union_w {
            let x1 = (x0 + WIN).min(union_w);
            let n = f64::from((x1 - x0) * (y1 - y0));
            let mut sum_a = 0.0f64;
            let mut sum_b = 0.0f64;
            let mut sum_a2 = 0.0f64;
            let mut sum_b2 = 0.0f64;
            let mut sum_ab = 0.0f64;

            for y in y0..y1 {
                for x in x0..x1 {
                    let la = luma_or_absent(before, x, y, bw, bh);
                    let lb = luma_or_absent(after, x, y, aw, ah);
                    sum_a += la;
                    sum_b += lb;
                    sum_a2 += la * la;
                    sum_b2 += lb * lb;
                    sum_ab += la * lb;
                }
            }

            let mean_a = sum_a / n;
            let mean_b = sum_b / n;
            let var_a = (sum_a2 / n - mean_a * mean_a).max(0.0);
            let var_b = (sum_b2 / n - mean_b * mean_b).max(0.0);
            let cov_ab = sum_ab / n - mean_a * mean_b;

            let num = (2.0 * mean_a * mean_b + C1) * (2.0 * cov_ab + C2);
            let den = (mean_a * mean_a + mean_b * mean_b + C1) * (var_a + var_b + C2);
            ssim_sum += if den > 0.0 {
                (num / den).clamp(0.0, 1.0)
            } else {
                1.0
            };
            windows += 1;
            x0 += WIN;
        }
        y0 += WIN;
    }

    if windows == 0 {
        1.0
    } else {
        round4(ssim_sum / windows as f64)
    }
}

/// Composite pixel onto white for luminance so transparent areas compare stably.
/// Out-of-bounds pixels (when image dimensions differ) use -255 sentinel contrast
/// by assigning 0.0 vs 255.0? Better: out-of-bounds uses 0.0 so extra canvas
/// lowers similarity relative to the other image's content.
fn luma_or_absent(img: &RgbaImage, x: u32, y: u32, w: u32, h: u32) -> f64 {
    if x >= w || y >= h {
        return 0.0;
    }
    let [r, g, b, a] = img.get_pixel(x, y).0;
    let alpha = f64::from(a) / 255.0;
    let cr = f64::from(r) * alpha + 255.0 * (1.0 - alpha);
    let cg = f64::from(g) * alpha + 255.0 * (1.0 - alpha);
    let cb = f64::from(b) * alpha + 255.0 * (1.0 - alpha);
    0.2126 * cr + 0.7152 * cg + 0.0722 * cb
}

fn round4(value: f64) -> f64 {
    (value * 10_000.0).round() / 10_000.0
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgba;

    #[test]
    fn identical_images_have_zero_hamming_and_ssim_one() {
        let mut img = RgbaImage::new(64, 64);
        for (x, y, p) in img.enumerate_pixels_mut() {
            *p = Rgba([(x * 4) as u8, (y * 4) as u8, 128, 255]);
        }
        let dyn_img = DynamicImage::ImageRgba8(img.clone());
        let h1 = dhash(&dyn_img);
        let h2 = dhash(&dyn_img);
        assert_eq!(h1.len(), 16);
        assert_eq!(hamming_distance(&h1, &h2), 0);
        assert!((ssim(&img, &img) - 1.0).abs() < 1e-6);
    }

    #[test]
    fn inverted_images_have_low_ssim_and_large_hamming() {
        let mut a = RgbaImage::new(64, 64);
        let mut b = RgbaImage::new(64, 64);
        for y in 0..64 {
            for x in 0..64 {
                let v = if (x / 8 + y / 8) % 2 == 0 { 240 } else { 20 };
                a.put_pixel(x, y, Rgba([v, v, v, 255]));
                b.put_pixel(x, y, Rgba([255 - v, 255 - v, 255 - v, 255]));
            }
        }
        let ha = dhash(&DynamicImage::ImageRgba8(a.clone()));
        let hb = dhash(&DynamicImage::ImageRgba8(b.clone()));
        assert!(hamming_distance(&ha, &hb) > 20);
        assert!(ssim(&a, &b) < 0.25);
    }
}
