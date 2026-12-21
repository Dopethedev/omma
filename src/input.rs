//! Reading, validating and decoding an image, including region cropping.
//!
//! Everything here treats the input as untrusted: the format comes from the
//! bytes, never from the file extension, and decoding runs under the `image`
//! crate's own limits rather than a post-hoc dimension check.

use std::io::Read;
use std::path::Path;

use image::{AnimationDecoder, DynamicImage, ImageDecoder, ImageFormat, ImageReader};

use crate::config::Config;
use crate::error::{Error, Result};
use crate::report::RegionMeta;

/// Upper bound on animation frames scanned for `--frame N` to avoid CPU DoS.
const MAX_ANIMATION_FRAMES: u32 = 2_000;

pub struct Decoded {
    pub filename: String,
    pub format: ImageFormat,
    pub file_size: u64,
    /// Frame count is readable for GIF, animated WebP, and APNG; `None` when not detectable.
    pub animated: Option<bool>,
    /// EXIF orientation applied during decode (2..=8), if any.
    pub orientation: Option<u16>,
    /// 0-indexed frame decoded when frame selection was requested.
    pub frame: Option<u32>,
    /// Total frames counted when frame selection ran.
    pub frame_count: Option<u32>,
    /// 1-indexed PDF page number when rasterized from a PDF document.
    pub page: Option<u32>,
    pub source_width: u32,
    pub source_height: u32,
    pub region: Option<RegionMeta>,
    pub image: DynamicImage,
}

impl Decoded {
    pub fn width(&self) -> u32 {
        self.image.width()
    }

    pub fn height(&self) -> u32 {
        self.image.height()
    }

    pub fn format_name(&self) -> &'static str {
        format_name(self.format)
    }
}

pub fn format_name(format: ImageFormat) -> &'static str {
    match format {
        ImageFormat::Png => "png",
        ImageFormat::Jpeg => "jpeg",
        ImageFormat::WebP => "webp",
        ImageFormat::Bmp => "bmp",
        ImageFormat::Gif => "gif",
        ImageFormat::Tiff => "tiff",
        other => other.extensions_str().first().copied().unwrap_or("unknown"),
    }
}

/// Read the raw bytes of a path, or of stdin when the path is `-`.
///
/// When `roots` is non-empty the file is opened first and the check then runs
/// against the file that was actually opened, not against the path that was
/// asked for: canonicalizing before opening leaves a window in which a symlink
/// can be swapped for one that points outside the roots.
pub fn read_bytes(
    source: &str,
    limit: u64,
    roots: &[std::path::PathBuf],
) -> Result<(Vec<u8>, u64)> {
    if source == "-" {
        let mut buf = Vec::new();
        std::io::stdin()
            .lock()
            .take(limit.saturating_add(1))
            .read_to_end(&mut buf)
            .map_err(|source| Error::Io {
                path: std::path::PathBuf::from("-"),
                source,
            })?;
        let size = buf.len() as u64;
        if size > limit {
            return Err(Error::TooLarge { size, limit });
        }
        if buf.is_empty() {
            return Err(Error::EmptyInput);
        }
        return Ok((buf, size));
    }

    let path = Path::new(source);
    // Enforce the directory allowlist BEFORE opening the file so an MCP caller
    // cannot probe existence/permissions/sizes outside allowed roots or block
    // on a FIFO outside them.
    if !roots.is_empty() {
        precheck_path_inside_roots(path, roots)?;
    }

    let file = open_nonblocking(path)?;
    let meta = file.metadata().map_err(|err| map_open_error(path, err))?;
    if !meta.is_file() {
        return Err(Error::NotRegularFile(path.to_path_buf()));
    }
    // Re-verify against the opened handle (TOCTOU protection) BEFORE checking
    // file size so size limits cannot act as an oracle on swapped paths.
    if !roots.is_empty() {
        require_opened_file_inside(path, &meta, roots)?;
    }
    if meta.len() > limit {
        return Err(Error::TooLarge {
            size: meta.len(),
            limit,
        });
    }

    let mut bytes = Vec::new();
    file.take(limit.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|err| map_open_error(path, err))?;
    if bytes.len() as u64 > limit {
        return Err(Error::TooLarge {
            size: bytes.len() as u64,
            limit,
        });
    }
    if bytes.is_empty() {
        return Err(Error::EmptyInput);
    }
    let size = bytes.len() as u64;
    Ok((bytes, size))
}

