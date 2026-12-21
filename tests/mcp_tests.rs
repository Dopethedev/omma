//! MCP over stdio against the real binary: handshake, tool discovery, tool
//! calls, argument validation and the filesystem restriction. Every byte the
//! server writes to stdout must be a protocol frame.

mod common;

use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::time::Duration;

use common::*;
use serde_json::{Value, json};

struct Session {
    child: Child,
    stdin: ChildStdin,
    lines: Receiver<String>,
    seen: Vec<String>,
}

impl Session {
    fn start(extra: &[&str]) -> Session {
        let mut command = Command::new(binary());
        command.args(["mcp", "serve"]).args(extra);
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command.spawn().expect("cannot start mcp server");
        let stdin = child.stdin.take().expect("stdin");
        let stdout = child.stdout.take().expect("stdout");
        let (sender, receiver) = channel();
        std::thread::spawn(move || {
            let reader = BufReader::new(stdout);
            for line in reader.lines() {
                match line {
                    Ok(line) => {
                        if sender.send(line).is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        });
        Session {
            child,
            stdin,
            lines: receiver,
            seen: Vec::new(),
        }
    }

    fn send(&mut self, message: Value) {
        let mut text = message.to_string();
        text.push('\n');
        self.stdin
            .write_all(text.as_bytes())
            .expect("cannot write to server");
        self.stdin.flush().expect("flush");
    }

    /// Read until the response with this id arrives.
    fn response(&mut self, id: u64) -> Value {
        loop {
            let line = self
                .lines
                .recv_timeout(Duration::from_secs(30))
                .unwrap_or_else(|_| panic!("no response for id {id}"));
            self.seen.push(line.clone());
            let value: Value = serde_json::from_str(&line)
                .unwrap_or_else(|err| panic!("stdout line is not JSON ({err}): {line}"));
            if value.get("id").and_then(Value::as_u64) == Some(id) {
                return value;
            }
        }
    }

    fn initialize(&mut self) -> Value {
        self.send(json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": { "name": "omma-tests", "version": "0.0.0" }
            }
        }));
        let response = self.response(1);
        self.send(json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));
        response
    }

    fn call(&mut self, id: u64, name: &str, arguments: Value) -> Value {
        self.send(json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": { "name": name, "arguments": arguments }
        }));
        self.response(id)
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn content_json(response: &Value) -> Value {
    let text = response["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("no text content in {response}"));
    serde_json::from_str(text).expect("tool content must be JSON")
}

#[test]
fn handshake_announces_tools_and_a_name() {
    let mut session = Session::start(&[]);
    let response = session.initialize();
    assert_eq!(response["result"]["serverInfo"]["name"], "omma");
    assert!(response["result"]["capabilities"]["tools"].is_object());
    assert!(
        response["result"]["instructions"]
            .as_str()
            .unwrap_or_default()
            .contains("untrusted")
    );
}

#[test]
fn tools_are_discoverable_with_schemas() {
    let mut session = Session::start(&[]);
    session.initialize();
    session.send(json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }));
    let response = session.response(2);
    let tools = response["result"]["tools"].as_array().expect("tools array");
    let names: Vec<&str> = tools
        .iter()
        .filter_map(|tool| tool["name"].as_str())
        .collect();
    assert!(names.contains(&"analyze_image"), "got {names:?}");
    assert!(names.contains(&"compare_images"), "got {names:?}");
    assert!(names.contains(&"omma_capabilities"), "got {names:?}");

    let analyze = tools
        .iter()
        .find(|tool| tool["name"] == "analyze_image")
        .unwrap();
    assert_eq!(
        analyze["inputSchema"]["required"].as_array().unwrap().len(),
        0
    );
    // Either source is acceptable, but a caller must supply one of them.
    let branches = analyze["inputSchema"]["oneOf"].as_array().expect("oneOf");
    assert_eq!(branches.len(), 2);
    assert!(
        branches
            .iter()
            .any(|branch| branch["required"][0] == "image_path")
    );
    assert!(
        branches
            .iter()
            .any(|branch| branch["required"][0] == "image_base64")
    );
    assert!(analyze["inputSchema"]["properties"]["image_base64"].is_object());
    assert!(analyze["inputSchema"]["properties"]["mime_type"].is_object());
    assert_eq!(analyze["annotations"]["readOnlyHint"], true);
    assert_eq!(analyze["annotations"]["idempotentHint"], true);
}

