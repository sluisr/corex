//! Images produced by tools (e.g. `read_image`) waiting to reach the model.
//!
//! A `tool` message carries text only, and OpenAI-style APIs reject any other message between an
//! assistant turn's tool calls and their responses. So a tool parks its image here and the agent
//! loop, once *every* tool response of the turn is recorded, drains the queue into one `user`
//! message with image parts. That shape is accepted by every provider.

use std::io::Cursor;
use std::sync::{Mutex, OnceLock};

use base64::Engine;
use image::imageops::FilterType;
use image::ImageFormat;

use crate::types::{ContentPart, Message};

pub const MAX_IMAGE_SIDE: u32 = 1280;
const JPEG_QUALITY: u8 = 82;

struct PendingImage {
    label: String,
    data_uri: String,
}

fn queue() -> &'static Mutex<Vec<PendingImage>> {
    static QUEUE: OnceLock<Mutex<Vec<PendingImage>>> = OnceLock::new();
    QUEUE.get_or_init(Default::default)
}

pub fn compress_image_bytes(bytes: &[u8], mime: &str, max_side: u32) -> (Vec<u8>, String) {
    // Preserve animated GIFs verbatim.
    if mime.eq_ignore_ascii_case("image/gif") {
        return (bytes.to_vec(), mime.to_string());
    }
    let Ok(img) = image::load_from_memory(bytes) else {
        return (bytes.to_vec(), mime.to_string());
    };
    let (w, h) = (img.width(), img.height());
    let needs_resize = w > max_side || h > max_side;
    // Do not lossily re-encode an already-fitting JPEG.
    if !needs_resize && (mime.eq_ignore_ascii_case("image/jpeg") || mime.eq_ignore_ascii_case("image/jpg")) {
        return (bytes.to_vec(), mime.to_string());
    }
    let resized = if needs_resize {
        img.resize(max_side, max_side, FilterType::Lanczos3)
    } else {
        img
    };

    // Only transcode to JPEG when there is no alpha channel; flattening alpha onto black corrupts
    // transparent PNG icons and UI captures.
    if !resized.color().has_alpha() {
        let mut jpeg_buf = Vec::new();
        let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg_buf, JPEG_QUALITY);
        if encoder.encode_image(&resized.to_rgb8()).is_ok()
            && (needs_resize || jpeg_buf.len() <= (bytes.len() / 4) * 3)
            && jpeg_buf.len() < bytes.len()
        {
            return (jpeg_buf, "image/jpeg".to_string());
        }
    }

    if needs_resize {
        let mut png_buf = Cursor::new(Vec::new());
        if resized.write_to(&mut png_buf, ImageFormat::Png).is_ok() {
            let out = png_buf.into_inner();
            if out.len() < bytes.len() {
                return (out, "image/png".to_string());
            }
        }
    }

    (bytes.to_vec(), mime.to_string())
}

pub fn compress_image_data_uri(data_uri: &str) -> String {
    let Some(rest) = data_uri.strip_prefix("data:").or_else(|| data_uri.strip_prefix("DATA:")) else {
        return data_uri.to_string();
    };
    let lower_rest = rest.to_ascii_lowercase();
    let Some(marker_pos) = lower_rest.find(";base64,") else {
        return data_uri.to_string();
    };
    let header = &rest[..marker_pos];
    let b64 = &rest[marker_pos + ";base64,".len()..];
    if !header.to_ascii_lowercase().starts_with("image/") {
        return data_uri.to_string();
    }
    let raw = match base64::engine::general_purpose::STANDARD.decode(b64) {
        Ok(bytes) => bytes,
        Err(_) => {
            let cleaned: String = b64.chars().filter(|c| !c.is_ascii_whitespace()).collect();
            let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(&cleaned) else {
                return data_uri.to_string();
            };
            bytes
        }
    };
    let (compressed, mime) = compress_image_bytes(&raw, header, MAX_IMAGE_SIDE);
    if compressed.len() == raw.len() && mime.eq_ignore_ascii_case(header) {
        return data_uri.to_string();
    }
    let encoded = base64::engine::general_purpose::STANDARD.encode(&compressed);
    format!("data:{};base64,{}", mime, encoded)
}

pub fn push_tool_image(label: impl Into<String>, data_uri: impl Into<String>) {
    let compressed = compress_image_data_uri(&data_uri.into());
    if let Ok(mut q) = queue().lock() {
        q.push(PendingImage {
            label: label.into(),
            data_uri: compressed,
        });
    }
}

/// Queues a tool image without resizing or re-encoding it.
///
/// Used by MCP tools (especially Computer Use backends like `dsh --profile cua-mcp`, Trycua, and
/// Codex CUA) whose pixel coordinates are anchored to the exact screenshot dimensions returned by
/// the server.
pub fn push_tool_image_exact(label: impl Into<String>, data_uri: impl Into<String>) {
    if let Ok(mut q) = queue().lock() {
        q.push(PendingImage {
            label: label.into(),
            data_uri: data_uri.into(),
        });
    }
}