fn map_open_error(path: &Path, err: std::io::Error) -> Error {
    match err.kind() {
        std::io::ErrorKind::NotFound => Error::NotFound(path.to_path_buf()),
        // Windows can reject opening a directory before we can inspect the handle.
        #[cfg(windows)]
        std::io::ErrorKind::PermissionDenied if path.is_dir() => {
            Error::NotRegularFile(path.to_path_buf())
        }
        std::io::ErrorKind::PermissionDenied => Error::Permission(path.to_path_buf()),
        _ => Error::Io {
            path: path.to_path_buf(),
            source: err,
        },
    }
}

/// Decode bytes with the configured limits applied during decoding.
pub fn decode(source: &str, bytes: Vec<u8>, file_size: u64, config: &Config) -> Result<Decoded> {
    decode_frame(source, bytes, file_size, config, None)
}

/// Decode bytes with optional 0-indexed animated frame selection (GIF, WebP, APNG).
pub fn decode_frame(
    source: &str,
    bytes: Vec<u8>,
    file_size: u64,
    config: &Config,
    frame_index: Option<u32>,
) -> Result<Decoded> {
    if is_markup(&bytes) {
        return Err(Error::UnsupportedFormat(
            "svg or other XML markup is not supported".to_string(),
        ));
    }

    let mut limits = image::Limits::default();
    limits.max_image_width = Some(config.general.max_dimension);
    limits.max_image_height = Some(config.general.max_dimension);
    limits.max_alloc = Some(config.max_alloc_bytes());

    let mut reader = ImageReader::new(std::io::Cursor::new(&bytes))
        .with_guessed_format()
        .map_err(|err| Error::Decode(err.to_string()))?;
    let format = reader
        .format()
        .ok_or_else(|| Error::UnsupportedFormat("unrecognized image content".to_string()))?;

    let (raw_image, frame, frame_count, anim_from_decoder) = if let Some(target) = frame_index {
        let f = decode_selected_frame(&bytes, format, target, limits, config)?;
        (f.image, f.frame, f.frame_count, f.animated)
    } else {
        reader.limits(limits);
        let raw_image = reader
            .decode()
            .map_err(|err| map_decode_error(err, config, &bytes))?;
        (raw_image, None, None, None)
    };

    let detected_orientation = crate::exif::detect_orientation(&bytes, format);
    let (image, orientation) = crate::exif::apply_orientation(raw_image, detected_orientation);

    let (width, height) = (image.width(), image.height());
    if width == 0 || height == 0 {
        return Err(Error::Decode("image has zero extent".to_string()));
    }
    let pixels = u64::from(width) * u64::from(height);
    if pixels > config.general.max_pixels {
        return Err(Error::Dimensions {
            width,
            height,
            max_pixels: config.general.max_pixels,
            max_dimension: config.general.max_dimension,
        });
    }

    let animated = anim_from_decoder.or_else(|| {
        if format == ImageFormat::Gif {
            gif_is_animated(&bytes)
        } else {
            None
        }
    });

    Ok(Decoded {
        filename: filename_of(source),
        format,
        file_size,
        animated,
        orientation,
        frame,
        frame_count,
        page: None,
        source_width: width,
        source_height: height,
        region: None,
        image,
    })
}

struct SelectedFrame {
    image: DynamicImage,
    frame: Option<u32>,
    frame_count: Option<u32>,
    animated: Option<bool>,
}

