use crate::core_kernel::kernel::request::RecordedAttachment;
use base64::Engine as _;
use hya_domain::domain::PartId;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

pub(crate) const MAX_ATTACHMENT_BYTES: usize = 10 * 1024 * 1024;
pub(crate) const MAX_TURN_ATTACHMENT_BYTES: usize = 20 * 1024 * 1024;
pub(crate) const IMAGE_MIME_TYPES: &[&str] =
    &["image/png", "image/jpeg", "image/gif", "image/webp"];

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PromptAttachment {
    pub name: String,
    pub mime: String,
    pub data: Vec<u8>,
    pub path: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum AttachmentError {
    #[error("attachment {index} has no name")]
    MissingName { index: usize },
    #[error("attachment `{name}` is empty")]
    Empty { name: String },
    #[error(
        "attachment `{name}` has unsupported type `{mime}`; supported: image/png, image/jpeg, image/gif, image/webp"
    )]
    UnsupportedType { name: String, mime: String },
    #[error("attachment `{name}` is not a PNG, JPEG, GIF, or WebP image")]
    NotAnImage { name: String },
    #[error("attachment `{name}` is declared `{declared}` but its bytes are `{detected}`")]
    TypeMismatch {
        name: String,
        declared: String,
        detected: &'static str,
    },
    #[error("attachment `{name}` is {size} bytes; the limit is {limit} bytes (10 MiB)")]
    TooLarge {
        name: String,
        size: usize,
        limit: usize,
    },
    #[error("attachments total {total} bytes; the per-turn limit is {limit} bytes (20 MiB)")]
    TurnTooLarge { total: usize, limit: usize },
}

pub(crate) fn sniff_image_mime(b: &[u8]) -> Option<&'static str> {
    if b.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if b.starts_with(&[0xff, 0xd8, 0xff]) {
        Some("image/jpeg")
    } else if b.starts_with(b"GIF87a") || b.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if b.len() >= 12 && &b[..4] == b"RIFF" && &b[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

pub fn validate_prompt_attachments(
    attachments: &mut [PromptAttachment],
) -> Result<(), AttachmentError> {
    let mut total = 0usize;
    for (index, a) in attachments.iter_mut().enumerate() {
        let name = a.name.trim().to_string();
        if name.is_empty() {
            return Err(AttachmentError::MissingName { index });
        }
        if a.data.is_empty() {
            return Err(AttachmentError::Empty { name });
        }
        let declared = a.mime.trim().to_ascii_lowercase();
        if !declared.is_empty() && !IMAGE_MIME_TYPES.contains(&declared.as_str()) {
            return Err(AttachmentError::UnsupportedType {
                name,
                mime: a.mime.clone(),
            });
        }
        let size = a.data.len();
        if size > MAX_ATTACHMENT_BYTES {
            return Err(AttachmentError::TooLarge {
                name,
                size,
                limit: MAX_ATTACHMENT_BYTES,
            });
        }
        let detected = sniff_image_mime(&a.data)
            .ok_or_else(|| AttachmentError::NotAnImage { name: name.clone() })?;
        if !declared.is_empty() && declared != detected {
            return Err(AttachmentError::TypeMismatch {
                name,
                declared,
                detected,
            });
        }
        (a.name, a.mime) = (name, detected.into());
        a.path = a
            .path
            .take()
            .map(|p| p.trim().to_string())
            .filter(|p| !p.is_empty());
        total = total.saturating_add(size);
    }
    if total > MAX_TURN_ATTACHMENT_BYTES {
        return Err(AttachmentError::TurnTooLarge {
            total,
            limit: MAX_TURN_ATTACHMENT_BYTES,
        });
    }
    Ok(())
}

pub(crate) fn blob_hash(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}
pub(crate) fn data_url(mime: &str, bytes: &[u8]) -> String {
    format!(
        "data:{mime};base64,{}",
        base64::engine::general_purpose::STANDARD.encode(bytes)
    )
}
pub(crate) fn file_entry(part: PartId, a: &PromptAttachment, hash: &str) -> Value {
    let mut v = json!({ "type": "image_attachment", "part": part.to_string(), "name": a.name, "mime": a.mime, "size": a.data.len(), "blob": hash });
    if let (Some(p), Some(m)) = (&a.path, v.as_object_mut()) {
        m.insert("path".into(), p.clone().into());
    }
    v
}
pub fn recorded_attachments(files: &[Value]) -> Vec<RecordedAttachment> {
    files
        .iter()
        .filter_map(RecordedAttachment::from_entry)
        .collect()
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\x00\x00";
    fn img(name: &str, mime: &str, data: &[u8]) -> PromptAttachment {
        PromptAttachment {
            name: name.into(),
            mime: mime.into(),
            data: data.to_vec(),
            path: None,
        }
    }

    #[test]
    fn attachments_sniff_validate_and_round_trip() {
        assert_eq!(sniff_image_mime(PNG), Some("image/png"));
        assert_eq!(sniff_image_mime(b"\xff\xd8\xff\xdb"), Some("image/jpeg"));
        assert_eq!(sniff_image_mime(b"GIF89a.."), Some("image/gif"));
        assert_eq!(
            sniff_image_mime(b"RIFF\0\0\0\0WEBPVP8 "),
            Some("image/webp")
        );
        assert_eq!(
            (
                sniff_image_mime(b"RIFF\0\0\0\0WAVE"),
                sniff_image_mime(b"<svg/>")
            ),
            (None, None)
        );
        let mut ok = [img(" a.png ", "IMAGE/PNG", PNG), img("b", "", PNG)];
        validate_prompt_attachments(&mut ok).unwrap();
        assert_eq!(
            (
                ok[0].name.as_str(),
                ok[0].mime.as_str(),
                ok[1].mime.as_str()
            ),
            ("a.png", "image/png", "image/png")
        );
        let mut big = PNG.to_vec();
        big.resize(MAX_ATTACHMENT_BYTES + 1, 0);
        assert!(matches!(
            validate_prompt_attachments(&mut [img("big", "image/png", &big)]),
            Err(AttachmentError::TooLarge { .. })
        ));
        let mut half = PNG.to_vec();
        half.resize(MAX_ATTACHMENT_BYTES, 0);
        assert!(matches!(
            validate_prompt_attachments(&mut [
                img("1", "", &half),
                img("2", "", &half),
                img("3", "", PNG)
            ]),
            Err(AttachmentError::TurnTooLarge { .. })
        ));
        assert!(matches!(
            validate_prompt_attachments(&mut [img("x", "image/jpeg", PNG)]),
            Err(AttachmentError::TypeMismatch { .. })
        ));
        assert!(matches!(
            validate_prompt_attachments(&mut [img("x", "application/pdf", PNG)]),
            Err(AttachmentError::UnsupportedType { .. })
        ));
        let (part, mut a, hash) = (
            PartId::new(),
            img("a.png", "image/png", PNG),
            blob_hash(PNG),
        );
        a.path = Some("/tmp/a.png".into());
        let entry = file_entry(part, &a, &hash);
        assert!(!entry.to_string().contains("base64"));
        assert_eq!(
            recorded_attachments(&[entry, json!({"mime": "text/plain"})]),
            vec![RecordedAttachment {
                part: part.to_string(),
                name: "a.png".into(),
                mime: "image/png".into(),
                size: PNG.len() as u64,
                blob: hash,
                path: Some("/tmp/a.png".into())
            }]
        );
    }
}
