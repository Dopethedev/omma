//! Deterministic comparison of two images: pixel deltas, changed bounding
//! boxes, colour/grid shifts, OCR text diffs, and optional vision comparison.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::time::Instant;

use image::{DynamicImage, GenericImageView, Rgba, RgbaImage};

use crate::analysis::{self, PreparedInput, colors, layout, ocr, perceptual};
use crate::config::{Config, VisionDiffMode};
use crate::error::{Error, Result};
use crate::input;
use crate::report::{
    Bbox, ChangedRegion, ColorDiff, DiffProcessing, DiffReport, DiffStages, Ocr, OcrBlockChange,
    OcrDiff, PixelDiff, SCHEMA_VERSION, Tool, Warning, Word,
};
use crate::vision;

pub const DEFAULT_THRESHOLD: f64 = 0.04;
const MAX_CHANGED_REGIONS: usize = 64;
const MAX_LCS_LINES: usize = 400;

#[derive(Debug, Clone)]
pub enum DiffSource {
    Path(String),
    Inline {
        bytes: Vec<u8>,
        declared_mime: Option<String>,
    },
}

#[derive(Debug, Clone)]
pub struct DiffOptions {
    pub ocr: bool,
    pub threshold: f64,
    pub ask: Option<String>,
    pub region: Option<String>,
    pub redact: Vec<String>,
    pub redact_auto: bool,
    pub allowed_directories: Vec<PathBuf>,
    pub diff_image: Option<PathBuf>,
    pub vision_mode: Option<VisionDiffMode>,
}

impl Default for DiffOptions {
    fn default() -> Self {
        DiffOptions {
            ocr: true,
            threshold: DEFAULT_THRESHOLD,
            ask: None,
            region: None,
            redact: Vec::new(),
            redact_auto: false,
            allowed_directories: Vec::new(),
            diff_image: None,
            vision_mode: None,
        }
    }
}

pub fn run_paths(
    before: &str,
    after: &str,
    config: &Config,
    options: &DiffOptions,
) -> Result<DiffReport> {
    run(
        DiffSource::Path(before.to_string()),
        DiffSource::Path(after.to_string()),
        config,
        options,
    )
}