fn decode_selected_frame(
    bytes: &[u8],
    format: ImageFormat,
    target: u32,
    limits: image::Limits,
    config: &Config,
) -> Result<SelectedFrame> {
    if target >= MAX_ANIMATION_FRAMES {
        return Err(Error::Usage(format!(
            "frame index {target} exceeds the maximum supported frame index ({})",
            MAX_ANIMATION_FRAMES - 1
        )));
    }
    match format {
        ImageFormat::Gif => {
            let mut decoder = image::codecs::gif::GifDecoder::new(std::io::Cursor::new(bytes))
                .map_err(|err| map_decode_error(err, config, bytes))?;
            decoder
                .set_limits(limits)
                .map_err(|err| map_decode_error(err, config, bytes))?;
            extract_from_frames(decoder.into_frames(), target, config, bytes)
        }
        ImageFormat::WebP => {
            let mut decoder = image::codecs::webp::WebPDecoder::new(std::io::Cursor::new(bytes))
                .map_err(|err| map_decode_error(err, config, bytes))?;
            decoder
                .set_limits(limits.clone())
                .map_err(|err| map_decode_error(err, config, bytes))?;
            if decoder.has_animation() {
                extract_from_frames(decoder.into_frames(), target, config, bytes)
            } else {
                decode_single_frame_fallback(bytes, target, limits, config)
            }
        }
        ImageFormat::Png => {
            let mut decoder = image::codecs::png::PngDecoder::new(std::io::Cursor::new(bytes))
                .map_err(|err| map_decode_error(err, config, bytes))?;
            decoder
                .set_limits(limits.clone())
                .map_err(|err| map_decode_error(err, config, bytes))?;
            if decoder.is_apng().unwrap_or(false) {
                let apng = decoder
                    .apng()
                    .map_err(|err| map_decode_error(err, config, bytes))?;
                extract_from_frames(apng.into_frames(), target, config, bytes)
            } else {
                decode_single_frame_fallback(bytes, target, limits, config)
            }
        }
        _ => decode_single_frame_fallback(bytes, target, limits, config),
    }
}

fn decode_single_frame_fallback(
    bytes: &[u8],
    target: u32,
    limits: image::Limits,
    config: &Config,
) -> Result<SelectedFrame> {
    if target > 0 {
        return Err(Error::Usage(format!(
            "frame {target} requested, but this image is not animated (only frame 0 exists)"
        )));
    }
    let mut reader = ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|err| Error::Decode(err.to_string()))?;
    reader.limits(limits);
    let img = reader
        .decode()
        .map_err(|err| map_decode_error(err, config, bytes))?;
    Ok(SelectedFrame {
        image: img,
        frame: Some(0),
        frame_count: Some(1),
        animated: Some(false),
    })
}

fn extract_from_frames<'a>(
    frames: image::Frames<'a>,
    target: u32,
    config: &Config,
    bytes: &[u8],
) -> Result<SelectedFrame> {
    let mut selected: Option<DynamicImage> = None;
    let mut count = 0u32;
    for frame in frames {
        let frame = frame.map_err(|err| map_decode_error(err, config, bytes))?;
        if count == target {
            selected = Some(DynamicImage::ImageRgba8(frame.into_buffer()));
        }
        count += 1;
        if count >= MAX_ANIMATION_FRAMES {
            break;
        }
    }
    match selected {
        Some(img) => Ok(SelectedFrame {
            image: img,
            frame: Some(target),
            frame_count: Some(count),
            animated: Some(count > 1),
        }),
        None => Err(Error::Usage(format!(
            "frame {target} out of range; image has {count} frame(s) (0..{})",
            count.saturating_sub(1)
        ))),
    }
}

fn map_decode_error(err: image::ImageError, config: &Config, bytes: &[u8]) -> Error {
    let text = err.to_string();
    if matches!(err, image::ImageError::Limits(_))
        || text.contains("limit")
        || text.contains("Limits")
    {
        // The decoder refused before allocating; distinguish dimension/pixel
        // limits from memory allocation limits using the header dimensions.
        if let Some((width, height)) = probe_dimensions(bytes) {
            let pixels = u64::from(width) * u64::from(height);
            if width > config.general.max_dimension
                || height > config.general.max_dimension
                || pixels > config.general.max_pixels
            {
                return Error::Dimensions {
                    width,
                    height,
                    max_pixels: config.general.max_pixels,
                    max_dimension: config.general.max_dimension,
                };
            }
            return Error::Decode(format!(
                "image ({width}x{height}) exceeds the configured decode allocation limit ({} MB): {text}",
                config.general.max_alloc_mb
            ));
        }
        return Error::Dimensions {
            width: config.general.max_dimension,
            height: config.general.max_dimension,
            max_pixels: config.general.max_pixels,
            max_dimension: config.general.max_dimension,
        };
    }
    if matches!(err, image::ImageError::Unsupported(_)) {
        return Error::UnsupportedFormat(text);
    }
    Error::Decode(text)
}

