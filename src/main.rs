//! Entry point: argument dispatch and the exit-code contract.

use std::path::Path;
use std::process::ExitCode;
use std::time::Instant;

use clap::Parser;

use omma::analysis::{self, CachedOrFresh, Options};
use omma::cli::{AnalyzeArgs, Cli, Command, DiffArgs, DoctorArgs, McpAction, ServeArgs};
use omma::config::{Config, OutputFormat};
use omma::diff::{self, DiffOptions};
use omma::error::{Error, Result};
use omma::report::{BatchItem, BatchReport, BatchSummary, SCHEMA_VERSION, Tool};

fn main() -> ExitCode {
    let cli = Cli::parse();
    let code = match dispatch(cli) {
        Ok(code) => code,
        Err(err) => {
            eprintln!("omma: {err}");
            err.exit_code()
        }
    };
    ExitCode::from(code as u8)
}

fn dispatch(cli: Cli) -> Result<i32> {
    match cli.command {
        Some(Command::Analyze(args)) => analyze(*args),
        Some(Command::Diff(args)) => run_diff(*args),
        Some(Command::Doctor(args)) => doctor(args),
        Some(Command::Mcp { action }) => match action {
            McpAction::Serve(args) => serve(args),
        },
        None => analyze(cli.analyze),
    }
}

fn analyze(args: AnalyzeArgs) -> Result<i32> {
    if args.cache && args.no_cache {
        return Err(Error::Usage(
            "--cache and --no-cache contradict each other".to_string(),
        ));
    }
    if args.clipboard && !args.images.is_empty() {
        return Err(Error::Usage(
            "cannot combine --clipboard with positional image paths".to_string(),
        ));
    }
    if !args.clipboard && args.images.is_empty() {
        return Err(Error::Usage(
            "no image given; usage: omma IMAGE [IMAGE...] | omma --clipboard".to_string(),
        ));
    }

    let (mut config, used) = Config::load(args.config.as_deref())?;
    omma::init_logging(&config.logging.level);

    if let Some(languages) = args.languages() {
        config.ocr.languages = languages;
    }
    if let Some(max_colors) = args.max_colors {
        if !(1..=64).contains(&max_colors) {
            return Err(Error::Usage(format!(
                "--max-colors must be between 1 and 64, got {max_colors}"
            )));
        }
        config.colors.max_colors = max_colors;
    }
    if let Some(dpi) = args.dpi {
        config.pdf.dpi = dpi;
    }
    if args.cache {
        config.cache.enabled = true;
    } else if args.no_cache {
        config.cache.enabled = false;
    }
    if let Some(model) = &args.model {
        config.vision.model = model.clone();
    }
    let vision_mode = args.vision_mode()?;
    let annotate = args.annotate_mode()?;
    let response_schema = match &args.schema {
        Some(path) => Some(load_schema(path)?),
        None => None,
    };
    let question = args.question();
    if question.is_some() {
        config.vision.enabled = true;
    }
    // Re-validate after the command line has had its say.
    config.validate(used.as_deref())?;

    let format = args.format(config.general.default_format)?;
    let detail = args.detail(config.general.default_detail)?;
    let selection = args.selection(&config)?;
    let parsed_pages = match args.pages.as_deref() {
        Some(spec) => Some(omma::pdf::parse_pages(spec, config.pdf.max_pages)?),
        None => None,
    };

    let base_options = Options {
        colors: selection.colors,
        ocr: selection.ocr,
        layout: selection.layout,
        layout_ocr: selection.explicit && selection.layout && !selection.ocr && !args.no_ocr,
        ask: question,
        vision_mode,
        response_schema,
        annotate,
        save_annotated: args.save_annotated.clone(),
        frame: args.frame,
        page: None,
        region: args.region.clone(),
        redact: args.redact.clone(),
        redact_auto: args.redact_auto,
        // `[mcp] allowed_directories` sandboxes MCP clients, not local CLI runs.
        allowed_directories: Vec::new(),
        declared_mime: None,
        detail,
    };

    // Multi-image batch mode when 2+ paths are provided.
    if args.images.len() > 1 {
        if args.images.iter().filter(|p| p.as_str() == "-").count() > 1 {
            return Err(Error::Usage(
                "cannot read multiple batch items from stdin (`-`)".to_string(),
            ));
        }
        return run_batch_cli(
            &args.images,
            parsed_pages.as_deref(),
            &config,
            &base_options,
            format,
            args.pretty,
            args.output.as_deref(),
        );
    }

    // Single source (clipboard or one path).
    let (label, bytes, file_size) = if args.clipboard {
        let (bytes, size) = omma::clipboard::read_image(config.max_file_size_bytes())?;
        ("clipboard".to_string(), bytes, size)
    } else {
        let source = &args.images[0];
        let (bytes, size) = omma::input::read_bytes(source, config.max_file_size_bytes(), &[])?;
        (source.clone(), bytes, size)
    };

    // Multi-page PDF produces a BatchReport (one item per page).
    if omma::pdf::is_pdf(&bytes) {
        let pages = parsed_pages.unwrap_or_else(|| vec![1]);
        if pages.len() > 1 {
            let started = Instant::now();
            let mut items = Vec::with_capacity(pages.len());
            let mut succeeded = 0usize;
            let mut failed = 0usize;
            for page in pages {
                let mut opts = base_options.clone();
                opts.page = Some(page);
                match analysis::run_bytes_cached(&label, bytes.clone(), file_size, &config, &opts) {
                    Ok(outcome) => {
                        let value = outcome_to_json_value(outcome)?;
                        items.push(BatchItem {
                            source: label.clone(),
                            page: Some(page),
                            report: Some(value),
                            error: None,
                        });
                        succeeded += 1;
                    }
                    Err(err) => {
                        items.push(BatchItem {
                            source: label.clone(),
                            page: Some(page),
                            report: None,
                            error: Some(err.to_string()),
                        });
                        failed += 1;
                    }
                }
            }
            let batch = BatchReport {
                schema_version: SCHEMA_VERSION,
                tool: Tool {
                    name: "omma",
                    version: env!("CARGO_PKG_VERSION"),
                },
                summary: BatchSummary {
                    total: items.len(),
                    succeeded,
                    failed,
                    duration_ms: started.elapsed().as_millis() as u64,
                },
                items,
            };
            let rendered = omma::output::render_batch(&batch, format, args.pretty)?;
            write_output(&rendered, args.output.as_deref())?;
            return Ok(if succeeded == 0 { 1 } else { 0 });
        }
        let mut opts = base_options;
        opts.page = Some(pages[0]);
        return run_single_bytes(
            &label,
            bytes,
            file_size,
            &config,
            &opts,
            selection,
            format,
            args.pretty,
            args.output.as_deref(),
        );
    }

    // Non-PDF input: reject --pages cleanly.
    if parsed_pages.is_some() {
        return Err(Error::Usage(
            "--pages is only supported for PDF documents".to_string(),
        ));
    }

    run_single_bytes(
        &label,
        bytes,
        file_size,
        &config,
        &base_options,
        selection,
        format,
        args.pretty,
        args.output.as_deref(),
    )
}