pub fn run(
    before: DiffSource,
    after: DiffSource,
    config: &Config,
    options: &DiffOptions,
) -> Result<DiffReport> {
    if !options.threshold.is_finite() || !(0.0..=1.0).contains(&options.threshold) {
        return Err(Error::Usage(format!(
            "threshold must be between 0.0 and 1.0, got {}",
            options.threshold
        )));
    }

    let started = Instant::now();
    let mut warnings = Vec::new();

    let before_prep = load_and_prepare(before, config, options)?;
    let after_prep = load_and_prepare(after, config, options)?;

    let decode_ms = before_prep.decode_ms + after_prep.decode_ms;
    for w in before_prep.warnings {
        warnings.push(Warning {
            code: w.code,
            message: format!("before: {}", w.message),
        });
    }
    for w in after_prep.warnings {
        warnings.push(Warning {
            code: w.code,
            message: format!("after: {}", w.message),
        });
    }

    let before_img = &before_prep.decoded.image;
    let after_img = &after_prep.decoded.image;
    let (bw, bh) = before_img.dimensions();
    let (aw, ah) = after_img.dimensions();
    let dimensions_match = bw == aw && bh == ah;
    let union_w = bw.max(aw);
    let union_h = bh.max(ah);

    // Pixel diff, perceptual similarity & changed bounding boxes.
    let pixel_started = Instant::now();
    let before_rgba = before_img.to_rgba8();
    let after_rgba = after_img.to_rgba8();
    let phash_distance =
        perceptual::hamming_distance(&before_prep.meta.phash, &after_prep.meta.phash);
    let (mut pixel_diff, region_warning) =
        compute_pixel_diff(&before_rgba, &after_rgba, options.threshold, phash_distance);
    if let Some(warning) = region_warning {
        warnings.push(warning);
    }
    let pixel_diff_ms = pixel_started.elapsed().as_millis() as u64;

    if let Some(diff_path) = &options.diff_image {
        let rendered = render_diff_image(&before_rgba, &after_rgba, options.threshold);
        let bytes = input::encode_png(&DynamicImage::ImageRgba8(rendered)).map_err(|msg| {
            Error::Output {
                path: diff_path.clone(),
                source: std::io::Error::other(msg),
            }
        })?;
        std::fs::write(diff_path, bytes).map_err(|source| Error::Output {
            path: diff_path.clone(),
            source,
        })?;
    }

    // Colour & grid diff.
    let color_started = Instant::now();
    let before_colors = colors::analyze(before_img, config);
    let after_colors = colors::analyze(after_img, config);
    if let Some(w) = before_colors.warning.clone() {
        warnings.push(Warning {
            code: w.code,
            message: format!("before: {}", w.message),
        });
    }
    if let Some(w) = after_colors.warning.clone() {
        warnings.push(Warning {
            code: w.code,
            message: format!("after: {}", w.message),
        });
    }
    let color_diff = compute_color_diff(&before_colors, &after_colors);
    let colors_ms = color_started.elapsed().as_millis() as u64;

    // Optional OCR diff.
    let ocr_started = Instant::now();
    let ocr_diff = if options.ocr {
        let before_ocr = before_prep
            .reused_ocr
            .unwrap_or_else(|| ocr::analyze(before_img, config));
        let after_ocr = after_prep
            .reused_ocr
            .unwrap_or_else(|| ocr::analyze(after_img, config));
        for w in before_ocr.warnings {
            warnings.push(Warning {
                code: w.code,
                message: format!("before: {}", w.message),
            });
        }
        for w in after_ocr.warnings {
            warnings.push(Warning {
                code: w.code,
                message: format!("after: {}", w.message),
            });
        }
        match (before_ocr.ocr, after_ocr.ocr) {
            (Some(b), Some(a)) => {
                annotate_region_text(&mut pixel_diff.changed_regions, &b.words, &a.words);
                Some(compute_ocr_diff(&b, &a, union_w, union_h))
            }
            _ => None,
        }
    } else {
        None
    };
    let ocr_ms = ocr_started.elapsed().as_millis() as u64;

    // Optional vision diff (side-by-side composite or separate full-res images).
    let vision_started = Instant::now();
    let vision_mode = options.vision_mode.unwrap_or(config.vision.diff_mode);
    let vision_out = match &options.ask {
        Some(question) => {
            let result = match vision_mode {
                VisionDiffMode::SideBySide => {
                    let composite =
                        build_side_by_side(&before_rgba, &after_rgba, config.max_alloc_bytes());
                    let framed = format!(
                        "Compare the BEFORE image (left) and AFTER image (right). {question}"
                    );
                    vision::ask(&composite, &framed, &config.vision)
                }
                VisionDiffMode::Separate => {
                    let framed = format!(
                        "Compare the BEFORE image (first) and AFTER image (second). {question}"
                    );
                    vision::ask_many(&[before_img, after_img], &framed, &config.vision)
                }
            };
            match result {
                Ok(mut out) => {
                    out.duration_ms = vision_started.elapsed().as_millis() as u64;
                    Some(out)
                }
                Err(err) => {
                    warnings.push(Warning {
                        code: err.code,
                        message: err.message,
                    });
                    None
                }
            }
        }
        None => None,
    };
    let vision_ms = vision_started.elapsed().as_millis() as u64;

    let identical = dimensions_match && pixel_diff.changed_pixels == 0;

    Ok(DiffReport {
        schema_version: SCHEMA_VERSION,
        tool: Tool {
            name: "omma",
            version: env!("CARGO_PKG_VERSION"),
        },
        before: before_prep.meta,
        after: after_prep.meta,
        region: before_prep.decoded.region.or(after_prep.decoded.region),
        before_redactions: before_prep.redactions,
        after_redactions: after_prep.redactions,
        identical,
        dimensions_match,
        pixel_diff,
        color_diff,
        ocr_diff,
        vision: vision_out,
        warnings,
        processing: DiffProcessing {
            duration_ms: started.elapsed().as_millis() as u64,
            stages: DiffStages {
                decode: decode_ms,
                pixel_diff: pixel_diff_ms,
                colors: colors_ms,
                ocr: ocr_ms,
                vision: vision_ms,
            },
        },
    })
}

fn load_and_prepare(
    source: DiffSource,
    config: &Config,
    options: &DiffOptions,
) -> Result<PreparedInput> {
    let (label, bytes, file_size, declared_mime) = match source {
        DiffSource::Path(path) => {
            let (bytes, size) = input::read_bytes(
                &path,
                config.max_file_size_bytes(),
                &options.allowed_directories,
            )?;
            (path, bytes, size, None)
        }
        DiffSource::Inline {
            bytes,
            declared_mime,
        } => {
            let size = bytes.len() as u64;
            let limit = config.max_file_size_bytes();
            if size == 0 {
                return Err(Error::EmptyInput);
            }
            if size > limit {
                return Err(Error::TooLarge { size, limit });
            }
            ("inline".to_string(), bytes, size, declared_mime)
        }
    };

    analysis::prepare_bytes(
        &label,
        bytes,
        file_size,
        config,
        declared_mime.as_deref(),
        options.region.as_deref(),
        &options.redact,
        options.redact_auto,
        None,
        None,
    )
}