/// Header-only dimension read, without our limits, so an oversized image can
/// still be described accurately in the error.
fn probe_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    let mut reader = ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .ok()?;
    reader.no_limits();
    reader.into_dimensions().ok()
}

/// XML/SVG sniffing: an image file never starts with `<`.
fn is_markup(bytes: &[u8]) -> bool {
    bytes
        .iter()
        .find(|byte| !byte.is_ascii_whitespace())
        .is_some_and(|byte| *byte == b'<')
}

fn filename_of(source: &str) -> String {
    if source == "-" {
        return "stdin".to_string();
    }
    Path::new(source)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| source.to_string())
}

/// Count GIF image descriptors directly from the raw stream without decoding
/// any pixel buffers, so animated detection uses O(1) memory and cannot bypass
/// `max_alloc_mb`.
fn gif_is_animated(bytes: &[u8]) -> Option<bool> {
    if bytes.len() < 13 || (!bytes.starts_with(b"GIF87a") && !bytes.starts_with(b"GIF89a")) {
        return None;
    }
    let mut pos = 13usize;
    let packed = bytes[10];
    if (packed & 0x80) != 0 {
        let gct_entries = 1usize << ((packed & 0x07) + 1);
        pos = pos.checked_add(gct_entries * 3)?;
    }

    let mut frames = 0usize;
    while pos < bytes.len() {
        match bytes[pos] {
            // Trailer: end of GIF stream.
            0x3B => break,
            // Extension introducer: skip label + data sub-blocks.
            0x21 => {
                pos = pos.checked_add(2)?;
                pos = skip_gif_sub_blocks(bytes, pos)?;
            }
            // Image descriptor.
            0x2C => {
                frames += 1;
                if frames > 1 {
                    return Some(true);
                }
                if pos.checked_add(10)? > bytes.len() {
                    return None;
                }
                let local_packed = bytes[pos + 9];
                pos += 10;
                if (local_packed & 0x80) != 0 {
                    let lct_entries = 1usize << ((local_packed & 0x07) + 1);
                    pos = pos.checked_add(lct_entries * 3)?;
                }
                // LZW minimum code size byte + image data sub-blocks.
                pos = pos.checked_add(1)?;
                pos = skip_gif_sub_blocks(bytes, pos)?;
            }
            // Padding NULs between blocks occur in some real-world GIFs.
            0x00 => pos += 1,
            _ => break,
        }
    }
    (frames > 0).then_some(frames > 1)
}

fn skip_gif_sub_blocks(bytes: &[u8], mut pos: usize) -> Option<usize> {
    loop {
        let len = usize::from(*bytes.get(pos)?);
        pos += 1;
        if len == 0 {
            return Some(pos);
        }
        pos = pos.checked_add(len)?;
        if pos > bytes.len() {
            return None;
        }
    }
}

/// Parse `X,Y,W,H` into four numbers, rejecting anything malformed.
pub fn parse_box(spec: &str) -> Result<(u32, u32, u32, u32)> {
    let parts: Vec<&str> = spec.split(',').map(str::trim).collect();
    if parts.len() != 4 {
        return Err(Error::Region {
            region: spec.to_string(),
            reason: "expected X,Y,W,H".to_string(),
        });
    }
    let mut values = [0u32; 4];
    for (index, part) in parts.iter().enumerate() {
        values[index] = part.parse().map_err(|_| Error::Region {
            region: spec.to_string(),
            reason: format!("{part:?} is not a whole number"),
        })?;
    }
    let [x, y, width, height] = values;
    Ok((x, y, width, height))
}

