//! Integration tests for `omma diff`: pixel deltas, changed regions,
//! redaction/region scoping, visual diff PNG, OCR diff, and mock vision diff.

mod common;

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;

use common::*;
use image::{ImageFormat, Rgba, RgbaImage};
use serde_json::Value;

fn write_png(name: &str, img: &RgbaImage) -> PathBuf {
    let path = temp_path(name);
    img.save_with_format(&path, ImageFormat::Png)
        .expect("save png");
    path
}

#[test]
fn identical_images_report_zero_changes_in_json_and_text() {
    let image = fixture("solid.png");
    let json_out = run(&["diff", &image, &image, "--json", "--no-ocr"]);
    assert_eq!(code(&json_out), 0, "{}", stderr_text(&json_out));
    let json = json_of(&json_out);
    assert_eq!(json["schema_version"], "1.0");
    assert_eq!(json["identical"], true);
    assert_eq!(json["dimensions_match"], true);
    assert_eq!(json["pixel_diff"]["changed_pixels"], 0);
    assert_eq!(json["pixel_diff"]["changed_percentage"], 0.0);
    assert!(
        json["pixel_diff"]["changed_regions"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert_eq!(json["color_diff"]["grid_cells_changed"], 0);
    assert!(json["ocr_diff"].is_null());
    assert!(json["vision"].is_null());

    let text_out = run(&["diff", &image, &image, "--no-ocr"]);
    assert_eq!(code(&text_out), 0);
    let text = stdout_text(&text_out);
    assert!(text.contains("identical=true"), "{text}");
    assert!(text.contains("changed regions: none"), "{text}");
}

#[test]
fn changed_box_reports_coordinates_colors_and_grid_delta() {
    let before = RgbaImage::from_pixel(128, 128, Rgba([255, 255, 255, 255]));
    let mut after = before.clone();
    for y in 80..112 {
        for x in 80..116 {
            after.put_pixel(x, y, Rgba([20, 90, 220, 255]));
        }
    }
    let p_before = write_png("before.png", &before);
    let p_after = write_png("after.png", &after);

    let out = run(&[
        "diff",
        p_before.to_str().unwrap(),
        p_after.to_str().unwrap(),
        "--json",
        "--no-ocr",
    ]);
    assert_eq!(code(&out), 0, "{}", stderr_text(&out));
    let json = json_of(&out);

    assert_eq!(json["identical"], false);
    assert_eq!(json["dimensions_match"], true);
    assert_eq!(json["pixel_diff"]["changed_pixels"], 32 * 36);
    let regions = json["pixel_diff"]["changed_regions"].as_array().unwrap();
    assert_eq!(regions.len(), 1);
    assert_eq!(regions[0]["position"], "bottom-right");
    assert_eq!(regions[0]["bbox"]["x"], 80);
    assert_eq!(regions[0]["bbox"]["y"], 80);
    assert_eq!(regions[0]["bbox"]["width"], 36);
    assert_eq!(regions[0]["bbox"]["height"], 32);
    assert_eq!(regions[0]["before_avg_hex"], "#ffffff");
    assert_eq!(regions[0]["after_avg_hex"], "#145adc");
    assert!(json["color_diff"]["grid_cells_changed"].as_u64().unwrap() > 0);
    assert!(json["color_diff"]["brightness_delta"].as_f64().unwrap() < 0.0);

    let _ = std::fs::remove_file(p_before);
    let _ = std::fs::remove_file(p_after);
}

#[test]
fn different_dimensions_do_not_crash_and_flag_dimensions_match_false() {
    let small = RgbaImage::from_pixel(64, 64, Rgba([100, 100, 100, 255]));
    let wide = RgbaImage::from_pixel(96, 64, Rgba([100, 100, 100, 255]));
    let p_small = write_png("small.png", &small);
    let p_wide = write_png("wide.png", &wide);

    let out = run(&[
        "diff",
        p_small.to_str().unwrap(),
        p_wide.to_str().unwrap(),
        "--json",
        "--no-ocr",
    ]);
    assert_eq!(code(&out), 0, "{}", stderr_text(&out));
    let json = json_of(&out);
    assert_eq!(json["identical"], false);
    assert_eq!(json["dimensions_match"], false);
    assert_eq!(json["pixel_diff"]["total_pixels"], 96 * 64);
    assert_eq!(json["pixel_diff"]["changed_pixels"], 32 * 64);

    let _ = std::fs::remove_file(p_small);
    let _ = std::fs::remove_file(p_wide);
}

#[test]
fn region_and_redact_apply_to_both_images_before_comparing() {
    let before = RgbaImage::from_pixel(100, 100, Rgba([240, 240, 240, 255]));
    let mut after = before.clone();
    for y in 70..90 {
        for x in 70..90 {
            after.put_pixel(x, y, Rgba([200, 30, 30, 255]));
        }
    }
    let p_before = write_png("reg-before.png", &before);
    let p_after = write_png("reg-after.png", &after);

    // Cropping to top-left excludes the bottom-right change.
    let cropped = run(&[
        "diff",
        p_before.to_str().unwrap(),
        p_after.to_str().unwrap(),
        "--region",
        "0,0,50,50",
        "--json",
        "--no-ocr",
    ]);
    assert_eq!(code(&cropped), 0, "{}", stderr_text(&cropped));
    assert_eq!(json_of(&cropped)["identical"], true);

    // Redacting the changed box in both images also yields identical: true.
    let redacted = run(&[
        "diff",
        p_before.to_str().unwrap(),
        p_after.to_str().unwrap(),
        "--redact",
        "70,70,20,20",
        "--json",
        "--no-ocr",
    ]);
    assert_eq!(code(&redacted), 0, "{}", stderr_text(&redacted));
    let redacted_json = json_of(&redacted);
    assert_eq!(redacted_json["identical"], true);
    assert_eq!(
        redacted_json["before_redactions"].as_array().unwrap().len(),
        1
    );
    assert_eq!(
        redacted_json["after_redactions"].as_array().unwrap().len(),
        1
    );

    let _ = std::fs::remove_file(p_before);
    let _ = std::fs::remove_file(p_after);
}

#[test]
fn diff_image_writes_valid_png_and_leaves_json_stdout_clean() {
    let before = RgbaImage::from_pixel(40, 40, Rgba([255, 255, 255, 255]));
    let mut after = before.clone();
    after.put_pixel(10, 10, Rgba([0, 0, 0, 255]));
    let p_before = write_png("img-b.png", &before);
    let p_after = write_png("img-a.png", &after);
    let diff_out = temp_path("visual-diff.png");

    let out = run(&[
        "diff",
        p_before.to_str().unwrap(),
        p_after.to_str().unwrap(),
        "--diff-image",
        diff_out.to_str().unwrap(),
        "--json",
        "--no-ocr",
    ]);
    assert_eq!(code(&out), 0, "{}", stderr_text(&out));
    let _: Value = json_of(&out);

    let decoded = image::open(&diff_out).expect("diff image must be valid PNG");
    assert_eq!(decoded.width(), 40);
    assert_eq!(decoded.height(), 40);
    let rgba = decoded.to_rgba8();
    assert_eq!(*rgba.get_pixel(10, 10), Rgba([239, 68, 68, 255]));

    let _ = std::fs::remove_file(p_before);
    let _ = std::fs::remove_file(p_after);
    let _ = std::fs::remove_file(diff_out);
}

#[test]
fn invalid_threshold_and_double_stdin_are_usage_errors() {
    let image = fixture("solid.png");
    let bad_threshold = run(&["diff", &image, &image, "--threshold", "1.5", "--no-ocr"]);
    assert_eq!(code(&bad_threshold), 2);

    let double_stdin = run(&["diff", "-", "-", "--no-ocr"]);
    assert_eq!(code(&double_stdin), 2);
}

#[test]
fn stdin_works_for_one_diff_side() {
    let bytes = std::fs::read(fixture("solid.png")).expect("fixture");
    let image = fixture("solid.png");
    let out = run_stdin(&["diff", "-", &image, "--json", "--no-ocr"], &bytes);
    assert_eq!(code(&out), 0, "{}", stderr_text(&out));
    let json = json_of(&out);
    assert_eq!(json["before"]["filename"], "stdin");
    assert_eq!(json["identical"], true);
}

#[test]
fn ocr_diff_detects_changed_text_when_tesseract_is_installed() {
    if !ocr_available() {
        eprintln!("skipping ocr_diff test: tesseract is not installed");
        return;
    }
    let before = fixture("text.png");
    let blank = RgbaImage::from_pixel(600, 140, Rgba([255, 255, 255, 255]));
    let p_blank = write_png("blank-text.png", &blank);

    let out = run(&["diff", &before, p_blank.to_str().unwrap(), "--json"]);
    assert_eq!(code(&out), 0, "{}", stderr_text(&out));
    let json = json_of(&out);
    assert_eq!(json["ocr_diff"]["available"], true);
    assert_eq!(json["ocr_diff"]["untrusted"], true);
    assert_eq!(json["ocr_diff"]["text_changed"], true);
    assert!(
        !json["ocr_diff"]["removed_lines"]
            .as_array()
            .unwrap()
            .is_empty()
    );

    let _ = std::fs::remove_file(p_blank);
}

#[test]
fn vision_diff_sends_side_by_side_composite_and_marks_untrusted() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    let handle = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept");
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            let n = stream.read(&mut chunk).unwrap_or(0);
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                let header = String::from_utf8_lossy(&buf[..pos]);
                let len = header
                    .lines()
                    .find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        k.eq_ignore_ascii_case("content-length")
                            .then(|| v.trim().parse::<usize>().ok())
                            .flatten()
                    })
                    .unwrap_or(0);
                if buf.len() >= pos + 4 + len {
                    break;
                }
            }
        }
        let body = serde_json::json!({
            "choices": [{
                "finish_reason": "stop",
                "message": { "content": "The right image has a blue square in the center." }
            }]
        })
        .to_string();
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        stream.write_all(resp.as_bytes()).expect("write");
    });

    let config = write_config(&format!(
        "[vision]\nenabled = true\nendpoint = \"http://{addr}/v1/chat/completions\"\nmodel = \"mock-vl\"\n"
    ));
    let before = RgbaImage::from_pixel(40, 40, Rgba([255, 255, 255, 255]));
    let after = RgbaImage::from_pixel(40, 40, Rgba([0, 0, 255, 255]));
    let p_b = write_png("vis-b.png", &before);
    let p_a = write_png("vis-a.png", &after);

    let out = run(&[
        "diff",
        p_b.to_str().unwrap(),
        p_a.to_str().unwrap(),
        "--config",
        &config,
        "--ask",
        "What changed?",
        "--json",
        "--no-ocr",
    ]);
    assert_eq!(code(&out), 0, "{}", stderr_text(&out));
    let json = json_of(&out);
    assert_eq!(json["vision"]["untrusted"], true);
    assert_eq!(json["vision"]["sent_width"], 84); // 40 + 4px divider + 40
    assert_eq!(json["vision"]["sent_height"], 40);
    assert!(
        json["vision"]["description"]
            .as_str()
            .unwrap()
            .contains("blue square")
    );

    handle.join().expect("server thread");
    let _ = std::fs::remove_file(config);
    let _ = std::fs::remove_file(p_b);
    let _ = std::fs::remove_file(p_a);
}

