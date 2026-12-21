//! End-to-end integration tests for Tier 2 features:
//! WCAG contrast, vision modes & JSON schema extraction, Set-of-Mark overlays,
//! animated frame selection, PDF page rendering, batch mode, SHA-256 disk cache,
//! pluggable OCR backend trait, MCP resources/prompts/progress/batch, and
//! Streamable HTTP MCP transport.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;

use image::{Delay, Frame, Rgba, RgbaImage};
use omma::analysis::ocr::{OcrBackend, Outcome as OcrOutcome, analyze_with};
use omma::config::Config;
use omma::report::{Ocr, Warning};

fn omma_bin() -> &'static str {
    env!("CARGO_BIN_EXE_omma")
}

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join(name)
}

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("omma-tier2-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("mkdir");
    dir
}

/// Start a one-shot local mock OpenAI-compatible vision server that captures
/// the request body and responds with `reply_content`.
fn spawn_mock_vision(reply_content: &str) -> (String, Arc<Mutex<Option<serde_json::Value>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock vision");
    let addr = listener.local_addr().expect("addr");
    let captured = Arc::new(Mutex::new(None));
    let captured_bg = Arc::clone(&captured);
    let content = reply_content.to_string();

    thread::spawn(move || {
        let Ok((mut stream, _)) = listener.accept() else {
            return;
        };
        let mut raw = Vec::new();
        let mut buf = [0u8; 4096];
        let mut header_end = None;
        let mut content_len = 0usize;
        while let Ok(n) = stream.read(&mut buf) {
            if n == 0 {
                break;
            }
            raw.extend_from_slice(&buf[..n]);
            if header_end.is_none()
                && let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n")
            {
                header_end = Some(pos + 4);
                let head = String::from_utf8_lossy(&raw[..pos]);
                for line in head.lines() {
                    if let Some((k, v)) = line.split_once(':')
                        && k.trim().eq_ignore_ascii_case("content-length")
                    {
                        content_len = v.trim().parse().unwrap_or(0);
                    }
                }
            }
            if let Some(end) = header_end
                && raw.len() >= end + content_len
            {
                break;
            }
        }
        if let Some(end) = header_end {
            let body_slice = &raw[end..(end + content_len).min(raw.len())];
            if let Ok(parsed) = serde_json::from_slice::<serde_json::Value>(body_slice) {
                *captured_bg.lock().unwrap() = Some(parsed);
            }
        }
        let resp_body = serde_json::json!({
            "choices": [{
                "finish_reason": "stop",
                "message": { "content": content }
            }]
        })
        .to_string();
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            resp_body.len(),
            resp_body
        );
        let _ = stream.write_all(resp.as_bytes());
        let _ = stream.flush();
    });

    (format!("http://{addr}/v1/chat/completions"), captured)
}

#[test]
fn wcag_contrast_is_measured_for_layout_text_regions() {
    if omma::analysis::ocr::backend().is_none() {
        return;
    }
    let out = Command::new(omma_bin())
        .args([fixture("text.png").to_str().unwrap(), "--json"])
        .output()
        .expect("run omma");
    assert_eq!(out.status.code(), Some(0));
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).expect("json");
    let regions = report["layout"]["regions"].as_array().expect("regions");
    assert!(!regions.is_empty(), "expected at least one text region");
    let contrast = regions[0]["contrast"].as_object().expect("contrast object");
    let ratio = contrast["ratio"].as_f64().expect("ratio");
    assert!(
        ratio >= 4.5,
        "black text on light bg should pass AA, got {ratio}"
    );
    assert_eq!(contrast["aa_normal"].as_bool(), Some(true));
}