#[test]
fn capabilities_tool_reports_backends() {
    let mut session = Session::start(&[]);
    session.initialize();
    let response = session.call(3, "omma_capabilities", json!({}));
    assert_eq!(response["result"]["isError"], false);
    let value = content_json(&response);
    assert_eq!(value["tool"]["name"], "omma");
    assert_eq!(value["schema_version"], "1.0");
    assert!(value["ocr"]["engine"] == "tesseract");
    assert!(
        value["image_formats"]
            .as_array()
            .unwrap()
            .contains(&json!("png"))
    );
    assert!(value["limits"]["max_pixels"].as_u64().unwrap() > 0);
    assert_eq!(
        response["result"]["structuredContent"]["tool"]["name"],
        "omma"
    );
}

#[test]
fn analyze_image_returns_a_full_report() {
    let mut session = Session::start(&[]);
    session.initialize();
    let response = session.call(
        4,
        "analyze_image",
        json!({ "image_path": fixture("text.png"), "ocr": false }),
    );
    assert_eq!(response["result"]["isError"], false, "{response}");
    let value = content_json(&response);
    assert_eq!(value["schema_version"], "1.0");
    assert_eq!(value["image"]["width"], 600);
    assert!(value["ocr"].is_null());
    assert!(value["colors"].is_object());
    assert_eq!(value["grid"]["width"], 64);
}

#[test]
fn unknown_arguments_are_a_tool_error() {
    let mut session = Session::start(&[]);
    session.initialize();
    let response = session.call(
        5,
        "analyze_image",
        json!({ "image_path": fixture("solid.png"), "shell": "rm -rf /" }),
    );
    assert_eq!(response["result"]["isError"], true);
    let message = response["result"]["content"][0]["text"].as_str().unwrap();
    assert!(message.contains("invalid arguments"), "{message}");
}

#[test]
fn a_missing_file_is_a_tool_error_not_a_crash() {
    let mut session = Session::start(&[]);
    session.initialize();
    let response = session.call(6, "analyze_image", json!({ "image_path": "/nope.png" }));
    assert_eq!(response["result"]["isError"], true);
    let message = response["result"]["content"][0]["text"].as_str().unwrap();
    assert!(message.contains("no such file"), "{message}")
}

#[test]
fn allowed_directories_restrict_what_can_be_read() {
    let allowed = temp_path("allowed-root");
    std::fs::create_dir_all(&allowed).expect("mkdir");
    // TOML basic strings treat `\` as an escape, so a Windows path must be
    // written with forward slashes (which Windows APIs accept).
    let allowed_toml = allowed.to_string_lossy().replace('\\', "/");
    let config = write_config(&format!(
        "[mcp]\nallowed_directories = [\"{allowed_toml}\"]\n"
    ));
    let mut session = Session::start(&["--config", &config]);
    session.initialize();

    // The fixture lives outside the allowed root.
    let denied = session.call(
        7,
        "analyze_image",
        json!({ "image_path": fixture("solid.png") }),
    );
    assert_eq!(denied["result"]["isError"], true, "{denied}");
    let message = denied["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        message.contains("outside the allowed directories"),
        "{message}"
    );

    // A file inside the root is accepted.
    let inside = allowed.join("copy.png");
    std::fs::copy(fixture("solid.png"), &inside).expect("copy");
    let allowed_response = session.call(
        8,
        "analyze_image",
        json!({ "image_path": inside.to_string_lossy(), "ocr": false }),
    );
    assert_eq!(
        allowed_response["result"]["isError"], false,
        "{allowed_response}"
    );

    let _ = std::fs::remove_dir_all(&allowed);
    let _ = std::fs::remove_file(config);
}

#[test]
fn stdout_carries_protocol_frames_only() {
    let mut session = Session::start(&[]);
    session.initialize();
    let _ = session.call(9, "omma_capabilities", json!({}));
    let response = session.call(10, "analyze_image", json!({ "image_path": "/nope.png" }));
    assert_eq!(response["result"]["isError"], true);
    assert!(!session.seen.is_empty());
    for line in &session.seen {
        let value: Value = serde_json::from_str(line).expect("every stdout line is a frame");
        assert_eq!(value["jsonrpc"], "2.0");
    }
}

