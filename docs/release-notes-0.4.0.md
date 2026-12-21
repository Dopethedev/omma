# Omma 0.4.0

This release fixes 28 security, redaction, OCR, diff, and MCP issues and ships major perception, document, accessibility, and MCP server capabilities while keeping `schema_version: "1.0"` and zero external runtime requirements beyond optional Tesseract and `pdftoppm`.

## Security & Bug Fixes

- **Filesystem & input hardening:** pre-open `allowed_directories` enforcement (removing host file existence/size side-channels), `O_NONBLOCK | O_NOCTTY` on Unix to prevent FIFO hangs, zero-allocation GIF animation detection, strict base64 padding and line-wrapped size checks, and CLI isolation from `[mcp] allowed_directories`.
- **Auto-redaction accuracy:** per-line sliding word-span matching catches spaced phone numbers and card numbers beside other digits; bracketed/punctuated emails are detected; 2D bounding-box containment prevents erasing adjacent PII columns on the same row.
- **Vision & terminal safety:** `vision::ask` enforces loopback/HTTPS endpoint policy directly, supports IPv6 loopback and uppercase `HTTPS://`, caps HTTP responses at 2 MiB, accounts for base64 +33% expansion in `max_request_mb`, and sanitizes `warning.message`, `vision.provider`, `vision.model`, and `ocr.language` in text output.
- **OCR, layout, diff & MCP fixes:** consolidated 3 Tesseract spawns into 2 direct TSV passes with confidence-weighted scoring; fixed `--layout` standalone execution, quantized `grid.cells`, omitted `replacement` on crop `region`, non-blocking `omma_capabilities`, config-respecting MCP defaults, alpha-aware diff colour averages, reading-order diff text, and normalized `changed_blocks`.

## New Features

- **Token-budgeted output & 2D spatial layout:** `--detail full|standard|summary`, `--compact`, RLE colour grid (`grid.rle`), 2D monospace spatial text canvas (`layout.spatial_text`), and deterministic Markdown table reconstruction (`layout.tables`).
- **Dark-mode OCR & pure-Rust extractors:** automatic inverted grayscale retry on dark-mode screenshots (`ocr.auto_invert_dark`), zero-dependency EXIF orientation auto-rotation (`image.orientation`), pure-Rust QR code decoding (`qr_codes[]`, `untrusted: true`), and measured **WCAG 2.1 colour contrast** per text region (`layout.regions[].contrast`).
- **Perceptual diff & multi-image vision diff:** 64-bit `dHash` (`image.phash`, `pixel_diff.phash_distance`), windowed luminance SSIM (`pixel_diff.ssim`), and `--vision-mode side-by-side|separate`.
- **Developer-grade `--redact-auto`:** built-in detectors for AWS, GitHub, OpenAI/Anthropic/Stripe, Slack, and Google API keys, JWTs, `Bearer <token>` spans, US SSNs, and `[redaction] custom_prefixes`.
- **Vision modes, structured JSON & Set-of-Mark:** `--mode general|document|ui|chart|table`, OpenAI-compatible `--schema FILE` / MCP `response_schema` (`vision.structured`), and Set-of-Mark overlays (`--annotate grid|regions|both`, `--save-annotated`).
- **PDFs, animated frames, clipboard, batch & cache:** PDF page rasterization (`--pages 1-5`, `--dpi`), animated GIF/WebP/APNG frame selection (`--frame N`), OS clipboard input (`--clipboard`), multi-image batch mode (`omma *.png`, MCP `analyze_images`), opt-in SHA-256 disk cache (`--cache`), and pluggable `OcrBackend` trait.
- **Modern MCP server:** Streamable HTTP transport (`omma mcp serve --http 127.0.0.1:8787`), `omma://capabilities` resource, 4 built-in prompt templates (`debug_error_screenshot`, `review_ui_diff`, `extract_chart_data`, `audit_accessibility_contrast`), and live `notifications/progress` updates.

```sh
omma screenshot.png --compact --json
omma invoice.pdf --pages 1-3 --json
omma --clipboard --mode ui --annotate both --ask "What error is shown?"
omma mcp serve --http 127.0.0.1:8787
```

The release includes Linux x86-64, macOS arm64 and x86-64, and Windows x86-64 binaries with SHA-256 checksums. The Linux binary requires glibc 2.39 or later. OCR requires Tesseract; PDF rendering requires `pdftoppm` (`poppler-utils` / `poppler`).