#[test]
fn vision_mode_schema_and_set_of_mark_work_end_to_end() {
    let dir = scratch("vision-schema");
    let schema_path = dir.join("invoice.schema.json");
    std::fs::write(
        &schema_path,
        r#"{"type":"object","properties":{"vendor":{"type":"string"},"total":{"type":"number"}},"required":["vendor","total"]}"#,
    )
    .expect("write schema");
    let annotated_path = dir.join("annotated.png");

    let (endpoint, captured) =
        spawn_mock_vision("```json\n{\"vendor\":\"Acme\",\"total\":42.5}\n```");

    let out = Command::new(omma_bin())
        .args([
            fixture("text.png").to_str().unwrap(),
            "--no-ocr",
            "--mode",
            "document",
            "--schema",
            schema_path.to_str().unwrap(),
            "--annotate",
            "both",
            "--save-annotated",
            annotated_path.to_str().unwrap(),
            "--model",
            "test-vlm",
            "--json",
        ])
        .env("OMMA_VISION_ENDPOINT", &endpoint)
        .output()
        .expect("run omma");

    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).expect("json");
    assert_eq!(report["vision"]["mode"].as_str(), Some("document"));
    assert_eq!(
        report["vision"]["structured"]["vendor"].as_str(),
        Some("Acme")
    );
    assert_eq!(report["vision"]["structured"]["total"].as_f64(), Some(42.5));
    assert!(annotated_path.is_file(), "annotated PNG must be written");

    let req = captured
        .lock()
        .unwrap()
        .clone()
        .expect("captured vision request");
    assert_eq!(req["response_format"]["type"].as_str(), Some("json_schema"));
    assert_eq!(
        req["response_format"]["json_schema"]["name"].as_str(),
        Some("omma_extraction")
    );
    let sys_prompt = req["messages"][0]["content"].as_str().unwrap_or("");
    assert!(
        sys_prompt.contains("Set-of-Mark") && sys_prompt.contains("coordinate grid"),
        "expected Set-of-Mark hint in system prompt, got: {sys_prompt}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn animated_gif_frame_selection_decodes_each_frame_and_rejects_out_of_range() {
    let dir = scratch("gif-frames");
    let gif_path = dir.join("two_frames.gif");

    // Frame 0: solid red; Frame 1: solid blue.
    let f0 = Frame::from_parts(
        RgbaImage::from_pixel(16, 16, Rgba([240, 20, 20, 255])),
        0,
        0,
        Delay::from_numer_denom_ms(100, 1),
    );
    let f1 = Frame::from_parts(
        RgbaImage::from_pixel(16, 16, Rgba([20, 40, 240, 255])),
        0,
        0,
        Delay::from_numer_denom_ms(100, 1),
    );
    {
        let file = std::fs::File::create(&gif_path).expect("create gif");
        let mut encoder = image::codecs::gif::GifEncoder::new(file);
        encoder.encode_frames(vec![f0, f1]).expect("encode frames");
    }

    let out0 = Command::new(omma_bin())
        .args([
            gif_path.to_str().unwrap(),
            "--no-ocr",
            "--frame",
            "0",
            "--json",
        ])
        .output()
        .expect("run frame 0");
    assert_eq!(out0.status.code(), Some(0));
    let r0: serde_json::Value = serde_json::from_slice(&out0.stdout).expect("json 0");
    assert_eq!(r0["image"]["frame"].as_u64(), Some(0));
    assert_eq!(r0["image"]["frame_count"].as_u64(), Some(2));
    assert_eq!(r0["image"]["animated"].as_bool(), Some(true));
    assert!(r0["colors"]["average_rgb"][0].as_u64().unwrap() > 180);

    let out1 = Command::new(omma_bin())
        .args([
            gif_path.to_str().unwrap(),
            "--no-ocr",
            "--frame",
            "1",
            "--json",
        ])
        .output()
        .expect("run frame 1");
    assert_eq!(out1.status.code(), Some(0));
    let r1: serde_json::Value = serde_json::from_slice(&out1.stdout).expect("json 1");
    assert_eq!(r1["image"]["frame"].as_u64(), Some(1));
    assert_eq!(r1["image"]["frame_count"].as_u64(), Some(2));
    assert!(r1["colors"]["average_rgb"][2].as_u64().unwrap() > 180);

    let out_oob = Command::new(omma_bin())
        .args([
            gif_path.to_str().unwrap(),
            "--no-ocr",
            "--frame",
            "5",
            "--json",
        ])
        .output()
        .expect("run frame 5");
    assert_eq!(out_oob.status.code(), Some(2));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn batch_mode_processes_multiple_images_and_records_partial_errors() {
    let out = Command::new(omma_bin())
        .args([
            fixture("text.png").to_str().unwrap(),
            fixture("qr.png").to_str().unwrap(),
            "/nonexistent/missing.png",
            "--no-ocr",
            "--compact",
            "--json",
        ])
        .output()
        .expect("run batch");
    assert_eq!(out.status.code(), Some(0));
    let batch: serde_json::Value = serde_json::from_slice(&out.stdout).expect("batch json");
    assert_eq!(batch["schema_version"].as_str(), Some("1.0"));
    assert_eq!(batch["summary"]["total"].as_u64(), Some(3));
    assert_eq!(batch["summary"]["succeeded"].as_u64(), Some(2));
    assert_eq!(batch["summary"]["failed"].as_u64(), Some(1));
    assert!(batch["items"][0]["report"]["image"]["width"].as_u64() == Some(600));
    assert_eq!(
        batch["items"][1]["report"]["qr_codes"][0]["data"].as_str(),
        Some("https://omma.dev")
    );
    assert!(batch["items"][2]["error"].as_str().is_some());
}

#[test]
fn disk_cache_stores_deterministic_runs_and_skips_redacted_runs() {
    let dir = scratch("cache");
    let cache_dir = dir.join("cache");

    let run = |extra: &[&str]| {
        let mut cmd = Command::new(omma_bin());
        cmd.args([
            fixture("qr.png").to_str().unwrap(),
            "--no-ocr",
            "--cache",
            "--json",
        ]);
        cmd.args(extra);
        cmd.env("OMMA_CACHE_DIR", &cache_dir);
        cmd.output().expect("run omma")
    };

    let first = run(&[]);
    assert_eq!(first.status.code(), Some(0));
    let entries_after_first: Vec<_> = std::fs::read_dir(&cache_dir)
        .expect("read cache dir")
        .flatten()
        .collect();
    assert_eq!(entries_after_first.len(), 1, "expected 1 cache entry");

    let second = run(&[]);
    assert_eq!(second.status.code(), Some(0));
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&first.stdout).unwrap()["image"]["phash"],
        serde_json::from_slice::<serde_json::Value>(&second.stdout).unwrap()["image"]["phash"],
    );

    // Redacted runs must NEVER write to disk cache.
    let redacted = run(&["--redact", "0,0,10,10"]);
    assert_eq!(redacted.status.code(), Some(0));
    let entries_after_redact: Vec<_> = std::fs::read_dir(&cache_dir)
        .expect("read cache dir")
        .flatten()
        .collect();
    assert_eq!(
        entries_after_redact.len(),
        1,
        "redacted run must not create a cache entry"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn pdf_pages_are_rendered_when_pdftoppm_is_available() {
    if omma::pdf::backend_path().is_none() {
        return;
    }
    let dir = scratch("pdf");
    let pdf_path = dir.join("two_pages.pdf");
    // Minimal valid 2-page PDF with Helvetica text on each page.
    let pdf = build_two_page_pdf();
    std::fs::write(&pdf_path, pdf).expect("write pdf");

    let single = Command::new(omma_bin())
        .args([
            pdf_path.to_str().unwrap(),
            "--pages",
            "1",
            "--no-ocr",
            "--json",
        ])
        .output()
        .expect("run pdf page 1");
    assert_eq!(
        single.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&single.stderr)
    );
    let r1: serde_json::Value = serde_json::from_slice(&single.stdout).expect("json");
    assert_eq!(r1["image"]["page"].as_u64(), Some(1));
    assert!(r1["image"]["width"].as_u64().unwrap_or(0) > 100);

    let multi = Command::new(omma_bin())
        .args([
            pdf_path.to_str().unwrap(),
            "--pages",
            "1-2",
            "--no-ocr",
            "--compact",
            "--json",
        ])
        .output()
        .expect("run pdf pages 1-2");
    assert_eq!(multi.status.code(), Some(0));
    let batch: serde_json::Value = serde_json::from_slice(&multi.stdout).expect("batch json");
    assert_eq!(batch["summary"]["total"].as_u64(), Some(2));
    assert_eq!(batch["summary"]["succeeded"].as_u64(), Some(2));
    assert_eq!(batch["items"][0]["page"].as_u64(), Some(1));
    assert_eq!(batch["items"][1]["page"].as_u64(), Some(2));

    let _ = std::fs::remove_dir_all(&dir);
}

