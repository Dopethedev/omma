//! Human output. Keeps the prototype's section shape — metadata, text, palette,
//! grid — so a reader of `see` recognises the result.

use std::fmt::Write;

use crate::report::{BatchReport, DiffReport, Report};

/// Image-derived text reaches a terminal, so control characters are removed: a
/// file name or a model answer must not be able to emit escape sequences.
pub(crate) fn safe(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '\n' | '\t' => out.push(character),
            c if c.is_control() => out.push('\u{FFFD}'),
            c => out.push(c),
        }
    }
    out
}

pub fn render(report: &Report) -> String {
    let mut out = String::new();
    let image = &report.image;

    let _ = writeln!(
        out,
        "== {}  ({} {}x{}, {}, aspect {:.2})",
        safe(&image.filename),
        image.format,
        image.width,
        image.height,
        human_size(image.file_size_bytes),
        image.aspect_ratio
    );
    let alpha = if image.has_alpha { ", alpha" } else { "" };
    let animated = match (image.animated, image.frame, image.frame_count) {
        (_, Some(f), Some(total)) => format!(", frame {f}/{total}"),
        (Some(true), _, _) => ", animated (first frame analyzed)".to_string(),
        _ => String::new(),
    };
    let page = image
        .page
        .map(|p| format!(", pdf page {p}"))
        .unwrap_or_default();
    let oriented = image
        .orientation
        .map(|o| format!(", exif orientation {o} applied"))
        .unwrap_or_default();
    let _ = writeln!(
        out,
        "{} pixels, {}{}{}{}{}, dhash {}",
        image.pixel_count, image.color_type, alpha, animated, page, oriented, image.phash
    );
    if let Some(region) = &report.region {
        let _ = writeln!(
            out,
            "region {},{} {}x{} of {}x{} (all coordinates are relative to the region)",
            region.x,
            region.y,
            region.width,
            region.height,
            region.source_width,
            region.source_height
        );
    }
    if !report.redactions.is_empty() {
        let _ = writeln!(
            out,
            "redactions: {} box(es) hidden ({})",
            report.redactions.len(),
            format_redaction_summary(&report.redactions)
        );
    }

    match &report.ocr {
        Some(ocr) => {
            let confidence = ocr
                .confidence
                .map(|value| format!(", conf {value:.1}"))
                .unwrap_or_default();
            let upscaled = ocr
                .upscaled
                .map(|factor| format!(", upscaled {factor}x"))
                .unwrap_or_default();
            let inverted = if ocr.inverted == Some(true) {
                ", dark-mode inverted"
            } else {
                ""
            };
            let _ = writeln!(
                out,
                "\n== text (OCR [untrusted], {}, psm {}{}{}{})",
                safe(&ocr.language),
                ocr.psm,
                confidence,
                upscaled,
                inverted
            );
            if ocr.text.is_empty() {
                let _ = writeln!(out, "(no text found)");
            } else {
                let _ = writeln!(out, "{}", safe(&ocr.text));
            }
        }
        None => {
            let _ = writeln!(out, "\n== text (OCR)");
            let _ = writeln!(out, "(not available)");
        }
    }

    match &report.colors {
        Some(colors) => {
            let _ = writeln!(
                out,
                "\ndominant colours ({} samples)",
                colors.sample.samples
            );
            for swatch in &colors.dominant {
                let _ = writeln!(out, "  {}  {:5.2}%", swatch.hex, swatch.percentage);
            }
            let _ = writeln!(
                out,
                "average #{:02x}{:02x}{:02x}  brightness {:.2}  saturation {:.2}",
                colors.average_rgb[0],
                colors.average_rgb[1],
                colors.average_rgb[2],
                colors.brightness,
                colors.saturation
            );
        }
        None => {
            let _ = writeln!(out, "\ndominant colours\n(not available)");
        }
    }

    match &report.grid {
        Some(grid) => {
            if let Some(rle) = &grid.rle {
                let _ = writeln!(
                    out,
                    "\ncolour grid {}x{} (RLE compressed, {} rows)",
                    grid.width,
                    grid.height,
                    rle.len()
                );
                let stride_y = rle.len().div_ceil(16).max(1);
                for row in rle.iter().step_by(stride_y) {
                    let _ = writeln!(out, "  {row}");
                }
            } else {
                // The terminal gets every Nth cell of the same measured grid so a
                // 64-wide or tall map stays readable; JSON carries every cell.
                let stride_x = grid.width.div_ceil(16).max(1) as usize;
                let stride_y = grid.height.div_ceil(16).max(1) as usize;
                let stride_desc = if stride_x == stride_y {
                    format!("every {stride_x}. cell")
                } else {
                    format!("every {stride_x}. col / {stride_y}. row")
                };
                let _ = writeln!(
                    out,
                    "\ncolour grid {}x{} (hex per cell, {stride_desc} left → right, top → bottom; \
                     JSON carries all {}x{})",
                    grid.width, grid.height, grid.width, grid.height
                );
                for row in grid.cells.iter().step_by(stride_y) {
                    let line: Vec<&str> = row
                        .iter()
                        .step_by(stride_x)
                        .map(|cell| cell.as_deref().unwrap_or("-------"))
                        .collect();
                    let _ = writeln!(out, "{}", line.join(" "));
                }
            }
        }
        None => {
            let _ = writeln!(out, "\ncolour grid\n(not available)");
        }
    }

    if let Some(layout) = &report.layout {
        let _ = writeln!(
            out,
            "\nlayout (text regions from OCR; the grid above carries non-text structure)"
        );
        if layout.regions.is_empty() {
            let _ = writeln!(out, "(no text regions)");
        }
        for region in &layout.regions {
            let contrast_note = region
                .contrast
                .as_ref()
                .map(|c| {
                    let level = if c.aaa_normal {
                        "AAA"
                    } else if c.aa_normal {
                        "AA"
                    } else if c.aa_large {
                        "AA-large"
                    } else {
                        "FAIL"
                    };
                    format!("  [contrast {:.1}:1 {}]", c.ratio, level)
                })
                .unwrap_or_default();
            let _ = writeln!(
                out,
                "  #{} {}  [{},{} {}x{}]{}  {}",
                region.reading_order + 1,
                region.position,
                region.bbox.x,
                region.bbox.y,
                region.bbox.width,
                region.bbox.height,
                contrast_note,
                safe(&region.content)
            );
        }
        if let Some(canvas) = &layout.spatial_text {
            let _ = writeln!(out, "\n== spatial text layout [untrusted]");
            let _ = writeln!(out, "{}", safe(canvas));
        }
        for (idx, table) in layout.tables.iter().enumerate() {
            let _ = writeln!(
                out,
                "\n== table #{} [untrusted] [{},{} {}x{}]",
                idx + 1,
                table.bbox.x,
                table.bbox.y,
                table.bbox.width,
                table.bbox.height
            );
            let _ = writeln!(out, "{}", safe(&table.markdown));
        }
    }

    if !report.qr_codes.is_empty() {
        let _ = writeln!(out, "\n== qr codes [untrusted] ({})", report.qr_codes.len());
        for (idx, qr) in report.qr_codes.iter().enumerate() {
            let _ = writeln!(
                out,
                "  #{} [{},{} {}x{}] {}",
                idx + 1,
                qr.bbox.x,
                qr.bbox.y,
                qr.bbox.width,
                qr.bbox.height,
                safe(&qr.data)
            );
        }
    }

    if let Some(vision) = &report.vision {
        let mode_note = vision
            .mode
            .as_deref()
            .map(|m| format!(", mode {}", safe(m)))
            .unwrap_or_default();
        let _ = writeln!(
            out,
            "\n== asked ({}, {}{} [untrusted])",
            safe(vision.provider),
            safe(&vision.model),
            mode_note
        );
        let _ = writeln!(out, "Q: {}", safe(&vision.question));
        let _ = writeln!(out, "A: {}", safe(&vision.description));
        if let Some(structured) = &vision.structured
            && let Ok(pretty) = serde_json::to_string_pretty(structured)
        {
            let _ = writeln!(out, "structured [untrusted]:\n{}", safe(&pretty));
        }
    }

    if !report.warnings.is_empty() {
        let _ = writeln!(out, "\nwarnings");
        for warning in &report.warnings {
            let _ = writeln!(out, "  {}: {}", warning.code, safe(&warning.message));
        }
    }

    let _ = writeln!(
        out,
        "\nprocessed in {} ms (decode {}, colours {}, ocr {}, layout {}, vision {})",
        report.processing.duration_ms,
        report.processing.stages.decode,
        report.processing.stages.colors,
        report.processing.stages.ocr,
        report.processing.stages.layout,
        report.processing.stages.vision
    );
    out
}

