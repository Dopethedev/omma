//! PDF page rasterization via `pdftoppm` (poppler-utils), fed over stdin with
//! PNG output read directly from stdout — no temporary files written.

use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::error::{Error, Result};

/// Detect PDF content by magic header (`%PDF-`) rather than file extension.
pub fn is_pdf(bytes: &[u8]) -> bool {
    let trimmed = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    let prefix = &trimmed[..trimmed.len().min(32)];
    let trimmed = prefix
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .map(|pos| &prefix[pos..])
        .unwrap_or(&[]);
    trimmed.starts_with(b"%PDF-")
}

/// Locate the `pdftoppm` binary on `PATH`, verifying execute bits on Unix.
pub fn backend_path() -> Option<PathBuf> {
    which_exec("pdftoppm")
}

/// Parse a 1-indexed page specification like `"1"`, `"1-3"`, or `"1,3,5-7"`
/// into sorted, deduplicated page numbers, bounded by `max_pages`.
pub fn parse_pages(spec: &str, max_pages: usize) -> Result<Vec<u32>> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return Err(Error::Usage(
            "--pages cannot be empty; expected e.g. 1, 1-3, or 1,3,5".to_string(),
        ));
    }
    let mut pages = Vec::new();
    for part in trimmed.split(',') {
        let part = part.trim();
        if part.is_empty() {
            return Err(Error::Usage(format!("malformed page selector in {spec:?}")));
        }
        if let Some((start_s, end_s)) = part.split_once('-') {
            let start: u32 = start_s.trim().parse().map_err(|_| {
                Error::Usage(format!("invalid page number {start_s:?} in {spec:?}"))
            })?;
            let end: u32 = end_s
                .trim()
                .parse()
                .map_err(|_| Error::Usage(format!("invalid page number {end_s:?} in {spec:?}")))?;
            if start == 0 || end == 0 {
                return Err(Error::Usage(
                    "PDF page numbers are 1-indexed (minimum 1)".to_string(),
                ));
            }
            if end < start {
                return Err(Error::Usage(format!(
                    "inverted page range {start}-{end} in {spec:?}"
                )));
            }
            let span = (end - start) as usize + 1;
            if pages.len().saturating_add(span) > max_pages {
                return Err(Error::Usage(format!(
                    "requested page selection exceeds the configured limit of {max_pages} pages"
                )));
            }
            for p in start..=end {
                pages.push(p);
            }
        } else {
            let page: u32 = part
                .parse()
                .map_err(|_| Error::Usage(format!("invalid page number {part:?} in {spec:?}")))?;
            if page == 0 {
                return Err(Error::Usage(
                    "PDF page numbers are 1-indexed (minimum 1)".to_string(),
                ));
            }
            pages.push(page);
        }
    }
    pages.sort_unstable();
    pages.dedup();
    if pages.len() > max_pages {
        return Err(Error::Usage(format!(
            "requested {} pages, exceeding the configured limit of {max_pages} pages",
            pages.len()
        )));
    }
    Ok(pages)
}

