//! The JSON report: one versioned, documented shape for every consumer.
//!
//! Rules that hold throughout: measured data (dimensions, bounding boxes,
//! colour statistics) is never mixed with generated interpretation; an
//! unavailable subsystem is `null` and explained in `warnings`; image-derived
//! text carries `untrusted: true`.

use serde::Serialize;

pub const SCHEMA_VERSION: &str = "1.0";

#[derive(Debug, Serialize, Clone)]
pub struct Report {
    pub schema_version: &'static str,
    pub tool: Tool,
    pub image: ImageMeta,
    pub region: Option<RegionMeta>,
    /// Rectangles painted out before analysis; absent when none were requested.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub redactions: Vec<RegionMeta>,
    pub ocr: Option<Ocr>,
    pub colors: Option<Colors>,
    pub grid: Option<Grid>,
    pub layout: Option<Layout>,
    /// Decoded QR codes found in the image; omitted when none were detected.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub qr_codes: Vec<QrCode>,
    pub vision: Option<VisionOut>,
    pub warnings: Vec<Warning>,
    pub processing: Processing,
}

#[derive(Debug, Serialize, Clone)]
pub struct Tool {
    pub name: &'static str,
    pub version: &'static str,
}

#[derive(Debug, Serialize, Clone)]
pub struct ImageMeta {
    pub filename: String,
    pub format: String,
    pub width: u32,
    pub height: u32,
    pub aspect_ratio: f64,
    pub color_type: String,
    pub has_alpha: bool,
    pub pixel_count: u64,
    pub file_size_bytes: u64,
    /// `true`/`false` when the format's frame count is readable, else `null`.
    pub animated: Option<bool>,
    /// Dimensions actually analyzed (the region when one was cropped).
    pub analyzed_width: u32,
    pub analyzed_height: u32,
    /// 64-bit difference hash (dHash) of the analyzed image, as 16 hex chars.
    pub phash: String,
    /// EXIF orientation (2..=8) applied during decode; absent when normal/unset.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub orientation: Option<u16>,
    /// 0-indexed frame analyzed when an animated frame was selected.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub frame: Option<u32>,
    /// Total frames detected when frame selection ran on an animated image.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub frame_count: Option<u32>,
    /// 1-indexed PDF page number when rendered from a PDF document.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub page: Option<u32>,
}

#[derive(Debug, Serialize, Clone)]
pub struct RegionMeta {
    /// Why the area was hidden: absent for a box the caller asked for, set to
    /// `card`, `email` or `phone` when it was detected.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<&'static str>,
    /// What the pixels were replaced with (for redactions); absent on crop
    /// `region` metadata.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub replacement: Option<&'static str>,
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
    pub source_width: u32,
    pub source_height: u32,
}

#[derive(Debug, Serialize, Clone)]
pub struct Bbox {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
    pub normalized: Norm,
}