#[allow(clippy::too_many_arguments)]
fn run_single_bytes(
    label: &str,
    bytes: Vec<u8>,
    file_size: u64,
    config: &Config,
    options: &Options,
    selection: omma::cli::Selection,
    format: OutputFormat,
    pretty: bool,
    output: Option<&Path>,
) -> Result<i32> {
    let outcome = analysis::run_bytes_cached(label, bytes, file_size, config, options)?;
    let (rendered, has_ocr, has_vision) = match outcome {
        CachedOrFresh::Fresh(report) => {
            let rendered = omma::output::render(&report, format, pretty)?;
            (rendered, report.ocr.is_some(), report.vision.is_some())
        }
        CachedOrFresh::Cached(cached) => {
            let rendered = match format {
                OutputFormat::Text => cached.text,
                OutputFormat::Json => {
                    if pretty {
                        serde_json::to_string_pretty(&cached.json)?
                    } else {
                        serde_json::to_string(&cached.json)?
                    }
                }
            };
            (rendered, cached.has_ocr, cached.has_vision)
        }
    };
    write_output(&rendered, output)?;

    // Backend exit codes: the report is written first, so a caller always has
    // the data; the code says whether what was explicitly asked for happened.
    if options.ask.is_some() && !has_vision {
        return Ok(3);
    }
    if selection.explicit && selection.ocr && !has_ocr {
        return Ok(3);
    }
    Ok(0)
}

fn run_batch_cli(
    sources: &[String],
    pages: Option<&[u32]>,
    config: &Config,
    base_options: &Options,
    format: OutputFormat,
    pretty: bool,
    output: Option<&Path>,
) -> Result<i32> {
    let started = Instant::now();
    let mut items = Vec::new();
    let mut succeeded = 0usize;
    let mut failed = 0usize;

    for source in sources {
        let (bytes, file_size) =
            match omma::input::read_bytes(source, config.max_file_size_bytes(), &[]) {
                Ok(pair) => pair,
                Err(err) => {
                    items.push(BatchItem {
                        source: source.clone(),
                        page: None,
                        report: None,
                        error: Some(err.to_string()),
                    });
                    failed += 1;
                    continue;
                }
            };

        if omma::pdf::is_pdf(&bytes) {
            let page_list: Vec<u32> = pages.map(|p| p.to_vec()).unwrap_or_else(|| vec![1]);
            for page in page_list {
                let mut opts = base_options.clone();
                opts.page = Some(page);
                match analysis::run_bytes_cached(source, bytes.clone(), file_size, config, &opts) {
                    Ok(outcome) => {
                        let value = outcome_to_json_value(outcome)?;
                        items.push(BatchItem {
                            source: source.clone(),
                            page: Some(page),
                            report: Some(value),
                            error: None,
                        });
                        succeeded += 1;
                    }
                    Err(err) => {
                        items.push(BatchItem {
                            source: source.clone(),
                            page: Some(page),
                            report: None,
                            error: Some(err.to_string()),
                        });
                        failed += 1;
                    }
                }
            }
        } else {
            match analysis::run_bytes_cached(source, bytes, file_size, config, base_options) {
                Ok(outcome) => {
                    let value = outcome_to_json_value(outcome)?;
                    items.push(BatchItem {
                        source: source.clone(),
                        page: None,
                        report: Some(value),
                        error: None,
                    });
                    succeeded += 1;
                }
                Err(err) => {
                    items.push(BatchItem {
                        source: source.clone(),
                        page: None,
                        report: None,
                        error: Some(err.to_string()),
                    });
                    failed += 1;
                }
            }
        }
    }

    let batch = BatchReport {
        schema_version: SCHEMA_VERSION,
        tool: Tool {
            name: "omma",
            version: env!("CARGO_PKG_VERSION"),
        },
        summary: BatchSummary {
            total: items.len(),
            succeeded,
            failed,
            duration_ms: started.elapsed().as_millis() as u64,
        },
        items,
    };
    let rendered = omma::output::render_batch(&batch, format, pretty)?;
    write_output(&rendered, output)?;
    Ok(if succeeded == 0 { 1 } else { 0 })
}

