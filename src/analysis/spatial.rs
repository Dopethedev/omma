//! Token-efficient spatial representations for text-only AI agents:
//! - 2D monospace spatial text canvas (`render_spatial_text`)
//! - Deterministic table reconstruction from aligned OCR word boxes (`extract_tables`)
//! - Run-length encoded colour grid (`encode_rle_grid`)

use crate::analysis::ocr;
use crate::report::{Table, Word};

/// Maximum character columns for the 2D spatial text projection.
const CANVAS_MAX_COLS: usize = 100;
/// Maximum character rows for the 2D spatial text projection.
const CANVAS_MAX_ROWS: usize = 60;

/// Project OCR words onto a 2D monospace character canvas that preserves
/// columns, horizontal alignment, sidebars, and vertical separation without
/// spending thousands of tokens on pixel coordinates.
pub fn render_spatial_text(words: &[Word], image_width: u32, image_height: u32) -> Option<String> {
    if words.is_empty() || image_width == 0 || image_height == 0 {
        return None;
    }

    // Group words into visual rows by vertical midpoint overlap so words on the
    // same visual line share a canvas row even across separate Tesseract blocks
    // (e.g., two-column tables or sidebars).
    let mut visual_rows = group_visual_rows(words);
    if visual_rows.is_empty() {
        return None;
    }

    // Estimate a sensible column width (60..=100) based on aspect ratio and
    // character density, keeping wide layouts readable.
    let cols = CANVAS_MAX_COLS;

    // Map each visual row to a canvas y-position proportional to its normalized y,
    // inserting at most one blank line between vertically separated bands.
    let mut canvas_lines: Vec<String> = Vec::new();
    let mut prev_bottom: Option<u32> = None;
    let avg_line_h: u32 = {
        let sum: u64 = visual_rows
            .iter()
            .map(|row| u64::from(row.bottom.saturating_sub(row.top).max(1)))
            .sum();
        (sum / visual_rows.len() as u64).max(8) as u32
    };

    for row in &mut visual_rows {
        if canvas_lines.len() >= CANVAS_MAX_ROWS {
            break;
        }
        if let Some(pb) = prev_bottom {
            let gap = row.top.saturating_sub(pb);
            if gap > avg_line_h.saturating_mul(3) / 2 && !canvas_lines.is_empty() {
                canvas_lines.push(String::new());
                if canvas_lines.len() >= CANVAS_MAX_ROWS {
                    break;
                }
            }
        }
        prev_bottom = Some(row.bottom);

        row.words.sort_by_key(|w| w.bbox.x);
        let mut line = String::new();
        let mut cursor_col = 0usize;

        for word in &row.words {
            let text = word.text.trim();
            if text.is_empty() {
                continue;
            }
            let target_col =
                ((f64::from(word.bbox.x) / f64::from(image_width)) * cols as f64).round() as usize;
            let desired = target_col.min(cols.saturating_sub(1));
            if cursor_col == 0 {
                for _ in 0..desired {
                    line.push(' ');
                }
                cursor_col = desired;
            } else if desired > cursor_col + 1 {
                let pad = desired - cursor_col;
                for _ in 0..pad {
                    line.push(' ');
                }
                cursor_col = desired;
            } else {
                line.push(' ');
                cursor_col += 1;
            }
            line.push_str(text);
            cursor_col += text.chars().count();
        }
        let trimmed = line.trim_end().to_string();
        if !trimmed.is_empty() {
            canvas_lines.push(trimmed);
        }
    }

    if canvas_lines.is_empty() {
        return None;
    }

    // Strip shared leading indentation so a centered or right-offset screenshot
    // does not waste leading spaces on every line.
    let min_indent = canvas_lines
        .iter()
        .filter(|l| !l.is_empty())
        .map(|l| l.len() - l.trim_start_matches(' ').len())
        .min()
        .unwrap_or(0);
    if min_indent > 0 {
        for line in &mut canvas_lines {
            if line.len() >= min_indent {
                line.drain(..min_indent);
            }
        }
    }

    Some(canvas_lines.join("\n"))
}