pub(crate) fn human_size(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    let value = bytes as f64;
    if value < KIB {
        format!("{bytes} B")
    } else if value < KIB * KIB {
        format!("{:.0} KiB", value / KIB)
    } else {
        format!("{:.1} MiB", value / (KIB * KIB))
    }
}

pub fn render_diff(report: &DiffReport) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "== diff {} vs {}",
        safe(&report.before.filename),
        safe(&report.after.filename)
    );
    let _ = writeln!(
        out,
        "before: {} {}x{} ({})  after: {} {}x{} ({})  dimensions_match={}",
        report.before.format,
        report.before.analyzed_width,
        report.before.analyzed_height,
        human_size(report.before.file_size_bytes),
        report.after.format,
        report.after.analyzed_width,
        report.after.analyzed_height,
        human_size(report.after.file_size_bytes),
        report.dimensions_match
    );

    if let Some(region) = &report.region {
        let _ = writeln!(
            out,
            "region {},{} {}x{} of {}x{}",
            region.x,
            region.y,
            region.width,
            region.height,
            region.source_width,
            region.source_height
        );
    }
    if !report.before_redactions.is_empty() || !report.after_redactions.is_empty() {
        let _ = writeln!(
            out,
            "redactions: before {} box(es), after {} box(es)",
            report.before_redactions.len(),
            report.after_redactions.len()
        );
    }

    let pd = &report.pixel_diff;
    let _ = writeln!(
        out,
        "\npixel diff (identical={}, threshold={:.2})",
        report.identical, pd.threshold
    );
    let _ = writeln!(
        out,
        "  changed: {}/{} pixels ({:.2}%)  rmse {:.4}  ssim {:.4}  dhash_dist {}",
        pd.changed_pixels,
        pd.total_pixels,
        pd.changed_percentage,
        pd.rmse,
        pd.ssim,
        pd.phash_distance
    );
    if pd.changed_regions.is_empty() {
        let _ = writeln!(out, "  changed regions: none");
    } else {
        let _ = writeln!(out, "  changed regions ({}):", pd.changed_regions.len());
        for region in &pd.changed_regions {
            let color_shift = match (&region.before_avg_hex, &region.after_avg_hex) {
                (Some(b), Some(a)) if b != a => format!("  {b} -> {a}"),
                (Some(b), None) => format!("  {b} -> (outside after)"),
                (None, Some(a)) => format!("  (outside before) -> {a}"),
                _ => String::new(),
            };
            let _ = writeln!(
                out,
                "    #{} {}  [{},{} {}x{}]  {:.1}% changed{}",
                region.id,
                region.position,
                region.bbox.x,
                region.bbox.y,
                region.bbox.width,
                region.bbox.height,
                region.changed_percentage,
                color_shift
            );
            if region.before_text.is_some() || region.after_text.is_some() {
                let _ = writeln!(
                    out,
                    "      text [untrusted]: {:?} -> {:?}",
                    region.before_text.as_deref().map(safe).unwrap_or_default(),
                    region.after_text.as_deref().map(safe).unwrap_or_default()
                );
            }
        }
    }

    let cd = &report.color_diff;
    let _ = writeln!(out, "\ncolour diff");
    let _ = writeln!(
        out,
        "  average: {} -> {}  brightness {:+.4}  saturation {:+.4}",
        cd.before_average_hex, cd.after_average_hex, cd.brightness_delta, cd.saturation_delta
    );
    let _ = writeln!(
        out,
        "  grid {}x{}: {} cells changed ({:.2}%)",
        cd.grid_width, cd.grid_height, cd.grid_cells_changed, cd.grid_changed_percentage
    );

    match &report.ocr_diff {
        Some(ocr) => {
            let _ = writeln!(
                out,
                "\n== text diff (OCR [untrusted], changed={})",
                ocr.text_changed
            );
            if !ocr.text_changed && ocr.changed_blocks.is_empty() {
                let _ = writeln!(out, "(no text changes)");
            } else {
                for line in &ocr.removed_lines {
                    let _ = writeln!(out, "  - {}", safe(line));
                }
                for line in &ocr.added_lines {
                    let _ = writeln!(out, "  + {}", safe(line));
                }
                if !ocr.changed_blocks.is_empty() {
                    let _ = writeln!(out, "  changed blocks ({}):", ocr.changed_blocks.len());
                    for block in &ocr.changed_blocks {
                        let _ = writeln!(
                            out,
                            "    [{}] {} [{},{} {}x{}] {:?} -> {:?}",
                            block.status,
                            block.position,
                            block.bbox.x,
                            block.bbox.y,
                            block.bbox.width,
                            block.bbox.height,
                            block.before_text.as_deref().map(safe).unwrap_or_default(),
                            block.after_text.as_deref().map(safe).unwrap_or_default()
                        );
                    }
                }
            }
        }
        None => {
            let _ = writeln!(out, "\n== text diff (OCR)\n(not available)");
        }
    }

    if let Some(vision) = &report.vision {
        let mode_note = vision
            .mode
            .as_deref()
            .map(|m| format!(", mode {}", safe(m)))
            .unwrap_or_default();
        let _ = writeln!(
            out,
            "\n== asked ({}, {}{} [untrusted])",
            safe(vision.provider),
            safe(&vision.model),
            mode_note
        );
        let _ = writeln!(out, "Q: {}", safe(&vision.question));
        let _ = writeln!(out, "A: {}", safe(&vision.description));
        if let Some(structured) = &vision.structured
            && let Ok(pretty) = serde_json::to_string_pretty(structured)
        {
            let _ = writeln!(out, "structured [untrusted]:\n{}", safe(&pretty));
        }
    }

    if !report.warnings.is_empty() {
        let _ = writeln!(out, "\nwarnings");
        for warning in &report.warnings {
            let _ = writeln!(out, "  {}: {}", warning.code, safe(&warning.message));
        }
    }

    let _ = writeln!(
        out,
        "\nprocessed in {} ms (decode {}, pixel_diff {}, colours {}, ocr {}, vision {})",
        report.processing.duration_ms,
        report.processing.stages.decode,
        report.processing.stages.pixel_diff,
        report.processing.stages.colors,
        report.processing.stages.ocr,
        report.processing.stages.vision
    );
    out
}