fn channel_threshold(threshold: f64) -> u8 {
    (threshold * 255.0).round().clamp(0.0, 255.0) as u8
}

fn pixel_delta(before: Option<Rgba<u8>>, after: Option<Rgba<u8>>) -> (u8, f64) {
    match (before, after) {
        (Some(a), Some(b)) => {
            let dr = a.0[0].abs_diff(b.0[0]);
            let dg = a.0[1].abs_diff(b.0[1]);
            let db = a.0[2].abs_diff(b.0[2]);
            let da = a.0[3].abs_diff(b.0[3]);
            let max_diff = dr.max(dg).max(db).max(da);
            let sq = (f64::from(dr).powi(2)
                + f64::from(dg).powi(2)
                + f64::from(db).powi(2)
                + f64::from(da).powi(2))
                / (4.0 * 255.0 * 255.0);
            (max_diff, sq)
        }
        _ => (255, 1.0),
    }
}

fn compute_pixel_diff(
    before: &RgbaImage,
    after: &RgbaImage,
    threshold: f64,
    phash_distance: u32,
) -> (PixelDiff, Option<Warning>) {
    let (bw, bh) = before.dimensions();
    let (aw, ah) = after.dimensions();
    let union_w = bw.max(aw);
    let union_h = bh.max(ah);
    let total_pixels = u64::from(union_w) * u64::from(union_h);
    let tol = channel_threshold(threshold);

    let tile_size: u32 = if union_w.min(union_h) < 128 { 8 } else { 16 };
    let tiles_x = union_w.div_ceil(tile_size) as usize;
    let tiles_y = union_h.div_ceil(tile_size) as usize;
    let mut dirty = vec![false; tiles_x * tiles_y];

    let mut changed_pixels = 0u64;
    let mut sq_sum = 0.0f64;

    for y in 0..union_h {
        let ty = (y / tile_size) as usize;
        for x in 0..union_w {
            let bp = (x < bw && y < bh).then(|| *before.get_pixel(x, y));
            let ap = (x < aw && y < ah).then(|| *after.get_pixel(x, y));
            let (max_diff, sq) = pixel_delta(bp, ap);
            sq_sum += sq;
            if max_diff > tol {
                changed_pixels += 1;
                let tx = (x / tile_size) as usize;
                dirty[ty * tiles_x + tx] = true;
            }
        }
    }

    let (mut changed_regions, truncated) = extract_changed_regions(
        before, after, &dirty, tiles_x, tiles_y, tile_size, union_w, union_h, tol,
    );
    for (idx, region) in changed_regions.iter_mut().enumerate() {
        region.id = (idx + 1) as u32;
    }

    let warning = truncated.then(|| Warning {
        code: "diff_regions_truncated",
        message: format!(
            "more than {MAX_CHANGED_REGIONS} changed regions detected; keeping the largest {MAX_CHANGED_REGIONS}"
        ),
    });

    let rmse = if total_pixels == 0 {
        0.0
    } else {
        round4((sq_sum / total_pixels as f64).sqrt())
    };
    let changed_percentage = if total_pixels == 0 {
        0.0
    } else {
        round4(changed_pixels as f64 * 100.0 / total_pixels as f64)
    };

    let ssim = perceptual::ssim(before, after);

    (
        PixelDiff {
            threshold: round4(threshold),
            changed_pixels,
            total_pixels,
            changed_percentage,
            rmse,
            ssim,
            phash_distance,
            changed_regions,
        },
        warning,
    )
}