struct VisualRow<'a> {
    top: u32,
    bottom: u32,
    words: Vec<&'a Word>,
}

fn group_visual_rows<'a>(words: &'a [Word]) -> Vec<VisualRow<'a>> {
    let mut sorted: Vec<&'a Word> = words.iter().filter(|w| !w.text.trim().is_empty()).collect();
    sorted.sort_by(|a, b| {
        a.bbox
            .y
            .cmp(&b.bbox.y)
            .then_with(|| a.bbox.x.cmp(&b.bbox.x))
    });

    let mut rows: Vec<VisualRow<'a>> = Vec::new();
    for word in sorted {
        let top = word.bbox.y;
        let bottom = word.bbox.y.saturating_add(word.bbox.height.max(1));
        let mid = top + (bottom - top) / 2;

        if let Some(last) = rows.last_mut() {
            let last_h = last.bottom.saturating_sub(last.top).max(1);
            let word_h = bottom.saturating_sub(top).max(1);
            let overlap = last.bottom.min(bottom).saturating_sub(last.top.max(top));
            let same_row =
                (mid >= last.top && mid <= last.bottom) || overlap * 2 >= last_h.min(word_h);
            if same_row {
                last.top = last.top.min(top);
                last.bottom = last.bottom.max(bottom);
                last.words.push(word);
                continue;
            }
        }
        rows.push(VisualRow {
            top,
            bottom,
            words: vec![word],
        });
    }
    rows
}