#[test]
fn stdin_is_not_an_image_source_over_mcp() {
    let mut session = Session::start(&[]);
    session.initialize();
    // Reading stdin here would consume protocol frames and never answer.
    let response = session.call(2, "analyze_image", json!({ "image_path": "-" }));
    assert_eq!(response["result"]["isError"], true, "{response}");
    let text = response["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_default();
    assert!(text.contains("stdin"), "{text}");
}

// --- inline images (image_base64) ---------------------------------------

fn fixture_base64(name: &str) -> String {
    let bytes = std::fs::read(fixture(name)).expect("fixture bytes");
    omma::base64::encode(&bytes)
}

#[test]
fn an_inline_image_is_analyzed_without_touching_the_filesystem() {
    let mut session = Session::start(&[]);
    session.initialize();
    let response = session.call(
        2,
        "analyze_image",
        json!({ "image_base64": fixture_base64("text.png") }),
    );
    assert_eq!(response["result"]["isError"], false, "{response}");
    let report: Value = serde_json::from_str(
        response["result"]["content"][0]["text"]
            .as_str()
            .expect("text content"),
    )
    .expect("report json");
    assert_eq!(report["image"]["filename"], "inline");
    assert_eq!(report["image"]["width"], 600);
    assert_eq!(report["image"]["format"], "png");
    assert!(
        report["ocr"]["text"]
            .as_str()
            .unwrap_or_default()
            .to_lowercase()
            .contains("omma reads this line"),
        "{}",
        report["ocr"]["text"]
    );
    // Same decoder and limits as a file: the grid is still 64x36.
    assert_eq!(report["grid"]["width"], 64);
}

#[test]
fn an_inline_data_uri_is_accepted() {
    let mut session = Session::start(&[]);
    session.initialize();
    let uri = format!("data:image/png;base64,{}", fixture_base64("solid.png"));
    let response = session.call(2, "analyze_image", json!({ "image_base64": uri }));
    assert_eq!(response["result"]["isError"], false, "{response}");
}

#[test]
fn exactly_one_image_source_is_required() {
    let mut session = Session::start(&[]);
    session.initialize();
    let both = session.call(
        2,
        "analyze_image",
        json!({
            "image_path": fixture("text.png"),
            "image_base64": fixture_base64("text.png")
        }),
    );
    assert_eq!(both["result"]["isError"], true, "{both}");
    assert!(
        both["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_default()
            .contains("exactly one")
    );

    let neither = session.call(3, "analyze_image", json!({ "ocr": true }));
    assert_eq!(neither["result"]["isError"], true, "{neither}");
    assert!(
        neither["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_default()
            .contains("image_path or image_base64")
    );
}

#[test]
fn malformed_inline_payloads_are_refused() {
    let mut session = Session::start(&[]);
    session.initialize();

    let garbage = session.call(
        2,
        "analyze_image",
        json!({ "image_base64": "not base64 !!" }),
    );
    assert_eq!(garbage["result"]["isError"], true, "{garbage}");
    assert!(
        garbage["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_default()
            .contains("base64"),
        "{garbage}"
    );

    // Valid base64 that is not an image.
    let not_an_image = omma::base64::encode(b"<svg xmlns=\"http://www.w3.org/2000/svg\"/>");
    let markup = session.call(3, "analyze_image", json!({ "image_base64": not_an_image }));
    assert_eq!(markup["result"]["isError"], true, "{markup}");
    assert!(
        markup["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_default()
            .contains("markup"),
        "{markup}"
    );
}

#[test]
fn an_inline_payload_over_the_size_limit_is_refused() {
    // Same limit as a file: one megabyte.
    let config = write_config("[general]\nmax_file_size_mb = 1\n");
    let mut session = Session::start(&["--config", &config]);
    session.initialize();
    let payload = omma::base64::encode(&vec![0x41u8; 1_500_000]);
    let response = session.call(2, "analyze_image", json!({ "image_base64": payload }));
    assert_eq!(response["result"]["isError"], true, "{response}");
    let text = response["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_default();
    assert!(text.contains("limit"), "{text}");
    let _ = std::fs::remove_file(config);
}

#[test]
fn a_disagreeing_mime_type_is_a_warning_not_an_error() {
    let mut session = Session::start(&[]);
    session.initialize();
    let response = session.call(
        2,
        "analyze_image",
        json!({
            "image_base64": fixture_base64("text.png"),
            "mime_type": "image/jpeg"
        }),
    );
    assert_eq!(response["result"]["isError"], false, "{response}");
    let report: Value = serde_json::from_str(
        response["result"]["content"][0]["text"]
            .as_str()
            .expect("text content"),
    )
    .expect("report json");
    assert_eq!(report["image"]["format"], "png", "the bytes decide");
    let codes: Vec<&str> = report["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|warning| warning["code"].as_str())
        .collect();
    assert!(codes.contains(&"image_mime_mismatch"), "{codes:?}");
}

#[test]
fn inline_input_works_even_when_directories_are_restricted() {
    // The restriction governs paths. An inline image is bytes the client already
    // holds, so it needs no filesystem permission and grants none.
    let config = write_config("[mcp]\nallowed_directories = [\"/nonexistent-root\"]\n");
    let mut session = Session::start(&["--config", &config]);
    session.initialize();
    let response = session.call(
        2,
        "analyze_image",
        json!({ "image_base64": fixture_base64("solid.png") }),
    );
    assert_eq!(response["result"]["isError"], false, "{response}");
    let _ = std::fs::remove_file(config);
}

#[test]
fn compare_images_compares_paths_and_inline_images() {
    let mut session = Session::start(&[]);
    session.initialize();
    let response = session.call(
        2,
        "compare_images",
        json!({
            "before_path": fixture("solid.png"),
            "after_base64": fixture_base64("solid.png"),
            "ocr": false
        }),
    );
    assert_eq!(response["result"]["isError"], false, "{response}");
    let report = content_json(&response);
    assert_eq!(report["schema_version"], "1.0");
    assert_eq!(report["identical"], true);
    assert_eq!(report["pixel_diff"]["changed_pixels"], 0);
    assert_eq!(
        report, response["result"]["structuredContent"],
        "text and structuredContent must agree"
    );
}

#[test]
fn compare_images_rejects_stdin_and_missing_sources() {
    let mut session = Session::start(&[]);
    session.initialize();

    let missing = session.call(
        2,
        "compare_images",
        json!({ "before_path": fixture("solid.png") }),
    );
    assert_eq!(missing["result"]["isError"], true, "{missing}");

    let stdin = session.call(
        3,
        "compare_images",
        json!({
            "before_path": "-",
            "after_path": fixture("solid.png")
        }),
    );
    assert_eq!(stdin["result"]["isError"], true, "{stdin}");
}

#[test]
fn compare_images_enforces_allowed_directories() {
    let allowed = temp_path("mcp-diff-allowed");
    std::fs::create_dir_all(&allowed).expect("mkdir");
    let config = write_config(&format!(
        "[mcp]\nallowed_directories = [{}]\n",
        serde_json::to_string(&allowed.to_string_lossy().into_owned()).unwrap()
    ));

    let mut session = Session::start(&["--config", &config]);
    session.initialize();
    let response = session.call(
        2,
        "compare_images",
        json!({
            "before_path": fixture("solid.png"),
            "after_path": fixture("solid.png")
        }),
    );
    assert_eq!(response["result"]["isError"], true, "{response}");

    let _ = std::fs::remove_dir_all(allowed);
    let _ = std::fs::remove_file(config);
}

#[test]
fn allowed_directories_does_not_leak_existence_or_size_outside_roots() {
    let allowed = temp_path("mcp-no-oracle-root");
    std::fs::create_dir_all(&allowed).expect("mkdir");
    let allowed_toml = allowed.to_string_lossy().replace('\\', "/");
    let config = write_config(&format!(
        "[general]\nmax_file_size_mb = 1\n[mcp]\nallowed_directories = [\"{allowed_toml}\"]\n"
    ));

    // Create an oversized file outside the allowed root (> 1 MiB).
    let outside_big = temp_path("outside-big.png");
    std::fs::write(&outside_big, vec![0u8; 1_500_000]).expect("write big");

    let mut session = Session::start(&["--config", &config]);
    session.initialize();

    let missing_outside = session.call(
        2,
        "analyze_image",
        json!({ "image_path": "/definitely/outside/missing.png" }),
    );
    assert_eq!(missing_outside["result"]["isError"], true);
    let msg = missing_outside["result"]["content"][0]["text"]
        .as_str()
        .unwrap();
    assert!(
        msg.contains("outside the allowed directories"),
        "must not leak NotFound outside roots: {msg}"
    );

    let big_outside = session.call(
        3,
        "analyze_image",
        json!({ "image_path": outside_big.to_string_lossy() }),
    );
    assert_eq!(big_outside["result"]["isError"], true);
    let msg = big_outside["result"]["content"][0]["text"]
        .as_str()
        .unwrap();
    assert!(
        msg.contains("outside the allowed directories"),
        "must not leak TooLarge outside roots: {msg}"
    );

    let _ = std::fs::remove_file(outside_big);
    let _ = std::fs::remove_dir_all(allowed);
    let _ = std::fs::remove_file(config);
}

#[cfg(unix)]
#[test]
fn a_fifo_is_rejected_without_hanging() {
    let fifo = temp_path("test.fifo");
    let status = Command::new("mkfifo").arg(&fifo).status().expect("mkfifo");
    assert!(status.success());

    let mut session = Session::start(&[]);
    session.initialize();
    let response = session.call(
        2,
        "analyze_image",
        json!({ "image_path": fifo.to_string_lossy() }),
    );
    assert_eq!(response["result"]["isError"], true, "{response}");
    let msg = response["result"]["content"][0]["text"].as_str().unwrap();
    assert!(msg.contains("not a regular file"), "{msg}");

    let _ = std::fs::remove_file(fifo);
}

#[test]
fn mcp_respects_config_subsystem_defaults_and_annotations() {
    let config = write_config("[ocr]\nenabled = false\n[vision]\nallow_remote = true\n");
    let mut session = Session::start(&["--config", &config]);
    session.initialize();

    session.send(json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }));
    let list = session.response(2);
    let tools = list["result"]["tools"].as_array().unwrap();
    let analyze_tool = tools.iter().find(|t| t["name"] == "analyze_image").unwrap();
    assert_eq!(analyze_tool["annotations"]["openWorldHint"], true);
    let caps_tool = tools
        .iter()
        .find(|t| t["name"] == "omma_capabilities")
        .unwrap();
    assert_eq!(caps_tool["annotations"]["readOnlyHint"], true);

    let report_resp = session.call(
        3,
        "analyze_image",
        json!({ "image_path": fixture("text.png") }),
    );
    assert_eq!(report_resp["result"]["isError"], false, "{report_resp}");
    let report = content_json(&report_resp);
    assert!(
        report["ocr"].is_null(),
        "MCP analyze_image must respect [ocr] enabled = false"
    );

    let bad_lang = session.call(
        4,
        "analyze_image",
        json!({ "image_path": fixture("solid.png"), "language": "   " }),
    );
    assert_eq!(bad_lang["result"]["isError"], true, "{bad_lang}");

    let _ = std::fs::remove_file(config);
}

#[test]
fn mcp_supports_detail_presets_and_reports_extractors() {
    let mut session = Session::start(&[]);
    session.initialize();

    let caps = session.call(2, "omma_capabilities", json!({}));
    let caps_json = content_json(&caps);
    assert_eq!(caps_json["extractors"]["qr_codes"], true);
    assert_eq!(caps_json["extractors"]["exif_auto_orient"], true);
    assert_eq!(caps_json["extractors"]["spatial_text"], true);
    assert_eq!(caps_json["extractors"]["tables"], true);

    let summary = session.call(
        3,
        "analyze_image",
        json!({ "image_path": fixture("text.png"), "detail": "summary" }),
    );
    assert_eq!(summary["result"]["isError"], false, "{summary}");
    let report = content_json(&summary);
    assert!(report["grid"].is_null());
    assert_eq!(report["layout"]["grid"]["included"], false);
    assert_eq!(report["image"]["phash"].as_str().unwrap().len(), 16);
}