#[allow(clippy::too_many_arguments)]
fn extract_changed_regions(
    before: &RgbaImage,
    after: &RgbaImage,
    dirty: &[bool],
    tiles_x: usize,
    tiles_y: usize,
    tile_size: u32,
    union_w: u32,
    union_h: u32,
    tol: u8,
) -> (Vec<ChangedRegion>, bool) {
    let mut visited = vec![false; dirty.len()];
    let mut regions = Vec::new();
    let (bw, bh) = before.dimensions();
    let (aw, ah) = after.dimensions();

    for start_y in 0..tiles_y {
        for start_x in 0..tiles_x {
            let start_idx = start_y * tiles_x + start_x;
            if !dirty[start_idx] || visited[start_idx] {
                continue;
            }

            let mut queue = VecDeque::new();
            let mut component_tiles = Vec::new();
            visited[start_idx] = true;
            queue.push_back((start_x, start_y));

            while let Some((tx, ty)) = queue.pop_front() {
                component_tiles.push((tx, ty));
                for dy in -1isize..=1 {
                    for dx in -1isize..=1 {
                        if dx == 0 && dy == 0 {
                            continue;
                        }
                        let nx = tx as isize + dx;
                        let ny = ty as isize + dy;
                        if nx < 0 || ny < 0 || nx >= tiles_x as isize || ny >= tiles_y as isize {
                            continue;
                        }
                        let (nx, ny) = (nx as usize, ny as usize);
                        let n_idx = ny * tiles_x + nx;
                        if dirty[n_idx] && !visited[n_idx] {
                            visited[n_idx] = true;
                            queue.push_back((nx, ny));
                        }
                    }
                }
            }

            // Tight-fit the bounding box to actual changed pixels inside these tiles.
            let mut min_x = u32::MAX;
            let mut min_y = u32::MAX;
            let mut max_x = 0u32;
            let mut max_y = 0u32;
            let mut reg_changed = 0u64;

            for &(tx, ty) in &component_tiles {
                let x0 = (tx as u32) * tile_size;
                let y0 = (ty as u32) * tile_size;
                let x1 = (x0 + tile_size).min(union_w);
                let y1 = (y0 + tile_size).min(union_h);
                for y in y0..y1 {
                    for x in x0..x1 {
                        let bp = (x < bw && y < bh).then(|| *before.get_pixel(x, y));
                        let ap = (x < aw && y < ah).then(|| *after.get_pixel(x, y));
                        let (diff, _) = pixel_delta(bp, ap);
                        if diff > tol {
                            reg_changed += 1;
                            min_x = min_x.min(x);
                            min_y = min_y.min(y);
                            max_x = max_x.max(x);
                            max_y = max_y.max(y);
                        }
                    }
                }
            }

            if reg_changed == 0 || min_x > max_x || min_y > max_y {
                continue;
            }

            let width = max_x - min_x + 1;
            let height = max_y - min_y + 1;
            let area = u64::from(width) * u64::from(height);
            let bbox = ocr::bbox(min_x, min_y, width, height, union_w, union_h);
            let center_x = bbox.normalized.x + bbox.normalized.width / 2.0;
            let center_y = bbox.normalized.y + bbox.normalized.height / 2.0;

            regions.push(ChangedRegion {
                id: 0,
                position: layout::position_label(center_x, center_y).to_string(),
                bbox,
                changed_pixels: reg_changed,
                changed_percentage: round4(reg_changed as f64 * 100.0 / area.max(1) as f64),
                before_avg_hex: avg_hex_in_box(before, min_x, min_y, width, height),
                after_avg_hex: avg_hex_in_box(after, min_x, min_y, width, height),
                before_text: None,
                after_text: None,
            });
        }
    }

    let truncated = regions.len() > MAX_CHANGED_REGIONS;
    if truncated {
        regions.sort_by_key(|a| std::cmp::Reverse(a.changed_pixels));
        regions.truncate(MAX_CHANGED_REGIONS);
    }
    regions.sort_by(|a, b| {
        a.bbox
            .y
            .cmp(&b.bbox.y)
            .then_with(|| a.bbox.x.cmp(&b.bbox.x))
    });
    (regions, truncated)
}

fn avg_hex_in_box(img: &RgbaImage, x: u32, y: u32, width: u32, height: u32) -> Option<String> {
    let (iw, ih) = img.dimensions();
    let x1 = x.saturating_add(width).min(iw);
    let y1 = y.saturating_add(height).min(ih);
    if x >= x1 || y >= y1 {
        return None;
    }
    let mut sum = [0u64; 3];
    let mut count = 0u64;
    for py in y..y1 {
        for px in x..x1 {
            let [r, g, b, a] = img.get_pixel(px, py).0;
            if a < colors::ALPHA_THRESHOLD {
                continue;
            }
            let [cr, cg, cb] = if a == 255 {
                [r, g, b]
            } else {
                let alpha = u32::from(a);
                let blend =
                    |c: u8| -> u8 { ((u32::from(c) * alpha + 255 * (255 - alpha)) / 255) as u8 };
                [blend(r), blend(g), blend(b)]
            };
            sum[0] += u64::from(cr);
            sum[1] += u64::from(cg);
            sum[2] += u64::from(cb);
            count += 1;
        }
    }
    if count == 0 {
        return None;
    }
    Some(colors::hex([
        (sum[0] / count) as u8,
        (sum[1] / count) as u8,
        (sum[2] / count) as u8,
    ]))
}