/// Reconstruct deterministic tables from aligned OCR word boxes.
///
/// Finds contiguous runs of >= 2 visual rows that split into >= 2 consistently
/// aligned horizontal columns separated by clear horizontal whitespace gaps.
pub fn extract_tables(words: &[Word], image_width: u32, image_height: u32) -> Vec<Table> {
    if words.len() < 4 || image_width == 0 || image_height == 0 {
        return Vec::new();
    }

    let mut rows = group_visual_rows(words);
    if rows.len() < 2 {
        return Vec::new();
    }

    // Estimate typical character width from median word char width so column
    // gap detection adapts to any font size or screenshot DPI.
    let mut char_widths: Vec<f64> = words
        .iter()
        .filter_map(|w| {
            let len = w.text.trim().chars().count();
            (len > 0 && w.bbox.width > 0).then(|| f64::from(w.bbox.width) / len as f64)
        })
        .collect();
    if char_widths.is_empty() {
        return Vec::new();
    }
    char_widths.sort_by(|a, b| a.total_cmp(b));
    let median_char_w = char_widths[char_widths.len() / 2].max(4.0);
    // A column separator gap is noticeably wider than a normal inter-word space.
    let col_gap_threshold = (median_char_w * 2.6).ceil() as u32;

    // Split each visual row into horizontal cells by wide X gaps.
    struct Cell {
        left: u32,
        right: u32,
        text: String,
    }
    struct SplitRow {
        top: u32,
        bottom: u32,
        cells: Vec<Cell>,
    }

    let mut split_rows: Vec<SplitRow> = Vec::with_capacity(rows.len());
    for row in &mut rows {
        row.words.sort_by_key(|w| w.bbox.x);
        let mut cells: Vec<Cell> = Vec::new();
        for w in &row.words {
            let left = w.bbox.x;
            let right = w.bbox.x.saturating_add(w.bbox.width);
            if let Some(prev) = cells.last_mut()
                && left.saturating_sub(prev.right) < col_gap_threshold
            {
                prev.right = prev.right.max(right);
                prev.text.push(' ');
                prev.text.push_str(w.text.trim());
                continue;
            }
            cells.push(Cell {
                left,
                right,
                text: w.text.trim().to_string(),
            });
        }
        split_rows.push(SplitRow {
            top: row.top,
            bottom: row.bottom,
            cells,
        });
    }

    // Find contiguous sequences of >= 2 rows that each have >= 2 cells and share
    // aligned column spans.
    let mut tables = Vec::new();
    let mut i = 0;
    while i < split_rows.len() {
        if split_rows[i].cells.len() < 2 {
            i += 1;
            continue;
        }
        // Build column X-intervals from the starting row, then extend through
        // subsequent rows whose cells map cleanly into those columns.
        let mut col_spans: Vec<(u32, u32)> = split_rows[i]
            .cells
            .iter()
            .map(|c| (c.left, c.right))
            .collect();
        let start = i;
        let mut end = i + 1;

        while end < split_rows.len() {
            let candidate = &split_rows[end];
            if candidate.cells.len() < 2 || candidate.cells.len() > col_spans.len() + 1 {
                break;
            }
            // Check vertical proximity so distant sections aren't merged.
            let prev = &split_rows[end - 1];
            let line_h = prev.bottom.saturating_sub(prev.top).max(10);
            if candidate.top.saturating_sub(prev.bottom) > line_h.saturating_mul(3) {
                break;
            }
            // Every cell in the candidate row should align with an existing column.
            let aligned = candidate.cells.iter().all(|cell| {
                col_spans.iter().any(|&(cl, cr)| {
                    let tol = col_gap_threshold / 2;
                    cell.left <= cr.saturating_add(tol) && cell.right.saturating_add(tol) >= cl
                })
            });
            if !aligned {
                break;
            }
            // Widen column spans slightly for matched cells.
            for cell in &candidate.cells {
                if let Some(span) = col_spans.iter_mut().find(|(cl, cr)| {
                    let tol = col_gap_threshold / 2;
                    cell.left <= cr.saturating_add(tol) && cell.right.saturating_add(tol) >= *cl
                }) {
                    span.0 = span.0.min(cell.left);
                    span.1 = span.1.max(cell.right);
                }
            }
            end += 1;
        }

        if end - start >= 2 && col_spans.len() >= 2 {
            let num_cols = col_spans.len();
            let mut grid_rows: Vec<Vec<String>> = Vec::with_capacity(end - start);
            let mut min_x = u32::MAX;
            let mut min_y = u32::MAX;
            let mut max_x = 0u32;
            let mut max_y = 0u32;

            for r in &split_rows[start..end] {
                min_y = min_y.min(r.top);
                max_y = max_y.max(r.bottom);
                let mut row_cells = vec![String::new(); num_cols];
                for cell in &r.cells {
                    min_x = min_x.min(cell.left);
                    max_x = max_x.max(cell.right);
                    // Assign cell to the column with the closest center / best overlap.
                    let c_mid = i64::from(cell.left) + i64::from(cell.right - cell.left) / 2;
                    let best_col = col_spans
                        .iter()
                        .enumerate()
                        .min_by_key(|(_, span)| {
                            let (cl, cr) = **span;
                            let s_mid = i64::from(cl) + i64::from(cr - cl) / 2;
                            (c_mid - s_mid).abs()
                        })
                        .map(|(idx, _)| idx)
                        .unwrap_or(0);
                    if !row_cells[best_col].is_empty() {
                        row_cells[best_col].push(' ');
                    }
                    row_cells[best_col].push_str(&cell.text);
                }
                grid_rows.push(row_cells);
            }

            let headers = grid_rows[0].clone();
            let data_rows = grid_rows[1..].to_vec();
            let markdown = format_markdown_table(&headers, &data_rows);
            let bbox = ocr::bbox(
                min_x,
                min_y,
                max_x.saturating_sub(min_x),
                max_y.saturating_sub(min_y),
                image_width,
                image_height,
            );
            tables.push(Table {
                headers,
                rows: data_rows,
                markdown,
                bbox,
            });
            i = end;
        } else {
            i += 1;
        }
    }

    tables
}

