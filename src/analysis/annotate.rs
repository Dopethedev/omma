//! Set-of-Mark (SoM) visual grounding overlays for vision models.
//!
//! Draws crisp coordinate grid lines (`grid`) and/or numbered `[1]`, `[2]`
//! badges around detected OCR text regions (`regions`) onto a copy of the
//! image sent to the vision model (or written via `--save-annotated`).
//! Pure Rust with a built-in 5x7 bitmap font — zero external font dependencies.

use image::{DynamicImage, Rgba, RgbaImage};
use serde::{Deserialize, Serialize};

use crate::report::Region;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AnnotateMode {
    Grid,
    Regions,
    Both,
}

impl AnnotateMode {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "grid" => Some(AnnotateMode::Grid),
            "regions" | "som" | "boxes" => Some(AnnotateMode::Regions),
            "both" | "all" => Some(AnnotateMode::Both),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            AnnotateMode::Grid => "grid",
            AnnotateMode::Regions => "regions",
            AnnotateMode::Both => "both",
        }
    }
}

/// High-contrast distinct marker palette (RGBA).
const REGION_COLORS: [Rgba<u8>; 6] = [
    Rgba([220, 38, 38, 255]),  // red
    Rgba([37, 99, 235, 255]),  // blue
    Rgba([217, 119, 6, 255]),  // amber
    Rgba([22, 163, 74, 255]),  // green
    Rgba([147, 51, 234, 255]), // purple
    Rgba([8, 145, 178, 255]),  // cyan
];

/// Render a Set-of-Mark annotated copy of `image`.
pub fn render(image: &DynamicImage, regions: &[Region], mode: AnnotateMode) -> DynamicImage {
    let mut canvas = image.to_rgba8();
    let (w, h) = canvas.dimensions();
    if w == 0 || h == 0 {
        return DynamicImage::ImageRgba8(canvas);
    }

    if matches!(mode, AnnotateMode::Grid | AnnotateMode::Both) {
        draw_coordinate_grid(&mut canvas);
    }
    if matches!(mode, AnnotateMode::Regions | AnnotateMode::Both) {
        draw_region_markers(&mut canvas, regions);
    }

    DynamicImage::ImageRgba8(canvas)
}

/// Prompt addendum explaining the drawn markers to the vision model.
pub fn prompt_hint(mode: AnnotateMode, region_count: usize) -> String {
    match mode {
        AnnotateMode::Grid => {
            "Note: A pixel coordinate grid overlay was added by the analysis tool \
             (lines at 20% intervals with x/y pixel labels). Use it to report precise positions; \
             it is not part of the original image."
                .to_string()
        }
        AnnotateMode::Regions => format!(
            "Note: {region_count} numbered Set-of-Mark region boxes ([1]..[{region_count}]) were \
             overlaid by the analysis tool on detected text regions. Reference elements by their \
             [N] badge number when helpful; the boxes are not part of the original image."
        ),
        AnnotateMode::Both => format!(
            "Note: A pixel coordinate grid and {region_count} numbered Set-of-Mark region boxes \
             ([1]..[{region_count}]) were overlaid by the analysis tool. Reference elements by [N] \
             badge number and pixel coordinates when helpful; these overlays are not part of the \
             original image."
        ),
    }
}

fn draw_coordinate_grid(canvas: &mut RgbaImage) {
    let (w, h) = canvas.dimensions();
    let line_color = Rgba([0, 210, 255, 160]);
    let divisions = 5u32; // lines at 20%, 40%, 60%, 80%

    for i in 1..divisions {
        let x = (u64::from(w) * u64::from(i) / u64::from(divisions)) as u32;
        if x < w {
            for y in 0..h {
                blend_pixel(canvas, x, y, line_color);
            }
            let label = x.to_string();
            draw_badge(
                canvas,
                x.saturating_add(2),
                2,
                &label,
                Rgba([15, 23, 42, 220]),
                Rgba([125, 249, 255, 255]),
            );
        }

        let y = (u64::from(h) * u64::from(i) / u64::from(divisions)) as u32;
        if y < h {
            for x in 0..w {
                blend_pixel(canvas, x, y, line_color);
            }
            let label = y.to_string();
            draw_badge(
                canvas,
                2,
                y.saturating_add(2),
                &label,
                Rgba([15, 23, 42, 220]),
                Rgba([125, 249, 255, 255]),
            );
        }
    }
}

fn draw_region_markers(canvas: &mut RgbaImage, regions: &[Region]) {
    let (w, h) = canvas.dimensions();
    for (idx, region) in regions.iter().enumerate() {
        let color = REGION_COLORS[idx % REGION_COLORS.len()];
        let x0 = region.bbox.x.min(w.saturating_sub(1));
        let y0 = region.bbox.y.min(h.saturating_sub(1));
        let x1 = region.bbox.x.saturating_add(region.bbox.width).min(w);
        let y1 = region.bbox.y.saturating_add(region.bbox.height).min(h);
        if x1 <= x0 || y1 <= y0 {
            continue;
        }
        draw_rect_outline(canvas, x0, y0, x1, y1, color, 2);

        let badge = (region.reading_order + 1).to_string();
        let badge_y = y0.saturating_sub(11);
        draw_badge(
            canvas,
            x0,
            badge_y,
            &badge,
            color,
            Rgba([255, 255, 255, 255]),
        );
    }
}

