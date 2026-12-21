//! Command-line surface: the documented `omma IMAGE` form and the `analyze`
//! subcommand are the same analysis with the same flags.

use std::path::PathBuf;

use clap::{Args, Parser, Subcommand};

use crate::analysis::annotate::AnnotateMode;
use crate::config::{Config, Detail, OutputFormat, VisionDiffMode};
use crate::error::{Error, Result};
use crate::vision::VisionMode;

pub const DEFAULT_QUESTION: &str = "Describe this image.";

const EXIT_HELP: &str = "\
Exit codes:
  0  success, including partial results that carry warnings
  1  input, decoding or filesystem failure
  2  invalid arguments or configuration
  3  a requested processing backend failed
  4  output or serialization failure
  5  MCP server startup failure";

#[derive(Debug, Parser)]
#[command(
    name = "omma",
    version,
    about = "Turn an image into structured text an AI agent can reason about",
    after_help = EXIT_HELP
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Command>,

    #[command(flatten)]
    pub analyze: AnalyzeArgs,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Analyze an image (same as passing an image directly).
    ///
    /// Boxed: the analyse arguments grew past 200 bytes, and the enum is matched
    /// on every run while the extra indirection costs nothing.
    Analyze(Box<AnalyzeArgs>),
    /// Compare two images and report pixel, colour, layout and OCR changes.
    Diff(Box<DiffArgs>),
    /// Report versions, backends, configuration and limits.
    Doctor(DoctorArgs),
    /// Model Context Protocol server.
    Mcp {
        #[command(subcommand)]
        action: McpAction,
    },
}

#[derive(Debug, Subcommand)]
pub enum McpAction {
    /// Serve MCP over stdio.
    Serve(ServeArgs),
}

#[derive(Debug, Args)]
pub struct ServeArgs {
    /// Configuration file to use.
    #[arg(long, value_name = "FILE")]
    pub config: Option<PathBuf>,

    /// Serve MCP over Streamable HTTP on ADDR (e.g. 127.0.0.1:8787) instead of stdio.
    #[arg(long, value_name = "ADDR")]
    pub http: Option<String>,
}

#[derive(Debug, Args)]
pub struct DoctorArgs {
    /// Configuration file to use.
    #[arg(long, value_name = "FILE")]
    pub config: Option<PathBuf>,
}

#[derive(Debug, Args, Default)]
pub struct AnalyzeArgs {
    /// Image or PDF file(s) to analyze, or `-` to read from stdin. Pass multiple
    /// paths for batch mode.
    #[arg(value_name = "IMAGE")]
    pub images: Vec<String>,

    /// Read an image directly from the OS clipboard (`wl-paste`, `xclip`, `pngpaste`, PowerShell).
    #[arg(long)]
    pub clipboard: bool,

    /// Select a 0-indexed frame from an animated GIF, WebP, or APNG.
    #[arg(long, value_name = "N")]
    pub frame: Option<u32>,

    /// PDF page selection (1-indexed), e.g. `1`, `1-3`, or `1,3,5` (default: 1).
    #[arg(long, value_name = "SPEC")]
    pub pages: Option<String>,

    /// Rasterization DPI for PDF inputs (36-600, default: 150).
    #[arg(long, value_name = "DPI")]
    pub dpi: Option<u32>,

    /// Emit JSON (alias for --format json).
    #[arg(long)]
    pub json: bool,

    /// Output format: text or json.
    #[arg(long, value_name = "FORMAT")]
    pub format: Option<String>,

    /// Pretty-print JSON.
    #[arg(long)]
    pub pretty: bool,

    /// Report verbosity: full (default), standard (RLE grid, no word boxes), or summary.
    #[arg(long, value_name = "LEVEL")]
    pub detail: Option<String>,

    /// Token-budgeted summary view (alias for --detail summary).
    #[arg(long)]
    pub compact: bool,

    /// Analyze only this crop: X,Y,W,H in source-image pixels.
    #[arg(long, value_name = "X,Y,W,H")]
    pub region: Option<String>,

    /// Hide these rectangles: X,Y,W,H, repeatable. Redaction happens before OCR,
    /// colours, layout and any upload, so the area is absent from the report and
    /// from the copy a vision model sees. Coordinates are relative to the crop
    /// when --region is also given.
    #[arg(long, value_name = "X,Y,W,H", action = clap::ArgAction::Append)]
    pub redact: Vec<String>,

    /// Detect and hide card numbers, email addresses, phone numbers, SSNs and API secrets.
    #[arg(long = "redact-auto")]
    pub redact_auto: bool,

    /// Ask the configured vision model one question about the image.
    #[arg(long, value_name = "QUESTION")]
    pub ask: Option<String>,

    /// Run vision analysis with the default question.
    #[arg(long)]
    pub vision: bool,

    /// Vision prompt preset: general (default), document, ui, chart, or table.
    #[arg(long, value_name = "MODE")]
    pub mode: Option<String>,

    /// Path to a JSON Schema file for structured vision extraction (implies --vision).
    #[arg(long, value_name = "FILE")]
    pub schema: Option<PathBuf>,