/// Paint opaque grey over `X,Y,W,H` rectangles before anything reads pixels.
///
/// This runs on the decoded image, so a covered area is absent from OCR, the
/// colour grid, layout regions and the copy sent to a vision model alike. That
/// is the point: cropping only changed what the model saw while the report kept
/// the text. Coordinates address the image as it stands at this moment — source
/// pixels, or the crop's pixels when a region was requested first — and a box
/// that runs past the edge is clamped rather than refused.
pub fn redact(image: &mut DynamicImage, specs: &[String]) -> Result<Vec<RegionMeta>> {
    let mut applied = Vec::with_capacity(specs.len());
    for spec in specs {
        let (x, y, width, height) = parse_box(spec)?;
        let (source_width, source_height) = (image.width(), image.height());
        if width == 0 || height == 0 {
            return Err(Error::Region {
                region: spec.clone(),
                reason: "width and height must be greater than 0".to_string(),
            });
        }
        if x >= source_width || y >= source_height {
            return Err(Error::Region {
                region: spec.clone(),
                reason: format!(
                    "origin ({x},{y}) lies outside the {source_width}x{source_height} image"
                ),
            });
        }
        let width = width.min(source_width - x);
        let height = height.min(source_height - y);
        let fill = image::RgbaImage::from_pixel(width, height, image::Rgba([128, 128, 128, 255]));
        image::imageops::replace(
            image,
            &DynamicImage::ImageRgba8(fill),
            i64::from(x),
            i64::from(y),
        );
        applied.push(RegionMeta {
            source: None,
            replacement: Some("blank"),
            x,
            y,
            width,
            height,
            source_width,
            source_height,
        });
    }
    Ok(applied)
}

/// Parse `X,Y,W,H` and crop, validating against the decoded image.
pub fn crop(image: DynamicImage, spec: &str) -> Result<(DynamicImage, RegionMeta)> {
    let (x, y, width, height) = parse_box(spec)?;
    let (source_width, source_height) = (image.width(), image.height());
    if width == 0 || height == 0 {
        return Err(Error::Region {
            region: spec.to_string(),
            reason: "width and height must be greater than 0".to_string(),
        });
    }
    if x >= source_width || y >= source_height {
        return Err(Error::Region {
            region: spec.to_string(),
            reason: format!(
                "origin ({x},{y}) lies outside the {source_width}x{source_height} image"
            ),
        });
    }
    if u64::from(x) + u64::from(width) > u64::from(source_width)
        || u64::from(y) + u64::from(height) > u64::from(source_height)
    {
        return Err(Error::Region {
            region: spec.to_string(),
            reason: format!("region extends past the {source_width}x{source_height} image"),
        });
    }
    let cropped = image.crop_imm(x, y, width, height);
    Ok((
        cropped,
        RegionMeta {
            source: None,
            replacement: None,
            x,
            y,
            width,
            height,
            source_width,
            source_height,
        },
    ))
}

/// Open a path without blocking on FIFOs/special files on Unix.
fn open_nonblocking(path: &Path) -> Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY);
    }
    options.open(path).map_err(|err| map_open_error(path, err))
}

/// Pre-open boundary check: reject any path outside `roots` before opening the
/// file so callers cannot probe host file existence, permissions or sizes, nor
/// hang on a special file outside the allowlist.
fn precheck_path_inside_roots(path: &Path, roots: &[std::path::PathBuf]) -> Result<()> {
    let canonical_roots: Vec<std::path::PathBuf> = roots
        .iter()
        .filter_map(|root| std::fs::canonicalize(root).ok())
        .collect();
    let denied = || {
        Error::Usage(format!(
            "{} is outside the allowed directories",
            path.display()
        ))
    };
    if canonical_roots.is_empty() {
        return Err(denied());
    }
    match std::fs::canonicalize(path) {
        Ok(canonical) => {
            if canonical_roots
                .iter()
                .any(|root| canonical.starts_with(root))
            {
                Ok(())
            } else {
                Err(denied())
            }
        }
        Err(err) => {
            // Only surface NotFound/Permission when the path's nearest existing
            // ancestor is itself inside an allowed root; otherwise return a
            // uniform "outside the allowed directories" denial.
            let abs = if path.is_absolute() {
                path.to_path_buf()
            } else {
                std::env::current_dir()
                    .map(|cwd| cwd.join(path))
                    .unwrap_or_else(|_| path.to_path_buf())
            };
            let mut cursor = abs.as_path();
            while let Some(parent) = cursor.parent() {
                if let Ok(canon_parent) = std::fs::canonicalize(parent) {
                    if canonical_roots
                        .iter()
                        .any(|root| canon_parent.starts_with(root))
                    {
                        return Err(map_open_error(path, err));
                    }
                    return Err(denied());
                }
                cursor = parent;
            }
            Err(denied())
        }
    }
}

