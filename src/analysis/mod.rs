//! The engine: one analysis path shared by the CLI and the MCP server.

pub mod annotate;
pub mod colors;
pub mod contrast;
pub mod layout;
pub mod ocr;
pub mod perceptual;
pub mod qr;
pub mod spatial;

use std::path::PathBuf;
use std::time::Instant;

use crate::analysis::annotate::AnnotateMode;
use crate::config::{Config, Detail};
use crate::error::{Error, Result};
use crate::input::{self, Decoded};
use crate::report::{
    ImageMeta, Processing, RegionMeta, Report, SCHEMA_VERSION, Stages, Tool, Warning,
};
use crate::vision::{self, AskOptions, VisionMode};

#[derive(Debug, Clone)]
pub struct Options {
    pub colors: bool,
    pub ocr: bool,
    pub layout: bool,
    /// When `layout` is requested exclusively (e.g. `omma img.png --layout`
    /// without `--no-ocr`), run OCR internally to build layout regions while
    /// keeping `report.ocr` as `null`.
    pub layout_ocr: bool,
    pub ask: Option<String>,
    /// Task-tuned prompt preset for the vision model (`general`, `document`, `ui`, `chart`, `table`).
    pub vision_mode: VisionMode,
    /// Optional JSON Schema object for structured vision extraction.
    pub response_schema: Option<serde_json::Value>,
    /// Optional Set-of-Mark visual grounding overlay (`grid`, `regions`, `both`).
    pub annotate: Option<AnnotateMode>,
    /// Optional PNG path to write the Set-of-Mark annotated image to.
    pub save_annotated: Option<PathBuf>,
    /// Optional 0-indexed animated frame to decode (GIF, WebP, APNG).
    pub frame: Option<u32>,
    /// Optional 1-indexed PDF page to render when the input is a PDF.
    pub page: Option<u32>,
    pub region: Option<String>,
    /// Rectangles to paint out before any subsystem reads the pixels.
    pub redact: Vec<String>,

    /// Detect and hide card numbers, email addresses, and phone numbers.
    pub redact_auto: bool,
    /// Directories a path must resolve inside; empty means no restriction.
    pub allowed_directories: Vec<std::path::PathBuf>,
    /// Media type declared by an inline caller; the bytes still decide the format.
    pub declared_mime: Option<String>,
    /// Output verbosity preset: `full` (default), `standard` (RLE grid, no word
    /// boxes), or `summary` (token-budgeted agent view).
    pub detail: Detail,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            colors: true,
            ocr: true,
            layout: true,
            layout_ocr: false,
            ask: None,
            vision_mode: VisionMode::General,
            response_schema: None,
            annotate: None,
            save_annotated: None,
            frame: None,
            page: None,
            region: None,
            redact: Vec::new(),
            redact_auto: false,
            allowed_directories: Vec::new(),
            declared_mime: None,
            detail: Detail::Full,
        }
    }
}

pub fn run(source: &str, config: &Config, options: &Options) -> Result<Report> {
    // The allowlist is enforced inside read_bytes, against the file that was
    // actually opened, so there is no window to swap a symlink underneath.
    let (bytes, file_size) = input::read_bytes(
        source,
        config.max_file_size_bytes(),
        &options.allowed_directories,
    )?;
    run_bytes(source, bytes, file_size, config, options)
}

/// Analyze bytes the caller already holds (MCP `image_base64` or clipboard):
/// no path is read, so the filesystem policy does not apply and cannot be bypassed here.
pub fn run_inline(bytes: Vec<u8>, config: &Config, options: &Options) -> Result<Report> {
    run_inline_named("inline", bytes, config, options)
}

/// Analyze in-memory bytes under a specific display label (e.g. `"clipboard"`).
pub fn run_inline_named(
    label: &str,
    bytes: Vec<u8>,
    config: &Config,
    options: &Options,
) -> Result<Report> {
    let size = bytes.len() as u64;
    let limit = config.max_file_size_bytes();
    if size == 0 {
        return Err(crate::error::Error::EmptyInput);
    }
    if size > limit {
        return Err(crate::error::Error::TooLarge { size, limit });
    }
    run_bytes(label, bytes, size, config, options)
}

/// Result of a potentially cached analysis run.
pub enum CachedOrFresh {
    Fresh(Box<Report>),
    Cached(crate::cache::CachedOutput),
}