fn compute_color_diff(before: &colors::ColorsResult, after: &colors::ColorsResult) -> ColorDiff {
    let grid_w = before.grid.width;
    let grid_h = before.grid.height;
    let total_cells = u64::from(grid_w) * u64::from(grid_h);
    let mut changed = 0u64;
    for (row_b, row_a) in before.grid.cells.iter().zip(after.grid.cells.iter()) {
        for (cell_b, cell_a) in row_b.iter().zip(row_a.iter()) {
            if cell_b != cell_a {
                changed += 1;
            }
        }
    }

    ColorDiff {
        before_average_hex: colors::hex(before.colors.average_rgb),
        after_average_hex: colors::hex(after.colors.average_rgb),
        brightness_delta: round4(after.colors.brightness - before.colors.brightness),
        saturation_delta: round4(after.colors.saturation - before.colors.saturation),
        grid_width: grid_w,
        grid_height: grid_h,
        grid_cells_changed: changed,
        grid_changed_percentage: if total_cells == 0 {
            0.0
        } else {
            round4(changed as f64 * 100.0 / total_cells as f64)
        },
    }
}

fn annotate_region_text(
    regions: &mut [ChangedRegion],
    before_words: &[Word],
    after_words: &[Word],
) {
    for region in regions {
        let b_text = words_in_box(before_words, &region.bbox);
        let a_text = words_in_box(after_words, &region.bbox);
        region.before_text = (!b_text.is_empty()).then_some(b_text);
        region.after_text = (!a_text.is_empty()).then_some(a_text);
    }
}

fn words_in_box(words: &[Word], bbox: &Bbox) -> String {
    let mut matched: Vec<&Word> = words
        .iter()
        .filter(|word| {
            let cx = word.bbox.x + word.bbox.width / 2;
            let cy = word.bbox.y + word.bbox.height / 2;
            cx >= bbox.x.saturating_sub(2)
                && cx <= bbox.x.saturating_add(bbox.width).saturating_add(2)
                && cy >= bbox.y.saturating_sub(2)
                && cy <= bbox.y.saturating_add(bbox.height).saturating_add(2)
        })
        .collect();
    matched.sort_by(|a, b| {
        a.block
            .cmp(&b.block)
            .then_with(|| a.paragraph.cmp(&b.paragraph))
            .then_with(|| a.line.cmp(&b.line))
            .then_with(|| a.bbox.x.cmp(&b.bbox.x))
    });
    matched
        .into_iter()
        .map(|w| w.text.as_str())
        .collect::<Vec<_>>()
        .join(" ")
}

fn compute_ocr_diff(before: &Ocr, after: &Ocr, union_w: u32, union_h: u32) -> OcrDiff {
    let before_lines: Vec<&str> = before
        .text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    let after_lines: Vec<&str> = after
        .text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();

    let (removed_lines, added_lines) = diff_lines(&before_lines, &after_lines);
    let changed_blocks = diff_blocks(&before.blocks, &after.blocks, union_w, union_h);

    OcrDiff {
        available: true,
        untrusted: true,
        before_text: before.text.clone(),
        after_text: after.text.clone(),
        text_changed: before.text != after.text,
        before_confidence: before.confidence,
        after_confidence: after.confidence,
        added_lines,
        removed_lines,
        changed_blocks,
    }
}