fn format_redaction_summary(redactions: &[crate::report::RegionMeta]) -> String {
    redactions
        .iter()
        .map(|r| match r.source {
            Some(source) => format!("{source} {},{} {}x{}", r.x, r.y, r.width, r.height),
            None => format!("{},{} {}x{}", r.x, r.y, r.width, r.height),
        })
        .collect::<Vec<_>>()
        .join("; ")
}

pub fn render_batch(batch: &BatchReport) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "== batch ({} items: {} succeeded, {} failed, {} ms)",
        batch.summary.total,
        batch.summary.succeeded,
        batch.summary.failed,
        batch.summary.duration_ms
    );
    for (idx, item) in batch.items.iter().enumerate() {
        let page = item
            .page
            .map(|p| format!(" (page {p})"))
            .unwrap_or_default();
        let _ = writeln!(
            out,
            "\n--- [{}/{}] {}{}",
            idx + 1,
            batch.summary.total,
            safe(&item.source),
            page
        );
        if let Some(err) = &item.error {
            let _ = writeln!(out, "error: {}", safe(err));
        } else if let Some(report) = &item.report {
            let dims = report
                .get("image")
                .map(|img| {
                    format!(
                        "{} {}x{}",
                        img.get("format").and_then(|v| v.as_str()).unwrap_or("?"),
                        img.get("analyzed_width")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(0),
                        img.get("analyzed_height")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(0),
                    )
                })
                .unwrap_or_default();
            let _ = writeln!(out, "image: {dims}");
            if let Some(text) = report
                .get("ocr")
                .and_then(|o| o.get("text"))
                .and_then(|t| t.as_str())
                && !text.is_empty()
            {
                let _ = writeln!(out, "ocr [untrusted]: {}", safe(text));
            }
            if let Some(desc) = report
                .get("vision")
                .and_then(|v| v.get("description"))
                .and_then(|d| d.as_str())
                && !desc.is_empty()
            {
                let _ = writeln!(out, "vision [untrusted]: {}", safe(desc));
            }
        }
    }
    out
}