/// Run analysis on raw bytes with opt-in SHA-256 disk caching when eligible.
pub fn run_bytes_cached(
    label: &str,
    bytes: Vec<u8>,
    file_size: u64,
    config: &Config,
    options: &Options,
) -> Result<CachedOrFresh> {
    if let Some(dir) = crate::cache::active_dir(config, options) {
        let key = crate::cache::compute_key(&bytes, config, options, label);
        if let Some(hit) = crate::cache::load(&dir, &key) {
            return Ok(CachedOrFresh::Cached(hit));
        }
        let report = run_bytes(label, bytes, file_size, config, options)?;
        crate::cache::store(&dir, &key, &report, config.cache.max_entries);
        return Ok(CachedOrFresh::Fresh(Box::new(report)));
    }
    let report = run_bytes(label, bytes, file_size, config, options)?;
    Ok(CachedOrFresh::Fresh(Box::new(report)))
}

pub(crate) struct PreparedInput {
    pub decoded: Decoded,
    pub meta: ImageMeta,
    pub redactions: Vec<RegionMeta>,
    pub warnings: Vec<Warning>,
    pub decode_ms: u64,
    /// Reused when `redact_auto` ran OCR and found nothing to redact, avoiding
    /// a duplicate OCR pass over unchanged pixels.
    pub reused_ocr: Option<ocr::Outcome>,
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn prepare_bytes(
    source: &str,
    bytes: Vec<u8>,
    file_size: u64,
    config: &Config,
    declared_mime: Option<&str>,
    region: Option<&str>,
    redact: &[String],
    redact_auto: bool,
    frame: Option<u32>,
    page: Option<u32>,
) -> Result<PreparedInput> {
    let mut warnings = Vec::new();
    let decode_started = Instant::now();
    let mut decoded = if crate::pdf::is_pdf(&bytes) {
        let page_num = page.unwrap_or(1);
        let png = crate::pdf::render_page(
            &bytes,
            page_num,
            config.pdf.dpi,
            config.pdf.timeout_seconds,
            config.max_file_size_bytes(),
        )?;
        let mut dec = input::decode_frame(source, png, file_size, config, None)?;
        dec.page = Some(page_num);
        dec
    } else {
        if page.is_some() {
            return Err(Error::Usage(
                "--pages / page is only supported for PDF documents".to_string(),
            ));
        }
        input::decode_frame(source, bytes, file_size, config, frame)?
    };
    if let Some(declared) = declared_mime {
        let detected = decoded.format_name();
        let claimed = declared
            .split('/')
            .next_back()
            .unwrap_or(declared)
            .trim()
            .to_ascii_lowercase();
        let claimed = if claimed == "jpg" {
            "jpeg".to_string()
        } else {
            claimed
        };
        if !claimed.is_empty() && claimed != detected {
            warnings.push(Warning {
                code: "image_mime_mismatch",
                message: format!(
                    "declared media type {declared:?} does not match the content, which is {detected}; the content wins"
                ),
            });
        }
    }

    if let Some(spec) = region {
        let (image, region) = input::crop(decoded.image, spec)?;
        decoded.image = image;
        decoded.region = Some(region);
    }
    // Validate explicit redaction boxes up front so malformed specs fail fast
    // with exit 2 instead of after an expensive auto-redaction OCR pass.
    if !redact.is_empty() {
        let (iw, ih) = (decoded.image.width(), decoded.image.height());
        for spec in redact {
            let (x, y, width, height) = input::parse_box(spec)?;
            if width == 0 || height == 0 {
                return Err(Error::Region {
                    region: spec.clone(),
                    reason: "width and height must be greater than 0".to_string(),
                });
            }
            if x >= iw || y >= ih {
                return Err(Error::Region {
                    region: spec.clone(),
                    reason: format!("origin ({x},{y}) lies outside the {iw}x{ih} image"),
                });
            }
        }
    }
    // Auto-detection needs a local OCR pass first: the words it finds are what
    // gets matched. That pass is local, and the boxes it produces are painted
    // out before anything else reads the pixels.
    let mut specs = redact.to_vec();
    let mut auto_labels: Vec<&'static str> = Vec::new();
    let mut reused_ocr: Option<ocr::Outcome> = None;
    if redact_auto {
        let width = decoded.image.width();
        let height = decoded.image.height();
        let preview = crate::analysis::ocr::analyze(&decoded.image, config);
        let complete = !preview.warnings.iter().any(|warning| {
            matches!(
                warning.code,
                "ocr_language_missing" | "ocr_failed" | "ocr_timeout" | "ocr_structure_unavailable"
            )
        });
        let ocr = preview
            .ocr
            .as_ref()
            .filter(|ocr| complete && (ocr.text.is_empty() || !ocr.words.is_empty()))
            .ok_or_else(|| {
                Error::Ocr(
                    "automatic redaction requires working local OCR and every requested language pack"
                        .to_string(),
                )
            })?;
        for candidate in crate::auto_redact::find_with_config(
            &ocr.words,
            &ocr.lines,
            width,
            height,
            &config.redaction,
        ) {
            specs.push(format!(
                "{},{},{},{}",
                candidate.x, candidate.y, candidate.width, candidate.height
            ));
            auto_labels.push(candidate.label);
        }
        // Only reuse this OCR result when the pixels remain completely untouched.
        if specs.is_empty() {
            reused_ocr = Some(preview);
        }
    }
    let mut redactions = if specs.is_empty() {
        Vec::new()
    } else {
        input::redact(&mut decoded.image, &specs)?
    };
    // The manual boxes come first, then the detected ones, in the order they
    // were appended, so the labels line up without tracking indexes.
    for (offset, label) in auto_labels.iter().enumerate() {
        if let Some(entry) = redactions.get_mut(redact.len() + offset) {
            entry.source = Some(label);
        }
    }
    let decode_ms = decode_started.elapsed().as_millis() as u64;

    let width = decoded.width();
    let height = decoded.height();
    let meta = ImageMeta {
        filename: decoded.filename.clone(),
        format: decoded.format_name().to_string(),
        width: decoded.source_width,
        height: decoded.source_height,
        aspect_ratio: round4(
            f64::from(decoded.source_width) / f64::from(decoded.source_height.max(1)),
        ),
        color_type: color_type_name(decoded.image.color()),
        has_alpha: decoded.image.color().has_alpha(),
        pixel_count: u64::from(decoded.source_width) * u64::from(decoded.source_height),
        file_size_bytes: decoded.file_size,
        animated: decoded.animated,
        analyzed_width: width,
        analyzed_height: height,
        phash: perceptual::dhash(&decoded.image),
        orientation: decoded.orientation,
        frame: decoded.frame,
        frame_count: decoded.frame_count,
        page: decoded.page,
    };

    Ok(PreparedInput {
        decoded,
        meta,
        redactions,
        warnings,
        decode_ms,
        reused_ocr,
    })
}

fn run_bytes(
    source: &str,
    bytes: Vec<u8>,
    file_size: u64,
    config: &Config,
    options: &Options,
) -> Result<Report> {
    let started = Instant::now();
    let PreparedInput {
        decoded,
        meta: image_meta,
        redactions,
        mut warnings,
        decode_ms,
        reused_ocr,
    } = prepare_bytes(
        source,
        bytes,
        file_size,
        config,
        options.declared_mime.as_deref(),
        options.region.as_deref(),
        &options.redact,
        options.redact_auto,
        options.frame,
        options.page,
    )?;

    let mut stages = Stages {
        decode: decode_ms,
        ..Stages::default()
    };

    let colors_out = if options.colors {
        let started = Instant::now();
        let result = colors::analyze(&decoded.image, config);
        stages.colors = started.elapsed().as_millis() as u64;
        if let Some(warning) = result.warning.clone() {
            warnings.push(warning);
        }
        Some(result)
    } else {
        None
    };

    let run_ocr = options.ocr || (options.layout && options.layout_ocr);
    let ocr_for_layout = if run_ocr {
        let started = Instant::now();
        let outcome = reused_ocr.unwrap_or_else(|| ocr::analyze(&decoded.image, config));
        stages.ocr = started.elapsed().as_millis() as u64;
        warnings.extend(outcome.warnings);
        outcome.ocr
    } else {
        None
    };

    let layout_out = if options.layout {
        let started = Instant::now();
        let outcome = layout::analyze(
            ocr_for_layout.as_ref(),
            &decoded.image,
            options.colors,
            config,
        );
        stages.layout = started.elapsed().as_millis() as u64;
        if let Some(warning) = outcome.warning {
            warnings.push(warning);
        }
        if ocr_for_layout.is_none() {
            warnings.push(Warning {
                code: "layout_no_text_regions",
                message: "layout regions come from OCR; none were produced".to_string(),
            });
        }
        Some(outcome.layout)
    } else {
        None
    };

    let ocr_out = if options.ocr { ocr_for_layout } else { None };
    let qr_codes = qr::detect(&decoded.image);

    // Optional Set-of-Mark visual grounding overlay (drawn on a copy only;
    // measured OCR/colours/QR/contrast always read the clean image above).
    let effective_annotate = options
        .annotate
        .or_else(|| options.save_annotated.as_ref().map(|_| AnnotateMode::Both));
    let annotated_image = effective_annotate.map(|mode| {
        let regions = layout_out
            .as_ref()
            .map(|l| l.regions.as_slice())
            .unwrap_or(&[]);
        annotate::render(&decoded.image, regions, mode)
    });
    if let (Some(path), Some(annotated)) = (&options.save_annotated, &annotated_image) {
        let png = input::encode_png(annotated).map_err(|msg| Error::Output {
            path: path.clone(),
            source: std::io::Error::other(msg),
        })?;
        std::fs::write(path, png).map_err(|source| Error::Output {
            path: path.clone(),
            source,
        })?;
    }

    let vision_out = match &options.ask {
        Some(question) => {
            let started = Instant::now();
            let region_count = layout_out.as_ref().map_or(0, |l| l.regions.len());
            let annotate_note = effective_annotate.map(|m| annotate::prompt_hint(m, region_count));
            let ask_opts = AskOptions {
                mode: options.vision_mode,
                response_schema: options.response_schema.as_ref(),
                extra_system_note: annotate_note.as_deref(),
            };
            let target_img = annotated_image.as_ref().unwrap_or(&decoded.image);
            let result = vision::ask_with_options(target_img, question, &config.vision, &ask_opts);
            stages.vision = started.elapsed().as_millis() as u64;
            match result {
                Ok(mut out) => {
                    out.duration_ms = started.elapsed().as_millis() as u64;
                    if options.response_schema.is_some() && out.structured.is_none() {
                        warnings.push(Warning {
                            code: "vision_schema_parse_failed",
                            message: "vision model response could not be parsed as JSON matching the requested schema".to_string(),
                        });
                    }
                    Some(out)
                }
                Err(err) => {
                    // The provider classifies its own failure: a rejected key, a
                    // rate limit and a timeout are different things to a user, and
                    // the rest of the report still stands either way.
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

    let (colors_out, grid_out) = match colors_out {
        Some(result) => (Some(result.colors), Some(result.grid)),
        None => (None, None),
    };

    let mut report = Report {
        schema_version: SCHEMA_VERSION,
        tool: Tool {
            name: "omma",
            version: env!("CARGO_PKG_VERSION"),
        },
        image: image_meta,
        region: decoded.region.clone(),
        redactions,
        ocr: ocr_out,
        colors: colors_out,
        grid: grid_out,
        layout: layout_out,
        qr_codes,
        vision: vision_out,
        warnings,
        processing: Processing {
            duration_ms: started.elapsed().as_millis() as u64,
            stages,
        },
    };
    apply_detail(&mut report, options.detail);
    Ok(report)
}

/// Apply token-budgeted detail presets to a completed report while keeping
/// `schema_version: "1.0"` keys intact.
fn apply_detail(report: &mut Report, detail: Detail) {
    match detail {
        Detail::Full => {}
        Detail::Standard => {
            if let Some(ocr) = &mut report.ocr {
                ocr.words.clear();
                ocr.paragraphs.clear();
            }
            if let Some(grid) = &mut report.grid {
                grid.rle = Some(spatial::encode_rle_grid(&grid.cells));
                grid.cells.clear();
            }
        }
        Detail::Summary => {
            if let Some(ocr) = &mut report.ocr {
                ocr.words.clear();
                ocr.lines.clear();
                ocr.paragraphs.clear();
                ocr.blocks.clear();
            }
            report.grid = None;
            if let Some(layout) = &mut report.layout {
                layout.grid.included = false;
            }
        }
    }
}

fn color_type_name(color: image::ColorType) -> String {
    use image::ColorType;
    match color {
        ColorType::L8 => "l8",
        ColorType::La8 => "la8",
        ColorType::Rgb8 => "rgb8",
        ColorType::Rgba8 => "rgba8",
        ColorType::L16 => "l16",
        ColorType::La16 => "la16",
        ColorType::Rgb16 => "rgb16",
        ColorType::Rgba16 => "rgba16",
        ColorType::Rgb32F => "rgb32f",
        ColorType::Rgba32F => "rgba32f",
        other => {
            return format!("{other:?}").to_lowercase();
        }
    }
    .to_string()
}

fn round4(value: f64) -> f64 {
    (value * 10_000.0).round() / 10_000.0
}