fn diff_lines(before: &[&str], after: &[&str]) -> (Vec<String>, Vec<String>) {
    if before.len() > MAX_LCS_LINES || after.len() > MAX_LCS_LINES {
        use std::collections::HashMap;
        let mut after_counts: HashMap<&str, usize> = HashMap::new();
        for &line in after {
            *after_counts.entry(line).or_insert(0) += 1;
        }
        let mut removed = Vec::new();
        for &line in before {
            if let Some(count) = after_counts.get_mut(line)
                && *count > 0
            {
                *count -= 1;
            } else {
                removed.push(line.to_string());
            }
        }
        let mut before_counts: HashMap<&str, usize> = HashMap::new();
        for &line in before {
            *before_counts.entry(line).or_insert(0) += 1;
        }
        let mut added = Vec::new();
        for &line in after {
            if let Some(count) = before_counts.get_mut(line)
                && *count > 0
            {
                *count -= 1;
            } else {
                added.push(line.to_string());
            }
        }
        return (removed, added);
    }

    let n = before.len();
    let m = after.len();
    let mut dp = vec![vec![0usize; m + 1]; n + 1];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            dp[i][j] = if before[i] == after[j] {
                1 + dp[i + 1][j + 1]
            } else {
                dp[i + 1][j].max(dp[i][j + 1])
            };
        }
    }

    let mut removed = Vec::new();
    let mut added = Vec::new();
    let (mut i, mut j) = (0, 0);
    while i < n && j < m {
        if before[i] == after[j] {
            i += 1;
            j += 1;
        } else if dp[i + 1][j] >= dp[i][j + 1] {
            removed.push(before[i].to_string());
            i += 1;
        } else {
            added.push(after[j].to_string());
            j += 1;
        }
    }
    while i < n {
        removed.push(before[i].to_string());
        i += 1;
    }
    while j < m {
        added.push(after[j].to_string());
        j += 1;
    }
    (removed, added)
}

fn diff_blocks(
    before: &[crate::report::Block],
    after: &[crate::report::Block],
    union_w: u32,
    union_h: u32,
) -> Vec<OcrBlockChange> {
    let mut matched_before = vec![false; before.len()];
    let mut matched_after = vec![false; after.len()];
    let mut changes = Vec::new();

    // 1. Exact text matches (unchanged or moved).
    for (bi, b) in before.iter().enumerate() {
        let mut best_idx = None;
        let mut best_dist = i64::MAX;
        for (ai, a) in after.iter().enumerate() {
            if matched_after[ai] || b.text != a.text {
                continue;
            }
            let dist = (i64::from(b.bbox.x) - i64::from(a.bbox.x)).abs()
                + (i64::from(b.bbox.y) - i64::from(a.bbox.y)).abs();
            if dist < best_dist {
                best_dist = dist;
                best_idx = Some(ai);
            }
        }
        if let Some(ai) = best_idx {
            matched_before[bi] = true;
            matched_after[ai] = true;
            if best_dist > 4 {
                let a = &after[ai];
                let bbox = ocr::bbox(
                    a.bbox.x,
                    a.bbox.y,
                    a.bbox.width,
                    a.bbox.height,
                    union_w,
                    union_h,
                );
                changes.push(OcrBlockChange {
                    status: "moved",
                    position: position_of(&bbox),
                    bbox,
                    before_text: Some(b.text.clone()),
                    after_text: Some(a.text.clone()),
                });
            }
        }
    }

    // 2. Overlapping boxes whose text changed.
    for (bi, b) in before.iter().enumerate() {
        if matched_before[bi] {
            continue;
        }
        let mut best_idx = None;
        let mut best_iou = 0.2f64;
        for (ai, a) in after.iter().enumerate() {
            if matched_after[ai] {
                continue;
            }
            let iou = box_iou(&b.bbox, &a.bbox);
            if iou >= best_iou {
                best_iou = iou;
                best_idx = Some(ai);
            }
        }
        if let Some(ai) = best_idx {
            matched_before[bi] = true;
            matched_after[ai] = true;
            let a = &after[ai];
            let ux = b.bbox.x.min(a.bbox.x);
            let uy = b.bbox.y.min(a.bbox.y);
            let ux2 = (b.bbox.x + b.bbox.width).max(a.bbox.x + a.bbox.width);
            let uy2 = (b.bbox.y + b.bbox.height).max(a.bbox.y + a.bbox.height);
            let bbox = ocr::bbox(ux, uy, ux2 - ux, uy2 - uy, union_w, union_h);
            changes.push(OcrBlockChange {
                status: "modified",
                position: position_of(&bbox),
                bbox,
                before_text: Some(b.text.clone()),
                after_text: Some(a.text.clone()),
            });
        }
    }

    // 3. Remaining removed / added blocks (normalized to the union frame).
    for (bi, b) in before.iter().enumerate() {
        if !matched_before[bi] {
            let bbox = ocr::bbox(
                b.bbox.x,
                b.bbox.y,
                b.bbox.width,
                b.bbox.height,
                union_w,
                union_h,
            );
            changes.push(OcrBlockChange {
                status: "removed",
                position: position_of(&bbox),
                bbox,
                before_text: Some(b.text.clone()),
                after_text: None,
            });
        }
    }
    for (ai, a) in after.iter().enumerate() {
        if !matched_after[ai] {
            let bbox = ocr::bbox(
                a.bbox.x,
                a.bbox.y,
                a.bbox.width,
                a.bbox.height,
                union_w,
                union_h,
            );
            changes.push(OcrBlockChange {
                status: "added",
                position: position_of(&bbox),
                bbox,
                before_text: None,
                after_text: Some(a.text.clone()),
            });
        }
    }

    changes.sort_by(|a, b| {
        a.bbox
            .y
            .cmp(&b.bbox.y)
            .then_with(|| a.bbox.x.cmp(&b.bbox.x))
    });
    changes
}

