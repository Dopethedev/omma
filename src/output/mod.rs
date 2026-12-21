//! Output rendering: one report, two presentations.

pub mod json;
pub mod text;

use crate::config::OutputFormat;
use crate::error::Result;
use crate::report::{BatchReport, DiffReport, Report};

pub fn render(report: &Report, format: OutputFormat, pretty: bool) -> Result<String> {
    match format {
        OutputFormat::Json => json::render(report, pretty),
        OutputFormat::Text => Ok(text::render(report)),
    }
}

pub fn render_diff(report: &DiffReport, format: OutputFormat, pretty: bool) -> Result<String> {
    match format {
        OutputFormat::Json => report.to_json(pretty),
        OutputFormat::Text => Ok(text::render_diff(report)),
    }
}

pub fn render_batch(report: &BatchReport, format: OutputFormat, pretty: bool) -> Result<String> {
    match format {
        OutputFormat::Json => report.to_json(pretty),
        OutputFormat::Text => Ok(text::render_batch(report)),
    }
}