    /// Overlay Set-of-Mark grounding markers on the vision copy: grid, regions, or both.
    #[arg(long, value_name = "MODE")]
    pub annotate: Option<String>,

    /// Shorthand for `--annotate grid`.
    #[arg(long = "annotate-grid")]
    pub annotate_grid: bool,

    /// Write the Set-of-Mark annotated image PNG to this path.
    #[arg(long = "save-annotated", value_name = "FILE")]
    pub save_annotated: Option<PathBuf>,

    /// Vision model name to use.
    #[arg(long, value_name = "MODEL")]
    pub model: Option<String>,

    /// OCR language(s), repeatable or comma separated (default: eng).
    #[arg(long, value_name = "LANG", value_delimiter = ',')]
    pub language: Vec<String>,

    /// Disable OCR.
    #[arg(long)]
    pub no_ocr: bool,

    /// Run OCR only (plus image metadata).
    #[arg(long)]
    pub ocr: bool,

    /// Run colour analysis only (plus image metadata).
    #[arg(long)]
    pub colors: bool,

    /// Run layout analysis only (plus image metadata).
    #[arg(long)]
    pub layout: bool,

    /// Enable the local SHA-256 disk cache for deterministic analyses.
    #[arg(long)]
    pub cache: bool,

    /// Disable the local SHA-256 disk cache for this run.
    #[arg(long = "no-cache")]
    pub no_cache: bool,

    /// Write the result to this file instead of stdout.
    #[arg(long, value_name = "FILE")]
    pub output: Option<PathBuf>,

    /// Number of dominant colours to report (1-64).
    #[arg(long, value_name = "N")]
    pub max_colors: Option<usize>,

    /// Configuration file to use.
    #[arg(long, value_name = "FILE")]
    pub config: Option<PathBuf>,
}

#[derive(Debug, Args)]
pub struct DiffArgs {
    /// Baseline ("before") image file, or `-` to read from stdin.
    #[arg(value_name = "BEFORE")]
    pub before: String,

    /// Updated ("after") image file, or `-` to read from stdin.
    #[arg(value_name = "AFTER")]
    pub after: String,

    /// Emit JSON (alias for --format json).
    #[arg(long)]
    pub json: bool,

    /// Output format: text or json.
    #[arg(long, value_name = "FORMAT")]
    pub format: Option<String>,

    /// Pretty-print JSON.
    #[arg(long)]
    pub pretty: bool,

    /// Compare only this crop: X,Y,W,H in source-image pixels.
    #[arg(long, value_name = "X,Y,W,H")]
    pub region: Option<String>,

    /// Hide these rectangles in both images before comparing: X,Y,W,H, repeatable.
    #[arg(long, value_name = "X,Y,W,H", action = clap::ArgAction::Append)]
    pub redact: Vec<String>,

    /// Detect and hide card numbers, email addresses and phone numbers in both images.
    #[arg(long = "redact-auto")]
    pub redact_auto: bool,

    /// Normalized per-channel tolerance (0.0-1.0) before a pixel counts as changed.
    #[arg(long, value_name = "FLOAT", default_value_t = crate::diff::DEFAULT_THRESHOLD)]
    pub threshold: f64,

    /// Write a highlighted visual diff PNG to this path.
    #[arg(long = "diff-image", value_name = "FILE")]
    pub diff_image: Option<PathBuf>,

    /// Ask the configured vision model to compare the two images.
    #[arg(long, value_name = "QUESTION")]
    pub ask: Option<String>,

    /// Run vision comparison with the default diff question.
    #[arg(long)]
    pub vision: bool,

    /// Vision model name to use.
    #[arg(long, value_name = "MODEL")]
    pub model: Option<String>,

    /// How to send images to the vision endpoint: side-by-side (default) or separate.
    #[arg(long = "vision-mode", value_name = "MODE")]
    pub vision_mode: Option<String>,

    /// OCR language(s), repeatable or comma separated (default: eng).
    #[arg(long, value_name = "LANG", value_delimiter = ',')]
    pub language: Vec<String>,

    /// Disable OCR comparison.
    #[arg(long)]
    pub no_ocr: bool,

    /// Require OCR comparison (exit 3 if OCR cannot run).
    #[arg(long)]
    pub ocr: bool,

    /// Write the result to this file instead of stdout.
    #[arg(long, value_name = "FILE")]
    pub output: Option<PathBuf>,

    /// Configuration file to use.
    #[arg(long, value_name = "FILE")]
    pub config: Option<PathBuf>,
}

pub const DEFAULT_DIFF_QUESTION: &str = "What changed between the BEFORE and AFTER images?";

impl DiffArgs {
    pub fn format(&self, default: OutputFormat) -> Result<OutputFormat> {
        parse_format(self.json, self.format.as_deref(), default)
    }

    pub fn ocr_enabled(&self, config: &Config) -> Result<(bool, bool)> {
        if self.no_ocr && self.ocr {
            return Err(Error::Usage(
                "--ocr and --no-ocr contradict each other".to_string(),
            ));
        }
        if self.ocr {
            Ok((true, true))
        } else if self.no_ocr {
            Ok((false, false))
        } else {
            Ok((config.ocr.enabled, false))
        }
    }