#[test]
fn diff_reports_ssim_phash_distance_and_separate_vision_mode() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    let handle = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept");
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            let n = stream.read(&mut chunk).unwrap_or(0);
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                let header = String::from_utf8_lossy(&buf[..pos]);
                let len = header
                    .lines()
                    .find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        k.eq_ignore_ascii_case("content-length")
                            .then(|| v.trim().parse::<usize>().ok())
                            .flatten()
                    })
                    .unwrap_or(0);
                if buf.len() >= pos + 4 + len {
                    break;
                }
            }
        }
        let raw = String::from_utf8_lossy(&buf).into_owned();
        let body = serde_json::json!({
            "choices": [{
                "finish_reason": "stop",
                "message": { "content": "Two separate images compared." }
            }]
        })
        .to_string();
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        stream.write_all(resp.as_bytes()).expect("write");
        raw
    });

    let config = write_config(&format!(
        "[vision]\nenabled = true\nendpoint = \"http://{addr}/v1/chat/completions\"\nmodel = \"mock-vl\"\n"
    ));
    let before = RgbaImage::from_pixel(40, 40, Rgba([255, 255, 255, 255]));
    let after = RgbaImage::from_pixel(40, 40, Rgba([0, 0, 255, 255]));
    let p_b = write_png("sep-b.png", &before);
    let p_a = write_png("sep-a.png", &after);

    let out = run(&[
        "diff",
        p_b.to_str().unwrap(),
        p_a.to_str().unwrap(),
        "--config",
        &config,
        "--ask",
        "What changed?",
        "--vision-mode",
        "separate",
        "--json",
        "--no-ocr",
    ]);
    assert_eq!(code(&out), 0, "{}", stderr_text(&out));
    let json = json_of(&out);
    assert!(json["pixel_diff"]["ssim"].as_f64().unwrap() < 0.9);
    assert!(json["pixel_diff"]["phash_distance"].as_u64().is_some());
    // Separate mode preserves the individual 40x40 dimensions instead of 84x40 composite.
    assert_eq!(json["vision"]["sent_width"], 40);
    assert_eq!(json["vision"]["sent_height"], 40);

    let raw_req = handle.join().expect("server thread");
    let (_, req_body) = raw_req.split_once("\r\n\r\n").expect("http body");
    let parsed: Value = serde_json::from_str(req_body).expect("json body");
    let content = parsed["messages"][1]["content"]
        .as_array()
        .expect("content");
    assert_eq!(
        content.len(),
        3,
        "separate mode must send 1 text + 2 image_url items"
    );
    assert_eq!(content[1]["type"], "image_url");
    assert_eq!(content[2]["type"], "image_url");

    let _ = std::fs::remove_file(config);
    let _ = std::fs::remove_file(p_b);
    let _ = std::fs::remove_file(p_a);
}