fn draw_rect_outline(
    canvas: &mut RgbaImage,
    x0: u32,
    y0: u32,
    x1: u32,
    y1: u32,
    color: Rgba<u8>,
    thickness: u32,
) {
    let (w, h) = canvas.dimensions();
    for t in 0..thickness {
        let top = y0.saturating_add(t).min(h.saturating_sub(1));
        let bottom = y1.saturating_sub(1 + t).max(y0);
        for x in x0..x1 {
            canvas.put_pixel(x, top, color);
            canvas.put_pixel(x, bottom, color);
        }
        let left = x0.saturating_add(t).min(w.saturating_sub(1));
        let right = x1.saturating_sub(1 + t).max(x0);
        for y in y0..y1 {
            canvas.put_pixel(left, y, color);
            canvas.put_pixel(right, y, color);
        }
    }
}

fn draw_badge(canvas: &mut RgbaImage, x: u32, y: u32, text: &str, bg: Rgba<u8>, fg: Rgba<u8>) {
    let (w, h) = canvas.dimensions();
    let chars: Vec<char> = text.chars().collect();
    if chars.is_empty() {
        return;
    }
    let glyph_w = 5u32;
    let glyph_h = 7u32;
    let spacing = 1u32;
    let pad = 2u32;
    let total_w = pad * 2 + (chars.len() as u32) * glyph_w + (chars.len() as u32 - 1) * spacing;
    let total_h = pad * 2 + glyph_h;

    let bx = x.min(w.saturating_sub(total_w));
    let by = y.min(h.saturating_sub(total_h));

    for py in by..by.saturating_add(total_h).min(h) {
        for px in bx..bx.saturating_add(total_w).min(w) {
            blend_pixel(canvas, px, py, bg);
        }
    }

    let mut cx = bx.saturating_add(pad);
    let cy = by.saturating_add(pad);
    for ch in chars {
        let glyph = glyph_5x7(ch);
        for (row, &bits) in glyph.iter().enumerate() {
            let py = cy.saturating_add(row as u32);
            if py >= h {
                continue;
            }
            for col in 0..5u32 {
                if (bits & (1 << (4 - col))) != 0 {
                    let px = cx.saturating_add(col);
                    if px < w {
                        canvas.put_pixel(px, py, fg);
                    }
                }
            }
        }
        cx = cx.saturating_add(glyph_w + spacing);
    }
}

fn blend_pixel(canvas: &mut RgbaImage, x: u32, y: u32, src: Rgba<u8>) {
    let dst = canvas.get_pixel(x, y).0;
    let a = u32::from(src[3]);
    if a == 255 {
        canvas.put_pixel(x, y, src);
        return;
    }
    let inv = 255 - a;
    let out = Rgba([
        ((u32::from(src[0]) * a + u32::from(dst[0]) * inv) / 255) as u8,
        ((u32::from(src[1]) * a + u32::from(dst[1]) * inv) / 255) as u8,
        ((u32::from(src[2]) * a + u32::from(dst[2]) * inv) / 255) as u8,
        255,
    ]);
    canvas.put_pixel(x, y, out);
}

/// Minimal 5x7 bitmap font for digits and punctuation used in SoM badges and rulers.
fn glyph_5x7(ch: char) -> [u8; 7] {
    match ch {
        '0' => [0x0E, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0E],
        '1' => [0x04, 0x0C, 0x04, 0x04, 0x04, 0x04, 0x0E],
        '2' => [0x0E, 0x11, 0x01, 0x02, 0x04, 0x08, 0x1F],
        '3' => [0x1F, 0x02, 0x04, 0x02, 0x01, 0x11, 0x0E],
        '4' => [0x02, 0x06, 0x0A, 0x12, 0x1F, 0x02, 0x02],
        '5' => [0x1F, 0x10, 0x1E, 0x01, 0x01, 0x11, 0x0E],
        '6' => [0x06, 0x08, 0x10, 0x1E, 0x11, 0x11, 0x0E],
        '7' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08],
        '8' => [0x0E, 0x11, 0x11, 0x0E, 0x11, 0x11, 0x0E],
        '9' => [0x0E, 0x11, 0x11, 0x0F, 0x01, 0x02, 0x0C],
        '#' => [0x0A, 0x0A, 0x1F, 0x0A, 0x1F, 0x0A, 0x0A],
        '-' => [0x00, 0x00, 0x00, 0x1F, 0x00, 0x00, 0x00],
        _ => [0x00; 7],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::report::{Bbox, Norm};

    #[test]
    fn annotate_grid_and_regions_modifies_copy_without_panicking() {
        let base =
            DynamicImage::ImageRgba8(RgbaImage::from_pixel(200, 100, Rgba([255, 255, 255, 255])));
        let region = Region {
            id: 1,
            kind: "text",
            position: "top-left".to_string(),
            bbox: Bbox {
                x: 10,
                y: 20,
                width: 60,
                height: 24,
                normalized: Norm {
                    x: 0.05,
                    y: 0.2,
                    width: 0.3,
                    height: 0.24,
                },
            },
            content: "Submit".to_string(),
            confidence: Some(95.0),
            reading_order: 0,
            block: 1,
            contrast: None,
        };
        let out = render(&base, &[region], AnnotateMode::Both);
        assert_eq!(out.width(), 200);
        assert_eq!(out.height(), 100);
        // Box border pixel at (10, 20) should be painted red.
        assert_eq!(out.to_rgba8().get_pixel(10, 20).0, [220, 38, 38, 255]);
        // Grid line at 20% width (x=40) should differ from pure white.
        assert_ne!(out.to_rgba8().get_pixel(40, 80).0, [255, 255, 255, 255]);
    }
}