fn build_two_page_pdf() -> Vec<u8> {
    let objects = vec![
        "1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n",
        "2 0 obj\n<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>\nendobj\n",
        "3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 100] /Resources << /Font << /F1 5 0 R >> >> /Contents 6 0 R >>\nendobj\n",
        "4 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 100] /Resources << /Font << /F1 5 0 R >> >> /Contents 7 0 R >>\nendobj\n",
        "5 0 obj\n<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>\nendobj\n",
        "6 0 obj\n<< /Length 44 >>\nstream\nBT /F1 18 Tf 20 50 Td (OMMA Page One) Tj ET\nendstream\nendobj\n",
        "7 0 obj\n<< /Length 44 >>\nstream\nBT /F1 18 Tf 20 50 Td (OMMA Page Two) Tj ET\nendstream\nendobj\n",
    ];
    let mut out = String::from("%PDF-1.4\n");
    let mut offsets = Vec::new();
    for obj in &objects {
        offsets.push(out.len());
        out.push_str(obj);
    }
    let xref_pos = out.len();
    out.push_str(&format!(
        "xref\n0 {}\n0000000000 65535 f \n",
        objects.len() + 1
    ));
    for off in offsets {
        out.push_str(&format!("{off:010} 00000 n \n"));
    }
    out.push_str(&format!(
        "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref_pos}\n%%EOF\n",
        objects.len() + 1
    ));
    out.into_bytes()
}