/// Require the file that was opened to live inside one of the allowed roots.
///
/// The identity of the opened file (device and inode on Unix) is compared with
/// what the path resolves to now. A symlink swapped in between the open and the
/// resolve changes that identity, so the read is refused instead of silently
/// following the new target out of the allowlist.
fn require_opened_file_inside(
    path: &Path,
    opened: &std::fs::Metadata,
    roots: &[std::path::PathBuf],
) -> Result<()> {
    let canonical = std::fs::canonicalize(path).map_err(|err| map_open_error(path, err))?;
    let mut inside = false;
    for root in roots {
        let Ok(root) = std::fs::canonicalize(root) else {
            continue;
        };
        if canonical.starts_with(&root) {
            inside = true;
            break;
        }
    }
    if !inside {
        return Err(Error::Usage(format!(
            "{} is outside the allowed directories",
            path.display()
        )));
    }
    let now = std::fs::metadata(&canonical).map_err(|err| map_open_error(path, err))?;
    if !same_file(opened, &now) {
        return Err(Error::Usage(format!(
            "{} changed while it was being opened",
            path.display()
        )));
    }
    Ok(())
}

#[cfg(unix)]
fn same_file(a: &std::fs::Metadata, b: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    a.dev() == b.dev() && a.ino() == b.ino()
}

#[cfg(not(unix))]
fn same_file(a: &std::fs::Metadata, b: &std::fs::Metadata) -> bool {
    a.len() == b.len() && a.modified().ok() == b.modified().ok()
}

impl Decoded {
    /// Encode the analyzed image as PNG, in memory. OCR is fed through stdin so
    /// no temporary file is ever written.
    pub fn png_bytes(&self) -> Result<Vec<u8>> {
        encode_png(&self.image).map_err(Error::Decode)
    }
}

/// Re-encode a decoded image as PNG; shared by OCR and the vision upload.
pub fn encode_png(image: &DynamicImage) -> std::result::Result<Vec<u8>, String> {
    let mut buffer = std::io::Cursor::new(Vec::new());
    image
        .write_to(&mut buffer, ImageFormat::Png)
        .map_err(|err| format!("cannot re-encode image: {err}"))?;
    Ok(buffer.into_inner())
}

#[cfg(test)]
mod root_tests {
    use super::*;
    use std::path::PathBuf;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("omma-root-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        dir
    }

    #[test]
    fn the_opened_file_must_be_the_one_the_path_names() {
        let root = scratch("identity");
        let inside = root.join("inside.png");
        std::fs::write(&inside, b"x").expect("write");
        let outside = std::env::temp_dir().join(format!("omma-outside-{}.png", std::process::id()));
        std::fs::write(&outside, b"y").expect("write");

        let opened = std::fs::File::open(&inside).expect("open");
        let meta = opened.metadata().expect("meta");
        let roots = vec![root.clone()];

        // The file we hold is the one the path names: allowed.
        require_opened_file_inside(&inside, &meta, &roots).expect("inside file is allowed");

        // A path outside the roots is refused even if we hold a file.
        let denied = require_opened_file_inside(&outside, &meta, &roots);
        assert!(denied.is_err(), "a path outside the roots must be refused");

        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_file(&outside);
    }
}