fn outcome_to_json_value(outcome: CachedOrFresh) -> Result<serde_json::Value> {
    match outcome {
        CachedOrFresh::Fresh(report) => Ok(serde_json::to_value(&report)?),
        CachedOrFresh::Cached(cached) => Ok(cached.json),
    }
}

fn load_schema(path: &Path) -> Result<serde_json::Value> {
    let text = std::fs::read_to_string(path).map_err(|err| match err.kind() {
        std::io::ErrorKind::NotFound => Error::NotFound(path.to_path_buf()),
        std::io::ErrorKind::PermissionDenied => Error::Permission(path.to_path_buf()),
        _ => Error::Io {
            path: path.to_path_buf(),
            source: err,
        },
    })?;
    let value: serde_json::Value = serde_json::from_str(&text).map_err(|err| {
        Error::Usage(format!(
            "--schema {} is not valid JSON: {err}",
            path.display()
        ))
    })?;
    if !value.is_object() {
        return Err(Error::Usage(format!(
            "--schema {} must be a JSON object",
            path.display()
        )));
    }
    Ok(value)
}

fn run_diff(args: DiffArgs) -> Result<i32> {
    if args.before == "-" && args.after == "-" {
        return Err(Error::Usage(
            "cannot read both before and after images from stdin (`-`)".to_string(),
        ));
    }
    let (mut config, used) = Config::load(args.config.as_deref())?;
    omma::init_logging(&config.logging.level);

    if let Some(languages) = args.languages() {
        config.ocr.languages = languages;
    }
    if let Some(model) = &args.model {
        config.vision.model = model.clone();
    }
    let question = args.question();
    if question.is_some() {
        config.vision.enabled = true;
    }
    config.validate(used.as_deref())?;

    let format = args.format(config.general.default_format)?;
    let vision_mode = args.vision_mode()?;
    let (ocr, explicit_ocr) = args.ocr_enabled(&config)?;
    let options = DiffOptions {
        ocr,
        threshold: args.threshold,
        ask: question,
        region: args.region.clone(),
        redact: args.redact.clone(),
        redact_auto: args.redact_auto,
        allowed_directories: Vec::new(),
        diff_image: args.diff_image.clone(),
        vision_mode,
    };

    let report = diff::run_paths(&args.before, &args.after, &config, &options)?;
    let rendered = omma::output::render_diff(&report, format, args.pretty)?;
    write_output(&rendered, args.output.as_deref())?;

    if options.ask.is_some() && report.vision.is_none() {
        return Ok(3);
    }
    if explicit_ocr && report.ocr_diff.is_none() {
        return Ok(3);
    }
    Ok(0)
}

fn write_output(rendered: &str, output: Option<&Path>) -> Result<()> {
    use std::io::Write;
    match output {
        Some(path) => std::fs::write(path, rendered.as_bytes()).map_err(|source| Error::Output {
            path: path.to_path_buf(),
            source,
        }),
        None => {
            let mut stdout = std::io::stdout().lock();
            let write = stdout.write_all(rendered.as_bytes()).and_then(|()| {
                if !rendered.ends_with('\n') {
                    stdout.write_all(b"\n")
                } else {
                    Ok(())
                }
            });
            match write {
                Ok(()) => Ok(()),
                Err(err) if err.kind() == std::io::ErrorKind::BrokenPipe => Ok(()),
                Err(source) => Err(Error::Output {
                    path: std::path::PathBuf::from("stdout"),
                    source,
                }),
            }
        }
    }
}

fn doctor(args: DoctorArgs) -> Result<i32> {
    let (config, used) = Config::load(args.config.as_deref())?;
    omma::init_logging(&config.logging.level);
    print!("{}", omma::doctor::render(&config, used.as_deref()));
    Ok(0)
}

fn serve(args: ServeArgs) -> Result<i32> {
    let (config, _) = Config::load(args.config.as_deref())?;
    omma::init_logging(&config.logging.level);
    match args.http {
        Some(addr) => omma::mcp::serve_http(config, &addr)?,
        None => omma::mcp::serve(config)?,
    }
    Ok(0)
}