#[test]
fn pluggable_ocr_backend_trait_runs_custom_engine() {
    struct StubBackend;
    impl OcrBackend for StubBackend {
        fn name(&self) -> &'static str {
            "stub-onnx"
        }
        fn is_available(&self) -> bool {
            true
        }
        fn analyze(&self, _image: &image::DynamicImage, _config: &Config) -> OcrOutcome {
            OcrOutcome {
                ocr: Some(Ocr {
                    available: true,
                    untrusted: true,
                    engine: self.name().to_string(),
                    version: Some("1.0".to_string()),
                    language: "eng".to_string(),
                    psm: 0,
                    upscaled: None,
                    inverted: None,
                    text: "hello from custom backend".to_string(),
                    confidence: Some(99.5),
                    words: Vec::new(),
                    lines: Vec::new(),
                    paragraphs: Vec::new(),
                    blocks: Vec::new(),
                    duration_ms: 1,
                }),
                warnings: Vec::<Warning>::new(),
            }
        }
    }

    let img =
        image::DynamicImage::ImageRgba8(RgbaImage::from_pixel(16, 16, Rgba([255, 255, 255, 255])));
    let outcome = analyze_with(&StubBackend, &img, &Config::default());
    let ocr = outcome.ocr.expect("stub ocr");
    assert_eq!(ocr.engine, "stub-onnx");
    assert_eq!(ocr.text, "hello from custom backend");
}

