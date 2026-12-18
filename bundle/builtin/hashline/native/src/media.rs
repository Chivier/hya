//! Image attachment helpers shared by the bare and full read tools.

use serde_json::json;

/// Maximum serialized size of the coding tool's attachment array.
pub(crate) const MAX_CODING_ATTACHMENT_BYTES: usize = 2 * 1024 * 1024;

/// Identify a supported image by its file signature and return its MIME type.
#[must_use]
pub fn sniff_image_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if bytes.starts_with(b"\xff\xd8\xff") {
        Some("image/jpeg")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        Some("image/webp")
    } else {
        None
    }
}

/// Largest image file whose one-entry attachment array fits the tool-result budget.
#[must_use]
pub fn max_image_attachment_bytes(mime: &str) -> usize {
    let empty = json!([{"type": "file", "mime": mime, "url": format!("data:{mime};base64,")}]);
    let base64 = MAX_CODING_ATTACHMENT_BYTES.saturating_sub(empty.to_string().len());
    // Padded base64 uses four bytes for every three bytes of file data.
    base64 / 4 * 3
}