fn format_markdown_table(headers: &[String], rows: &[Vec<String>]) -> String {
    let esc = |s: &str| s.replace('|', "\\|");
    let mut lines = Vec::with_capacity(rows.len() + 2);
    lines.push(format!(
        "| {} |",
        headers
            .iter()
            .map(|h| esc(h))
            .collect::<Vec<_>>()
            .join(" | ")
    ));
    lines.push(format!(
        "| {} |",
        headers
            .iter()
            .map(|_| "---")
            .collect::<Vec<_>>()
            .join(" | ")
    ));
    for row in rows {
        lines.push(format!(
            "| {} |",
            row.iter().map(|c| esc(c)).collect::<Vec<_>>().join(" | ")
        ));
    }
    lines.join("\n")
}

/// Run-length encode a 2D colour grid row-by-row for compact LLM consumption.
/// Example row: `"48x#f8f8f8 4x#384040 12x#f8f8f8"` (`"transparent"` for `None`).
pub fn encode_rle_grid(cells: &[Vec<Option<String>>]) -> Vec<String> {
    cells
        .iter()
        .map(|row| {
            let mut runs: Vec<String> = Vec::new();
            let mut idx = 0;
            while idx < row.len() {
                let current = row[idx].as_deref();
                let mut count = 1usize;
                while idx + count < row.len() && row[idx + count].as_deref() == current {
                    count += 1;
                }
                let label = current.unwrap_or("transparent");
                if count == 1 {
                    runs.push(label.to_string());
                } else {
                    runs.push(format!("{count}x{label}"));
                }
                idx += count;
            }
            runs.join(" ")
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn word(text: &str, x: u32, y: u32, width: u32) -> Word {
        Word {
            text: text.to_string(),
            confidence: 95.0,
            bbox: ocr::bbox(x, y, width, 16, 400, 200),
            block: 1,
            paragraph: 1,
            line: 1,
        }
    }

    #[test]
    fn spatial_text_preserves_two_column_layout() {
        let words = vec![
            word("Name", 20, 20, 40),
            word("Status", 240, 20, 50),
            word("Alpha", 20, 50, 45),
            word("Ready", 240, 50, 45),
        ];
        let rendered = render_spatial_text(&words, 400, 200).expect("canvas");
        let lines: Vec<&str> = rendered.lines().collect();
        assert_eq!(lines.len(), 2);
        assert!(lines[0].starts_with("Name"));
        assert!(lines[0].contains("   Status"), "{rendered}");
        assert!(lines[1].starts_with("Alpha"));
        assert!(lines[1].contains("   Ready"), "{rendered}");
    }

    #[test]
    fn extract_tables_reconstructs_aligned_columns_as_markdown() {
        let words = vec![
            word("Service", 20, 20, 56),
            word("Port", 200, 20, 32),
            word("State", 300, 20, 40),
            word("api", 20, 46, 24),
            word("8080", 200, 46, 32),
            word("UP", 300, 46, 18),
            word("db", 20, 72, 18),
            word("5432", 200, 72, 32),
            word("UP", 300, 72, 18),
        ];
        let tables = extract_tables(&words, 400, 200);
        assert_eq!(tables.len(), 1);
        assert_eq!(tables[0].headers, vec!["Service", "Port", "State"]);
        assert_eq!(tables[0].rows.len(), 2);
        assert_eq!(tables[0].rows[0], vec!["api", "8080", "UP"]);
        assert!(tables[0].markdown.contains("| Service | Port | State |"));
        assert!(tables[0].markdown.contains("| db | 5432 | UP |"));
    }

    #[test]
    fn rle_grid_compresses_repeated_cells() {
        let row = vec![
            Some("#ffffff".to_string()),
            Some("#ffffff".to_string()),
            Some("#ffffff".to_string()),
            None,
            Some("#000000".to_string()),
        ];
        assert_eq!(
            encode_rle_grid(&[row]),
            vec!["3x#ffffff transparent #000000"]
        );
    }
}
