use crate::provider::ProviderError;
use base64::Engine as _;
use std::borrow::Cow;

pub const IMAGE_MIMES: &[&str] = &["image/png", "image/jpeg", "image/gif", "image/webp"];

pub enum ImageData<'a> {
    Url(&'a str),
    Base64 {
        mime: &'static str,
        payload: &'a str,
    },
}

pub fn image_url<'a>(media_type: &str, data: &'a str) -> Result<Cow<'a, str>, ProviderError> {
    match image_data(media_type, data)? {
        ImageData::Url(u) => Ok(Cow::Borrowed(u)),
        ImageData::Base64 { .. } if data.starts_with("data:") => Ok(Cow::Borrowed(data)),
        ImageData::Base64 { mime, payload } => {
            Ok(Cow::Owned(format!("data:{mime};base64,{payload}")))
        }
    }
}

#[must_use]
pub fn base64_decoded_size(data: &str) -> Option<usize> {
    let (mut chunks, mut scratch, mut size) =
        (data.as_bytes().chunks(1_024).peekable(), [0_u8; 768], 0);
    while let Some(c) = chunks.next() {
        let n = base64::engine::general_purpose::STANDARD
            .decode_slice(c, &mut scratch)
            .ok()?;
        if chunks.peek().is_some() && n != 768 {
            return None;
        }
        size += n;
    }
    Some(size)
}

pub fn image_data<'a>(media_type: &str, data: &'a str) -> Result<ImageData<'a>, ProviderError> {
    let err = ProviderError::Incompatible;
    let mime = IMAGE_MIMES
        .iter()
        .copied()
        .find(|m| m.eq_ignore_ascii_case(media_type))
        .ok_or_else(|| err(format!("provider does not support media type {media_type}")))?;
    let payload = if let Some(rest) = data.strip_prefix("data:") {
        let (hdr, p) = rest
            .split_once(',')
            .ok_or_else(|| err("image data URL must contain a payload".into()))?;
        let mut it = hdr.split(';');
        if !it.next().unwrap_or_default().eq_ignore_ascii_case(mime)
            || !it.any(|x| x.eq_ignore_ascii_case("base64"))
        {
            return Err(err(format!(
                "image data URL type does not match media type {media_type}"
            )));
        }
        p
    } else if data.starts_with("https://") || data.starts_with("http://") {
        return Ok(ImageData::Url(data));
    } else if data.contains("://") {
        return Err(err(
            "image media must be a data URL, HTTP URL, or base64 payload".into(),
        ));
    } else {
        data
    };
    base64_decoded_size(payload)
        .ok_or_else(|| err("image media must contain valid base64".into()))?;
    Ok(ImageData::Base64 { mime, payload })
}