fn position_of(bbox: &Bbox) -> String {
    let cx = bbox.normalized.x + bbox.normalized.width / 2.0;
    let cy = bbox.normalized.y + bbox.normalized.height / 2.0;
    layout::position_label(cx, cy).to_string()
}

fn box_iou(a: &Bbox, b: &Bbox) -> f64 {
    let ax2 = a.x + a.width;
    let ay2 = a.y + a.height;
    let bx2 = b.x + b.width;
    let by2 = b.y + b.height;

    let ix1 = a.x.max(b.x);
    let iy1 = a.y.max(b.y);
    let ix2 = ax2.min(bx2);
    let iy2 = ay2.min(by2);
    if ix2 <= ix1 || iy2 <= iy1 {
        return 0.0;
    }
    let inter = f64::from(ix2 - ix1) * f64::from(iy2 - iy1);
    let area_a = f64::from(a.width) * f64::from(a.height);
    let area_b = f64::from(b.width) * f64::from(b.height);
    let union = area_a + area_b - inter;
    if union <= 0.0 { 0.0 } else { inter / union }
}

/// Visual diff PNG: unchanged pixels dimmed, changed pixels highlighted red.
pub fn render_diff_image(before: &RgbaImage, after: &RgbaImage, threshold: f64) -> RgbaImage {
    let (bw, bh) = before.dimensions();
    let (aw, ah) = after.dimensions();
    let union_w = bw.max(aw);
    let union_h = bh.max(ah);
    let tol = channel_threshold(threshold);
    let mut out = RgbaImage::new(union_w, union_h);

    for y in 0..union_h {
        for x in 0..union_w {
            let bp = (x < bw && y < bh).then(|| *before.get_pixel(x, y));
            let ap = (x < aw && y < ah).then(|| *after.get_pixel(x, y));
            let (diff, _) = pixel_delta(bp, ap);
            let pixel = if diff > tol {
                Rgba([239, 68, 68, 255])
            } else if let Some(Rgba([r, g, b, _])) = ap.or(bp) {
                // Dim unchanged context toward light neutral grey so red pops.
                let dim = |c: u8| -> u8 { ((u16::from(c) + 240 * 2) / 3) as u8 };
                Rgba([dim(r), dim(g), dim(b), 255])
            } else {
                Rgba([240, 240, 240, 255])
            };
            out.put_pixel(x, y, pixel);
        }
    }
    out
}

fn build_side_by_side(before: &RgbaImage, after: &RgbaImage, max_alloc_bytes: u64) -> DynamicImage {
    let divider = 4u32;
    let (mut b_img, mut a_img) = (None::<RgbaImage>, None::<RgbaImage>);
    let (bw, bh) = before.dimensions();
    let (aw, ah) = after.dimensions();
    let needed = u64::from(bw)
        .saturating_add(u64::from(divider))
        .saturating_add(u64::from(aw))
        .saturating_mul(u64::from(bh.max(ah)))
        .saturating_mul(4);
    if needed > max_alloc_bytes && needed > 0 {
        let scale = (max_alloc_bytes as f64 / needed as f64).sqrt().min(1.0);
        let nbw = ((bw as f64 * scale).floor() as u32).max(1);
        let nbh = ((bh as f64 * scale).floor() as u32).max(1);
        let naw = ((aw as f64 * scale).floor() as u32).max(1);
        let nah = ((ah as f64 * scale).floor() as u32).max(1);
        b_img = Some(image::imageops::resize(
            before,
            nbw,
            nbh,
            image::imageops::FilterType::Triangle,
        ));
        a_img = Some(image::imageops::resize(
            after,
            naw,
            nah,
            image::imageops::FilterType::Triangle,
        ));
    }
    let before = b_img.as_ref().unwrap_or(before);
    let after = a_img.as_ref().unwrap_or(after);
    let (bw, bh) = before.dimensions();
    let (aw, ah) = after.dimensions();
    let total_w = bw.saturating_add(divider).saturating_add(aw);
    let total_h = bh.max(ah);
    let mut canvas = RgbaImage::from_pixel(total_w, total_h, Rgba([48, 48, 48, 255]));
    image::imageops::replace(&mut canvas, before, 0, 0);
    image::imageops::replace(&mut canvas, after, i64::from(bw.saturating_add(divider)), 0);
    DynamicImage::ImageRgba8(canvas)
}