    pub fn question(&self) -> Option<String> {
        resolve_question(self.ask.as_deref(), self.vision, DEFAULT_DIFF_QUESTION)
    }

    pub fn languages(&self) -> Option<Vec<String>> {
        parse_languages(&self.language)
    }

    pub fn vision_mode(&self) -> Result<Option<VisionDiffMode>> {
        match self.vision_mode.as_deref() {
            Some(raw) => VisionDiffMode::parse(raw).map(Some).ok_or_else(|| {
                Error::Usage(format!(
                    "unknown --vision-mode {raw:?}; expected side-by-side or separate"
                ))
            }),
            None => Ok(None),
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Selection {
    pub ocr: bool,
    pub colors: bool,
    pub layout: bool,
    /// True when the caller named the subsystems explicitly.
    pub explicit: bool,
}

impl AnalyzeArgs {
    pub fn format(&self, default: OutputFormat) -> Result<OutputFormat> {
        parse_format(self.json, self.format.as_deref(), default)
    }

    pub fn detail(&self, default: Detail) -> Result<Detail> {
        let named = match self.detail.as_deref() {
            Some(raw) => Some(Detail::parse(raw).ok_or_else(|| {
                Error::Usage(format!(
                    "unknown --detail {raw:?}; expected full, standard or summary"
                ))
            })?),
            None => None,
        };
        if self.compact {
            if let Some(level) = named
                && level != Detail::Summary
            {
                return Err(Error::Usage(
                    "--compact and --detail contradict each other".to_string(),
                ));
            }
            return Ok(Detail::Summary);
        }
        Ok(named.unwrap_or(default))
    }

    pub fn selection(&self, config: &Config) -> Result<Selection> {
        if self.no_ocr && self.ocr {
            return Err(Error::Usage(
                "--ocr and --no-ocr contradict each other".to_string(),
            ));
        }
        let explicit = self.ocr || self.colors || self.layout;
        let (ocr, colors, layout) = if explicit {
            (self.ocr && !self.no_ocr, self.colors, self.layout)
        } else {
            (
                config.ocr.enabled && !self.no_ocr,
                config.colors.enabled,
                config.layout.enabled,
            )
        };
        Ok(Selection {
            ocr,
            colors,
            layout,
            explicit,
        })
    }

    /// `None` means "do not run vision".
    pub fn question(&self) -> Option<String> {
        let mode = self
            .mode
            .as_deref()
            .and_then(VisionMode::parse)
            .unwrap_or_default();
        if let Some(ask) = &self.ask {
            return Some(ask.clone());
        }
        if self.vision || self.schema.is_some() {
            return Some(mode.default_question().to_string());
        }
        None
    }

    pub fn vision_mode(&self) -> Result<VisionMode> {
        match self.mode.as_deref() {
            Some(raw) => VisionMode::parse(raw).ok_or_else(|| {
                Error::Usage(format!(
                    "unknown --mode {raw:?}; expected general, document, ui, chart or table"
                ))
            }),
            None => Ok(VisionMode::General),
        }
    }

    pub fn annotate_mode(&self) -> Result<Option<AnnotateMode>> {
        let named = match self.annotate.as_deref() {
            Some(raw) => Some(AnnotateMode::parse(raw).ok_or_else(|| {
                Error::Usage(format!(
                    "unknown --annotate {raw:?}; expected grid, regions or both"
                ))
            })?),
            None => None,
        };
        if self.annotate_grid {
            if let Some(mode) = named
                && mode != AnnotateMode::Grid
            {
                return Err(Error::Usage(
                    "--annotate-grid and --annotate contradict each other".to_string(),
                ));
            }
            return Ok(Some(AnnotateMode::Grid));
        }
        Ok(named)
    }

    pub fn languages(&self) -> Option<Vec<String>> {
        parse_languages(&self.language)
    }
}

fn parse_format(json: bool, format: Option<&str>, default: OutputFormat) -> Result<OutputFormat> {
    let named = match format {
        Some(raw) => Some(OutputFormat::parse(raw).ok_or_else(|| {
            Error::Usage(format!("unknown --format {raw:?}; expected text or json"))
        })?),
        None => None,
    };
    if json {
        if named == Some(OutputFormat::Text) {
            return Err(Error::Usage(
                "--json and --format text contradict each other".to_string(),
            ));
        }
        return Ok(OutputFormat::Json);
    }
    Ok(named.unwrap_or(default))
}

fn resolve_question(ask: Option<&str>, vision: bool, default: &str) -> Option<String> {
    if let Some(ask) = ask {
        return Some(ask.to_string());
    }
    if vision {
        return Some(default.to_string());
    }
    None
}

fn parse_languages(raw_list: &[String]) -> Option<Vec<String>> {
    if raw_list.is_empty() {
        return None;
    }
    let mut languages = Vec::new();
    for raw in raw_list {
        languages.extend(crate::config::split_languages(raw));
    }
    (!languages.is_empty()).then_some(languages)
}
