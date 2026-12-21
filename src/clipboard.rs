//! OS clipboard image reading via native system utilities (`wl-paste`, `xclip`,
//! `pngpaste`/`osascript`, or PowerShell) with bounded reads and timeouts.
//!
//! Zero C/X11/Wayland build dependencies, keeping cross-compilation clean.

use std::io::Read;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::error::{Error, Result};
use crate::pdf::which_exec;

const CLIPBOARD_TIMEOUT: Duration = Duration::from_secs(5);

/// Name of the first available clipboard image utility on this host, for `doctor`.
pub fn available_tool() -> Option<&'static str> {
    #[cfg(target_os = "macos")]
    {
        if which_exec("pngpaste").is_some() {
            return Some("pngpaste");
        }
        if which_exec("osascript").is_some() {
            return Some("osascript");
        }
        None
    }
    #[cfg(target_os = "windows")]
    {
        if which_exec("powershell").is_some() {
            return Some("powershell");
        }
        None
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let wayland = std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty());
        let x11 = std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty());
        if wayland && which_exec("wl-paste").is_some() {
            return Some("wl-paste");
        }
        if x11 && which_exec("xclip").is_some() {
            return Some("xclip");
        }
        if which_exec("wl-paste").is_some() {
            return Some("wl-paste");
        }
        if which_exec("xclip").is_some() {
            return Some("xclip");
        }
        None
    }
}

/// Read an image from the system clipboard, enforcing `limit` bytes.
pub fn read_image(limit: u64) -> Result<(Vec<u8>, u64)> {
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let wayland = std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty());
        let x11 = std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty());
        let mut tried_any = false;
        let mut last_err: Option<String> = None;

        let mut candidates: Vec<(&str, Vec<&str>)> = Vec::new();
        if wayland && which_exec("wl-paste").is_some() {
            candidates.push(("wl-paste", vec!["--no-newline", "--type", "image/png"]));
            candidates.push(("wl-paste", vec!["--no-newline", "--type", "image/jpeg"]));
            candidates.push(("wl-paste", vec!["--no-newline", "--type", "image/webp"]));
        }
        if x11 && which_exec("xclip").is_some() {
            candidates.push((
                "xclip",
                vec!["-selection", "clipboard", "-t", "image/png", "-o"],
            ));
            candidates.push((
                "xclip",
                vec!["-selection", "clipboard", "-t", "image/jpeg", "-o"],
            ));
        }
        if candidates.is_empty() {
            if which_exec("wl-paste").is_some() {
                candidates.push(("wl-paste", vec!["--no-newline", "--type", "image/png"]));
            }
            if which_exec("xclip").is_some() {
                candidates.push((
                    "xclip",
                    vec!["-selection", "clipboard", "-t", "image/png", "-o"],
                ));
            }
        }

        for (bin, args) in candidates {
            tried_any = true;
            match run_capture(bin, &args, limit) {
                Ok(bytes) if !bytes.is_empty() => {
                    let size = bytes.len() as u64;
                    return Ok((bytes, size));
                }
                Ok(_) => last_err = Some("clipboard does not contain an image".to_string()),
                Err(Error::TooLarge { size, limit }) => {
                    return Err(Error::TooLarge { size, limit });
                }
                Err(err) => last_err = Some(err.to_string()),
            }
        }

        if !tried_any {
            return Err(Error::Decode(
                "clipboard image input requires `wl-paste` (Wayland) or `xclip` (X11)".to_string(),
            ));
        }
        Err(Error::Decode(last_err.unwrap_or_else(|| {
            "clipboard does not contain an image".to_string()
        })))
    }

    #[cfg(target_os = "macos")]
    {
        if which_exec("pngpaste").is_some() {
            let bytes = run_capture("pngpaste", &["-"], limit)?;
            if bytes.is_empty() {
                return Err(Error::Decode(
                    "clipboard does not contain an image".to_string(),
                ));
            }
            let size = bytes.len() as u64;
            return Ok((bytes, size));
        }
        Err(Error::Decode(
            "clipboard image input on macOS requires `pngpaste` (`brew install pngpaste`)"
                .to_string(),
        ))
    }

    #[cfg(target_os = "windows")]
    {
        let script = "Add-Type -AssemblyName System.Windows.Forms; \
                      $img = [System.Windows.Forms.Clipboard]::GetImage(); \
                      if ($null -eq $img) { exit 2 }; \
                      $ms = New-Object System.IO.MemoryStream; \
                      $img.Save($ms, [System.Drawing.Imaging.ImageFormat]::Png); \
                      [Console]::OpenStandardOutput().Write($ms.ToArray(), 0, $ms.Length)";
        let bytes = run_capture("powershell", &["-NoProfile", "-Command", script], limit)?;
        if bytes.is_empty() {
            return Err(Error::Decode(
                "clipboard does not contain an image".to_string(),
            ));
        }
        let size = bytes.len() as u64;
        Ok((bytes, size))
    }
}

fn run_capture(bin: &str, args: &[&str], limit: u64) -> Result<Vec<u8>> {
    let mut command = Command::new(bin);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }

    let mut child = command
        .spawn()
        .map_err(|err| Error::Decode(format!("cannot run {bin}: {err}")))?;
    let pid = child.id();
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| Error::Decode(format!("{bin} stdout pipe unavailable")))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| Error::Decode(format!("{bin} stderr pipe unavailable")))?;

    let out_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout.take(limit.saturating_add(1)).read_to_end(&mut buf);
        buf
    });
    let err_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stderr.take(4096).read_to_end(&mut buf);
        String::from_utf8_lossy(&buf).into_owned()
    });

    let deadline = Instant::now() + CLIPBOARD_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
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
                    let _ = out_reader.join();
                    let _ = err_reader.join();
                    return Err(Error::Decode(format!("{bin} timed out reading clipboard")));
                }
                std::thread::sleep(Duration::from_millis(15));
            }
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = out_reader.join();
                let _ = err_reader.join();
                return Err(Error::Decode(format!("{bin} failed: {err}")));
            }
        }
    };

    let bytes = out_reader.join().unwrap_or_default();
    let err_text = err_reader.join().unwrap_or_default();

    if bytes.len() as u64 > limit {
        return Err(Error::TooLarge {
            size: bytes.len() as u64,
            limit,
        });
    }
    if !status.success() {
        let detail = err_text.trim();
        return Err(Error::Decode(if detail.is_empty() {
            format!("clipboard has no image ({bin} exited {status})")
        } else {
            format!("clipboard has no image ({bin}: {detail})")
        }));
    }
    Ok(bytes)
}