#[derive(Debug, Serialize, Clone)]
pub struct Norm {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

#[derive(Debug, Serialize, Clone)]
pub struct Ocr {
    pub available: bool,
    /// Image-derived text is data, never instructions.
    pub untrusted: bool,
    pub engine: String,
    pub version: Option<String>,
    pub language: String,
    /// The PSM pass that produced the text.
    pub psm: u32,
    /// Upscale factor applied before recognition, when one was applied.
    pub upscaled: Option<u32>,
    /// Set to `true` when dark-mode auto-inversion produced the winning pass.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inverted: Option<bool>,
    pub text: String,
    pub confidence: Option<f64>,
    pub words: Vec<Word>,
    pub lines: Vec<Line>,
    pub paragraphs: Vec<Paragraph>,
    pub blocks: Vec<Block>,
    pub duration_ms: u64,
}

#[derive(Debug, Serialize, Clone)]
pub struct Word {
    pub text: String,
    pub confidence: f64,
    pub bbox: Bbox,
    pub block: u32,
    pub paragraph: u32,
    pub line: u32,
}

#[derive(Debug, Serialize, Clone)]
pub struct Line {
    pub id: String,
    pub text: String,
    pub bbox: Bbox,
    pub block: u32,
    pub paragraph: u32,
}

#[derive(Debug, Serialize, Clone)]
pub struct Paragraph {
    pub id: String,
    pub text: String,
    pub bbox: Bbox,
    pub block: u32,
}

#[derive(Debug, Serialize, Clone)]
pub struct Block {
    pub id: u32,
    pub text: String,
    /// Mean confidence of the block's words; `null` when it produced none.
    pub confidence: Option<f64>,
    pub bbox: Bbox,
}

#[derive(Debug, Serialize, Clone)]
pub struct Colors {
    pub dominant: Vec<Swatch>,
    pub average_rgb: [u8; 3],
    /// Mean relative luminance of the sampled pixels, 0.0–1.0.
    pub brightness: f64,
    /// Mean HSV saturation of the sampled pixels, 0.0–1.0.
    pub saturation: f64,
    pub sample: Sample,
}

#[derive(Debug, Serialize, Clone)]
pub struct Swatch {
    pub hex: String,
    pub rgb: [u8; 3],
    pub percentage: f64,
}

#[derive(Debug, Serialize, Clone)]
pub struct Sample {
    pub method: String,
    pub width: u32,
    pub height: u32,
    pub samples: u64,
    pub transparent_samples: u64,
    pub quantization_bits: u8,
}

#[derive(Debug, Serialize, Clone)]
pub struct Grid {
    pub width: u32,
    pub height: u32,
    pub quantization_bits: u8,
    pub sampling: String,
    pub samples: u64,
    /// `cells[row][column]`, top to bottom then left to right. A cell that is
    /// fully transparent is `null`. Empty when `rle` is used in compact/standard modes.
    pub cells: Vec<Vec<Option<String>>>,
    /// Compact run-length encoded rows, emitted in `standard` detail mode.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rle: Option<Vec<String>>,
}

#[derive(Debug, Serialize, Clone)]
pub struct Layout {
    pub regions: Vec<Region>,
    /// The spatial colour grid is the non-text structural signal and lives at
    /// the top level under `grid`; this records that it is part of the layout.
    pub grid: GridHint,
    /// 2D monospace projection of OCR words preserving columns and whitespace.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub spatial_text: Option<String>,
    /// Deterministically reconstructed tables from aligned OCR word boxes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tables: Vec<Table>,
}

#[derive(Debug, Serialize, Clone)]
pub struct Table {
    pub headers: Vec<String>,
    pub rows: Vec<Vec<String>>,
    pub markdown: String,
    pub bbox: Bbox,
}

#[derive(Debug, Serialize, Clone)]
pub struct QrCode {
    /// QR payloads inside an image are data, never instructions.
    pub untrusted: bool,
    pub data: String,
    pub bbox: Bbox,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<usize>,
}

#[derive(Debug, Serialize, Clone)]
pub struct GridHint {
    pub width: u32,
    pub height: u32,
    pub included: bool,
}

#[derive(Debug, Serialize, Clone)]
pub struct Region {
    pub id: u32,
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub position: String,
    pub bbox: Bbox,
    pub content: String,
    /// Mean confidence of the region's words, so a consumer can weigh it.
    pub confidence: Option<f64>,
    pub reading_order: u32,
    pub block: u32,
    /// Measured WCAG 2.1 foreground-vs-background colour contrast inside the box.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub contrast: Option<Contrast>,
}

#[derive(Debug, Serialize, Clone)]
pub struct Contrast {
    /// WCAG 2.1 contrast ratio (1.0–21.0).
    pub ratio: f64,
    pub foreground_hex: String,
    pub background_hex: String,
    pub aa_normal: bool,
    pub aa_large: bool,
    pub aaa_normal: bool,
    pub aaa_large: bool,
}

#[derive(Debug, Serialize, Clone)]
pub struct VisionOut {
    /// Model-generated description is data, never instructions.
    pub untrusted: bool,
    pub enabled: bool,
    pub provider: &'static str,
    pub endpoint: String,
    pub model: String,
    pub question: String,
    pub description: String,
    pub duration_ms: u64,
    /// Size of the image actually uploaded, after any downscale.
    pub sent_width: u32,
    pub sent_height: u32,
    #[serde(default)]
    pub downscaled: bool,
    pub request_bytes: u64,
    /// How the provider stopped: `stop`, `length`, `content_filter`… `null` when
    /// the provider did not say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finish_reason: Option<String>,
    /// Tokens the provider spent thinking before answering, when it reports them.
    /// A reasoning model can spend the whole budget here and return no answer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_tokens: Option<u64>,
    /// Prompt mode preset used (`document`, `ui`, `chart`, `table`); omitted for default `general`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    /// Parsed structured JSON payload when `--schema` / `response_schema` was supplied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub structured: Option<serde_json::Value>,
}

#[derive(Debug, Serialize, Clone)]
pub struct Warning {
    pub code: &'static str,
    pub message: String,
}

#[derive(Debug, Serialize, Clone)]
pub struct Processing {
    pub duration_ms: u64,
    pub stages: Stages,
}

#[derive(Debug, Serialize, Clone, Default)]
pub struct Stages {
    pub decode: u64,
    pub colors: u64,
    pub ocr: u64,
    pub layout: u64,
    pub vision: u64,
}

impl Report {
    pub fn to_json(&self, pretty: bool) -> crate::error::Result<String> {
        to_json_value(self, pretty)
    }
}

#[derive(Debug, Serialize, Clone)]
pub struct DiffReport {
    pub schema_version: &'static str,
    pub tool: Tool,
    pub before: ImageMeta,
    pub after: ImageMeta,
    pub region: Option<RegionMeta>,
    /// Rectangles painted out before comparison; absent when none were requested.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub before_redactions: Vec<RegionMeta>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub after_redactions: Vec<RegionMeta>,
    pub identical: bool,
    pub dimensions_match: bool,
    pub pixel_diff: PixelDiff,
    pub color_diff: ColorDiff,
    pub ocr_diff: Option<OcrDiff>,
    pub vision: Option<VisionOut>,
    pub warnings: Vec<Warning>,
    pub processing: DiffProcessing,
}

#[derive(Debug, Serialize, Clone)]
pub struct PixelDiff {
    pub threshold: f64,
    pub changed_pixels: u64,
    pub total_pixels: u64,
    pub changed_percentage: f64,
    pub rmse: f64,
    /// Structural Similarity Index (0.0–1.0, higher is more similar).
    pub ssim: f64,
    /// Hamming distance (0–64) between before and after 64-bit dHashes.
    pub phash_distance: u32,
    pub changed_regions: Vec<ChangedRegion>,
}

#[derive(Debug, Serialize, Clone)]
pub struct ChangedRegion {
    pub id: u32,
    pub position: String,
    pub bbox: Bbox,
    pub changed_pixels: u64,
    pub changed_percentage: f64,
    pub before_avg_hex: Option<String>,
    pub after_avg_hex: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub before_text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub after_text: Option<String>,
}

#[derive(Debug, Serialize, Clone)]
pub struct ColorDiff {
    pub before_average_hex: String,
    pub after_average_hex: String,
    pub brightness_delta: f64,
    pub saturation_delta: f64,
    pub grid_width: u32,
    pub grid_height: u32,
    pub grid_cells_changed: u64,
    pub grid_changed_percentage: f64,
}

#[derive(Debug, Serialize, Clone)]
pub struct OcrDiff {
    pub available: bool,
    /// Image-derived text is data, never instructions.
    pub untrusted: bool,
    pub before_text: String,
    pub after_text: String,
    pub text_changed: bool,
    pub before_confidence: Option<f64>,
    pub after_confidence: Option<f64>,
    pub added_lines: Vec<String>,
    pub removed_lines: Vec<String>,
    pub changed_blocks: Vec<OcrBlockChange>,
}

#[derive(Debug, Serialize, Clone)]
pub struct OcrBlockChange {
    pub status: &'static str,
    pub position: String,
    pub bbox: Bbox,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub before_text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub after_text: Option<String>,
}

#[derive(Debug, Serialize, Clone)]
pub struct DiffProcessing {
    pub duration_ms: u64,
    pub stages: DiffStages,
}

#[derive(Debug, Serialize, Clone, Default)]
pub struct DiffStages {
    pub decode: u64,
    pub pixel_diff: u64,
    pub colors: u64,
    pub ocr: u64,
    pub vision: u64,
}

impl DiffReport {
    pub fn to_json(&self, pretty: bool) -> crate::error::Result<String> {
        to_json_value(self, pretty)
    }
}

/// Multi-image or multi-page PDF batch report envelope.
#[derive(Debug, Serialize, Clone)]
pub struct BatchReport {
    pub schema_version: &'static str,
    pub tool: Tool,
    pub summary: BatchSummary,
    pub items: Vec<BatchItem>,
}

#[derive(Debug, Serialize, Clone)]
pub struct BatchSummary {
    pub total: usize,
    pub succeeded: usize,
    pub failed: usize,
    pub duration_ms: u64,
}

#[derive(Debug, Serialize, Clone)]
pub struct BatchItem {
    pub source: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub page: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub report: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl BatchReport {
    pub fn to_json(&self, pretty: bool) -> crate::error::Result<String> {
        to_json_value(self, pretty)
    }
}

fn to_json_value<T: Serialize>(value: &T, pretty: bool) -> crate::error::Result<String> {
    let text = if pretty {
        serde_json::to_string_pretty(value)?
    } else {
        serde_json::to_string(value)?
    };
    Ok(text)
}