#[test]
fn mcp_stdio_exposes_resources_prompts_batch_tool_and_progress_notifications() {
    let mut child = Command::new(omma_bin())
        .args(["mcp", "serve"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn mcp");

    let frames = vec![
        serde_json::json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": { "name": "tier2-test", "version": "0" }
            }
        }),
        serde_json::json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
        serde_json::json!({ "jsonrpc": "2.0", "id": 2, "method": "resources/list" }),
        serde_json::json!({
            "jsonrpc": "2.0", "id": 3, "method": "resources/read",
            "params": { "uri": "omma://capabilities" }
        }),
        serde_json::json!({ "jsonrpc": "2.0", "id": 4, "method": "prompts/list" }),
        serde_json::json!({
            "jsonrpc": "2.0", "id": 5, "method": "prompts/get",
            "params": {
                "name": "audit_accessibility_contrast",
                "arguments": { "image_path": "shot.png" }
            }
        }),
        serde_json::json!({
            "jsonrpc": "2.0", "id": 6, "method": "tools/call",
            "params": {
                "name": "analyze_images",
                "arguments": {
                    "images": [
                        { "image_path": fixture("qr.png").to_str().unwrap() },
                        { "image_path": fixture("text.png").to_str().unwrap() }
                    ],
                    "ocr": false,
                    "detail": "summary"
                },
                "_meta": { "progressToken": "tok-batch-1" }
            }
        }),
    ];

    let mut stdin = child.stdin.take().expect("stdin");
    let stdout = child.stdout.take().expect("stdout");
    for f in &frames {
        writeln!(stdin, "{f}").expect("write frame");
    }
    stdin.flush().expect("flush");

    let (tx, rx) = std::sync::mpsc::channel();
    thread::spawn(move || {
        use std::io::BufRead;
        let reader = std::io::BufReader::new(stdout);
        for line in reader.lines().map_while(std::result::Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });

    let mut messages: Vec<serde_json::Value> = Vec::new();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    while ![1u64, 2, 3, 4, 5, 6].iter().all(|id| {
        messages
            .iter()
            .any(|m| m.get("id") == Some(&serde_json::json!(id)))
    }) {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        let line = rx
            .recv_timeout(remaining)
            .expect("timed out waiting for MCP responses");
        if !line.trim().is_empty() {
            messages.push(serde_json::from_str(&line).expect("valid jsonrpc"));
        }
    }
    drop(stdin);
    let _ = child.kill();
    let _ = child.wait();

    let by_id = |id: u64| {
        messages
            .iter()
            .find(|m| m.get("id") == Some(&serde_json::json!(id)))
    };

    let init = by_id(1).expect("init");
    assert!(init["result"]["capabilities"]["resources"].is_object());
    assert!(init["result"]["capabilities"]["prompts"].is_object());

    let res_list = by_id(2).expect("resources/list");
    assert_eq!(
        res_list["result"]["resources"][0]["uri"].as_str(),
        Some("omma://capabilities")
    );

    let res_read = by_id(3).expect("resources/read");
    let caps_text = res_read["result"]["contents"][0]["text"]
        .as_str()
        .expect("caps text");
    let caps_json: serde_json::Value = serde_json::from_str(caps_text).expect("caps json");
    assert_eq!(
        caps_json["extractors"]["wcag_contrast"].as_bool(),
        Some(true)
    );

    let prompts = by_id(4).expect("prompts/list");
    let prompt_names: Vec<&str> = prompts["result"]["prompts"]
        .as_array()
        .expect("prompts array")
        .iter()
        .filter_map(|p| p["name"].as_str())
        .collect();
    for expected in [
        "debug_error_screenshot",
        "review_ui_diff",
        "extract_chart_data",
        "audit_accessibility_contrast",
    ] {
        assert!(
            prompt_names.contains(&expected),
            "missing prompt {expected}"
        );
    }

    let prompt_get = by_id(5).expect("prompts/get");
    let prompt_text = prompt_get["result"]["messages"][0]["content"]["text"]
        .as_str()
        .expect("prompt message");
    assert!(prompt_text.contains("shot.png") && prompt_text.contains("WCAG"));

    let batch = by_id(6).expect("analyze_images");
    assert_ne!(batch["result"]["isError"].as_bool(), Some(true));
    assert_eq!(
        batch["result"]["structuredContent"]["summary"]["succeeded"].as_u64(),
        Some(2)
    );

    let progress_notes: Vec<_> = messages
        .iter()
        .filter(|m| m.get("method").and_then(|v| v.as_str()) == Some("notifications/progress"))
        .collect();
    assert!(
        !progress_notes.is_empty(),
        "expected progress notifications when _meta.progressToken was sent"
    );
    assert_eq!(
        progress_notes[0]["params"]["progressToken"].as_str(),
        Some("tok-batch-1")
    );
}