/// Start of the text that labels the `user` message carrying tool images.
const NOTICE_PREFIX: &str = "[Image(s) loaded by the read_image tool:";

/// True for the bookkeeping `user` message built by [`drain_tool_images_message`]: the user did not
/// write it, so it is not shown in the feed nor counted as one of their requests.
pub fn is_tool_image_message(message: &Message) -> bool {
    message.role == "user"
        && message
            .display_text()
            .is_some_and(|text| text.starts_with(NOTICE_PREFIX))
}

/// Empties the queue into a single user message, or `None` when no tool produced an image.
/// Call it after all tool responses of the turn were appended and before the next model request.
pub fn drain_tool_images_message() -> Option<Message> {
    let pending = std::mem::take(&mut *queue().lock().ok()?);
    if pending.is_empty() {
        return None;
    }
    let names: Vec<&str> = pending.iter().map(|p| p.label.as_str()).collect();
    let mut parts = vec![ContentPart::text(format!("{} {}]", NOTICE_PREFIX, names.join(", ")))];
    parts.extend(pending.iter().map(|p| ContentPart::image_url(p.data_uri.clone())));
    Some(Message::user_parts(parts))
}

#[cfg(test)]
mod tests {
    use super::*;

    static TEST_QUEUE_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn queued_images_become_one_user_message_and_the_queue_empties() {
        let _lock = TEST_QUEUE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _ = drain_tool_images_message();
        push_tool_image("a.png", "data:image/png;base64,AAAA");
        push_tool_image("b.png", "data:image/png;base64,BBBB");
        let msg = drain_tool_images_message().expect("a message");
        assert_eq!(msg.role, "user");
        assert!(is_tool_image_message(&msg));
        assert!(!is_tool_image_message(&Message::user("hello")));
        match msg.content {
            Some(crate::types::MessageContent::Parts(parts)) => assert_eq!(parts.len(), 3),
            _ => panic!("expected multipart content"),
        }
        assert!(drain_tool_images_message().is_none());
    }

    #[test]
    fn compress_image_bytes_resizes_and_adopts_smaller_jpeg() {
        let mut img = image::RgbImage::new(2000, 1000);
        for (x, y, p) in img.enumerate_pixels_mut() {
            *p = image::Rgb([(x % 251) as u8, (y % 241) as u8, ((x + y) % 239) as u8]);
        }
        let mut png_bytes = Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(img)
            .write_to(&mut png_bytes, ImageFormat::Png)
            .unwrap();
        let raw = png_bytes.into_inner();

        let (compressed, mime) = compress_image_bytes(&raw, "image/png", 1000);
        assert_eq!(mime, "image/jpeg");
        assert!(compressed.len() <= (raw.len() / 4) * 3);
        let decoded = image::load_from_memory(&compressed).unwrap();
        assert_eq!(decoded.width(), 1000);
        assert_eq!(decoded.height(), 500);
    }

    #[test]
    fn push_tool_image_exact_preserves_original_dimensions_for_cua() {
        let _lock = TEST_QUEUE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _ = drain_tool_images_message();
        let img = image::RgbImage::new(1600, 900);
        let mut png_bytes = Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(img)
            .write_to(&mut png_bytes, ImageFormat::Png)
            .unwrap();
        let uri = format!(
            "data:image/png;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(png_bytes.into_inner())
        );

        push_tool_image_exact("mcp:cua:screenshot", uri.clone());
        let msg = drain_tool_images_message().expect("queued image");
        match msg.content {
            Some(crate::types::MessageContent::Parts(parts)) => {
                assert_eq!(parts.len(), 2);
                assert_eq!(parts[1].part_type, "image_url");
                assert_eq!(parts[1].image_url.as_ref().expect("image_url").url, uri);
            }
            _ => panic!("expected multipart content"),
        }
    }

    #[test]
    fn compress_image_bytes_preserves_transparent_png_alpha() {
        let mut img = image::RgbaImage::new(1600, 900);
        for (x, y, p) in img.enumerate_pixels_mut() {
            let alpha = if x < 800 { 0 } else { 255 };
            *p = image::Rgba([(x % 251) as u8, (y % 241) as u8, ((x + y) % 239) as u8, alpha]);
        }
        let mut png_bytes = Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(img)
            .write_to(&mut png_bytes, ImageFormat::Png)
            .unwrap();
        let raw = png_bytes.into_inner();

        let (compressed, mime) = compress_image_bytes(&raw, "image/png", 1000);
        assert_eq!(mime, "image/png", "transparent PNG must never be flattened to JPEG");
        let decoded = image::load_from_memory(&compressed).unwrap();
        assert!(decoded.color().has_alpha());
    }
}