/// Render a single 1-indexed PDF page to PNG bytes via `pdftoppm`.
pub fn render_page(
    pdf_bytes: &[u8],
    page: u32,
    dpi: u32,
    timeout_seconds: u64,
    max_png_bytes: u64,
) -> Result<Vec<u8>> {
    let Some(bin) = backend_path() else {
        return Err(Error::UnsupportedFormat(
            "PDF input requires `pdftoppm` (poppler-utils / poppler) to be installed on PATH"
                .to_string(),
        ));
    };

    let mut command = Command::new(&bin);
    command
        .arg("-png")
        .arg("-r")
        .arg(dpi.to_string())
        .arg("-f")
        .arg(page.to_string())
        .arg("-l")
        .arg(page.to_string())
        .arg("-singlefile")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }

    let mut child = command
        .spawn()
        .map_err(|err| Error::Decode(format!("cannot run pdftoppm: {err}")))?;
    let pid = child.id();

    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| Error::Decode("pdftoppm stdin pipe unavailable".to_string()))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| Error::Decode("pdftoppm stdout pipe unavailable".to_string()))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| Error::Decode("pdftoppm stderr pipe unavailable".to_string()))?;

    let payload = pdf_bytes.to_vec();
    let writer = std::thread::spawn(move || {
        let _ = stdin.write_all(&payload);
        let _ = stdin.flush();
    });
    let out_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout
            .take(max_png_bytes.saturating_add(1))
            .read_to_end(&mut buf);
        buf
    });
    let err_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stderr.take(16 * 1024).read_to_end(&mut buf);
        String::from_utf8_lossy(&buf).into_owned()
    });

    let deadline = Instant::now() + Duration::from_secs(timeout_seconds.max(1));
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    terminate(pid, &mut child);
                    let _ = writer.join();
                    let _ = out_reader.join();
                    let _ = err_reader.join();
                    return Err(Error::Decode(format!(
                        "pdftoppm timed out after {}s rendering page {page}",
                        timeout_seconds.max(1)
                    )));
                }
                std::thread::sleep(Duration::from_millis(15));
            }
            Err(err) => {
                terminate(pid, &mut child);
                let _ = writer.join();
                let _ = out_reader.join();
                let _ = err_reader.join();
                return Err(Error::Decode(format!("pdftoppm wait failed: {err}")));
            }
        }
    };

    let _ = writer.join();
    let png = out_reader.join().unwrap_or_default();
    let err_text = err_reader.join().unwrap_or_default();

    if !status.success() {
        let detail = err_text.trim();
        return Err(Error::Decode(if detail.is_empty() {
            format!("pdftoppm failed on page {page} ({status})")
        } else {
            format!("pdftoppm failed on page {page}: {detail}")
        }));
    }
    if png.len() as u64 > max_png_bytes {
        return Err(Error::TooLarge {
            size: png.len() as u64,
            limit: max_png_bytes,
        });
    }
    if png.is_empty() {
        return Err(Error::Decode(format!(
            "PDF page {page} does not exist or produced empty output"
        )));
    }
    Ok(png)
}

fn terminate(pid: u32, child: &mut std::process::Child) {
    #[cfg(unix)]
    if pid > 0 {
        unsafe {
            libc::kill(-(pid as libc::pid_t), libc::SIGKILL);
        }
    }
    #[cfg(not(unix))]
    let _ = pid;
    let _ = child.kill();
    let _ = child.wait();
}

pub(crate) fn which_exec(name: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(name);
        if is_executable(&candidate) {
            return Some(candidate);
        }
        #[cfg(windows)]
        {
            let exe = dir.join(format!("{name}.exe"));
            if is_executable(&exe) {
                return Some(exe);
            }
        }
    }
    None
}

fn is_executable(path: &std::path::Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        (meta.permissions().mode() & 0o111) != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_pdf_magic_header() {
        assert!(is_pdf(b"%PDF-1.7\n..."));
        assert!(is_pdf(b"\xEF\xBB\xBF%PDF-1.4\n"));
        assert!(!is_pdf(b"\x89PNG\r\n\x1a\n"));
        assert!(!is_pdf(b"<svg></svg>"));
    }

    #[test]
    fn parses_valid_page_specs_and_rejects_bad_ones() {
        assert_eq!(parse_pages("1", 10).unwrap(), vec![1]);
        assert_eq!(parse_pages("1-3", 10).unwrap(), vec![1, 2, 3]);
        assert_eq!(parse_pages("3,1,2-4", 10).unwrap(), vec![1, 2, 3, 4]);
        assert!(parse_pages("0", 10).is_err());
        assert!(parse_pages("5-2", 10).is_err());
        assert!(parse_pages("1-25", 10).is_err());
        assert!(parse_pages("", 10).is_err());
    }
}