fn round4(value: f64) -> f64 {
    (value * 10_000.0).round() / 10_000.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identical_images_report_zero_changed_pixels() {
        let a = RgbaImage::from_pixel(32, 32, Rgba([10, 20, 30, 255]));
        let b = a.clone();
        let (diff, warn) = compute_pixel_diff(&a, &b, 0.0, 0);
        assert!(warn.is_none());
        assert_eq!(diff.changed_pixels, 0);
        assert_eq!(diff.changed_percentage, 0.0);
        assert_eq!(diff.rmse, 0.0);
        assert!((diff.ssim - 1.0).abs() < 1e-6);
        assert_eq!(diff.phash_distance, 0);
        assert!(diff.changed_regions.is_empty());
    }

    #[test]
    fn single_changed_patch_produces_one_tight_region() {
        let a = RgbaImage::from_pixel(64, 64, Rgba([255, 255, 255, 255]));
        let mut b = a.clone();
        for y in 40..50 {
            for x in 42..58 {
                b.put_pixel(x, y, Rgba([220, 30, 30, 255]));
            }
        }
        let (diff, _) = compute_pixel_diff(&a, &b, 0.04, 5);
        assert_eq!(diff.changed_pixels, 160);
        assert_eq!(diff.changed_regions.len(), 1);
        let region = &diff.changed_regions[0];
        assert_eq!(region.bbox.x, 42);
        assert_eq!(region.bbox.y, 40);
        assert_eq!(region.bbox.width, 16);
        assert_eq!(region.bbox.height, 10);
        assert_eq!(region.position, "bottom-right");
        assert_eq!(region.before_avg_hex.as_deref(), Some("#ffffff"));
        assert_eq!(region.after_avg_hex.as_deref(), Some("#dc1e1e"));
    }

    #[test]
    fn line_diff_reports_added_and_removed_lines() {
        let (removed, added) = diff_lines(
            &["Header", "Save", "Footer"],
            &["Header", "Error!", "Footer"],
        );
        assert_eq!(removed, vec!["Save"]);
        assert_eq!(added, vec!["Error!"]);
    }

    #[test]
    fn words_in_box_preserves_reading_order_across_minor_y_jitter() {
        let make = |text: &str, x: u32, y: u32| Word {
            text: text.to_string(),
            confidence: 95.0,
            bbox: ocr::bbox(x, y, 20, 12, 200, 100),
            block: 1,
            paragraph: 1,
            line: 1,
        };
        let words = vec![
            make("The", 10, 20),
            make("cat", 40, 23),
            make("jumped", 70, 21),
        ];
        let region = ocr::bbox(0, 0, 200, 100, 200, 100);
        assert_eq!(words_in_box(&words, &region), "The cat jumped");
    }

    #[test]
    fn avg_hex_in_box_ignores_fully_transparent_pixels() {
        let mut img = RgbaImage::from_pixel(10, 10, Rgba([0, 0, 0, 0]));
        for x in 0..5 {
            img.put_pixel(x, 0, Rgba([200, 40, 20, 255]));
        }
        assert_eq!(
            avg_hex_in_box(&img, 0, 0, 10, 10).as_deref(),
            Some("#c82814")
        );
        let all_clear = RgbaImage::from_pixel(4, 4, Rgba([0, 0, 0, 0]));
        assert_eq!(avg_hex_in_box(&all_clear, 0, 0, 4, 4), None);
    }

    #[test]
    fn large_line_diff_fallback_tracks_duplicate_line_counts() {
        let mut before = vec!["OK"; MAX_LCS_LINES + 5];
        let after = vec!["OK"; MAX_LCS_LINES + 2];
        before.push("OnlyBefore");
        let (removed, added) = diff_lines(&before, &after);
        assert_eq!(removed.iter().filter(|l| l.as_str() == "OK").count(), 3);
        assert!(removed.contains(&"OnlyBefore".to_string()));
        assert!(added.is_empty());
    }
}