#[test]
fn streamable_http_mcp_transport_serves_health_sessions_and_blocks_remote_origin() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio rt");

    rt.block_on(async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");

        let server = tokio::spawn(async move {
            let _ = omma::mcp_http::serve_on_listener(Config::default(), listener).await;
        });

        let http_send = |raw_req: String| async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let mut stream = tokio::net::TcpStream::connect(addr).await.expect("connect");
            stream.write_all(raw_req.as_bytes()).await.expect("write");
            stream.flush().await.expect("flush");
            let mut resp = Vec::new();
            stream.read_to_end(&mut resp).await.expect("read");
            String::from_utf8_lossy(&resp).into_owned()
        };

        // 1. Health check.
        let health = http_send(format!(
            "GET /health HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"
        ))
        .await;
        assert!(health.starts_with("HTTP/1.1 200 OK"), "health: {health}");
        assert!(health.contains("\"streamable-http\""));

        // 2. Non-loopback Origin is blocked (DNS rebinding protection).
        let forbidden = http_send(format!(
            "GET /health HTTP/1.1\r\nHost: {addr}\r\nOrigin: https://evil.example\r\nConnection: close\r\n\r\n"
        ))
        .await;
        assert!(
            forbidden.starts_with("HTTP/1.1 403 Forbidden"),
            "forbidden: {forbidden}"
        );

        // 3. Initialize session.
        let init_body = serde_json::json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": { "name": "http-test", "version": "0" }
            }
        })
        .to_string();
        let init_resp = http_send(format!(
            "POST /mcp HTTP/1.1\r\nHost: {addr}\r\nOrigin: http://127.0.0.1:3000\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
            init_body.len(),
            init_body
        ))
        .await;
        assert!(init_resp.starts_with("HTTP/1.1 200 OK"), "init: {init_resp}");
        let session_id = init_resp
            .lines()
            .find_map(|l| {
                let (k, v) = l.split_once(':')?;
                k.trim()
                    .eq_ignore_ascii_case("mcp-session-id")
                    .then(|| v.trim().to_string())
            })
            .expect("Mcp-Session-Id header");

        // 4. Send notifications/initialized -> 202 Accepted.
        let note_body = r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#;
        let note_resp = http_send(format!(
            "POST /mcp HTTP/1.1\r\nHost: {addr}\r\nMcp-Session-Id: {session_id}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
            note_body.len(),
            note_body
        ))
        .await;
        assert!(note_resp.starts_with("HTTP/1.1 202 Accepted"), "note: {note_resp}");

        // 5. Call tools/list within the session.
        let list_body = r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#;
        let list_resp = http_send(format!(
            "POST /mcp HTTP/1.1\r\nHost: {addr}\r\nMcp-Session-Id: {session_id}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
            list_body.len(),
            list_body
        ))
        .await;
        assert!(list_resp.starts_with("HTTP/1.1 200 OK"), "list: {list_resp}");
        let (_, json_str) = list_resp.split_once("\r\n\r\n").expect("split");
        let list_json: serde_json::Value = serde_json::from_str(json_str).expect("json");
        let names: Vec<&str> = list_json["result"]["tools"]
            .as_array()
            .expect("tools")
            .iter()
            .filter_map(|t| t["name"].as_str())
            .collect();
        assert!(names.contains(&"analyze_image") && names.contains(&"analyze_images"));

        // 6. Close session via DELETE /mcp -> 204.
        let del_resp = http_send(format!(
            "DELETE /mcp HTTP/1.1\r\nHost: {addr}\r\nMcp-Session-Id: {session_id}\r\n\r\n"
        ))
        .await;
        assert!(del_resp.starts_with("HTTP/1.1 204 No Content"), "del: {del_resp}");

        server.abort();
    });
}
