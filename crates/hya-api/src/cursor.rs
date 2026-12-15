//! Opaque pagination cursors for list operations.
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};

/// Encode a list offset into an opaque cursor string.
#[must_use]
pub fn encode_offset(offset: u64) -> String {
    URL_SAFE_NO_PAD.encode(offset.to_le_bytes())
}
/// Decode an opaque cursor into a list offset (`""` -> `0`).
pub fn decode_offset(cursor: &str) -> Result<u64, InvalidCursor> {
    if cursor.is_empty() {
        return Ok(0);
    }
    let b = URL_SAFE_NO_PAD
        .decode(cursor)
        .ok()
        .and_then(|v| v.try_into().ok());
    b.map(u64::from_le_bytes)
        .ok_or_else(|| InvalidCursor(cursor.into()))
}
/// A cursor string that is not a valid cursor.
#[derive(Debug, thiserror::Error)]
#[error("invalid pagination cursor: {0}")]
pub struct InvalidCursor(String);

/// Select an ordered page with the v2 defaults and maximum page size.
pub fn paginate<T>(
    rows: Vec<T>,
    page: &Option<crate::v2::PageRequest>,
) -> Result<(Vec<T>, crate::v2::PageInfo), InvalidCursor> {
    let off = decode_offset(page.as_ref().map_or("", |p| p.cursor.as_str()))?;
    let lim = page.as_ref().map_or(50, |p| {
        if p.limit == 0 {
            50
        } else {
            p.limit.min(500) as usize
        }
    });
    let total = rows.len();
    let off = usize::try_from(off).unwrap_or(usize::MAX).min(total);
    let out: Vec<_> = rows.into_iter().skip(off).take(lim).collect();
    let next = off + out.len();
    let has_more = next < total;
    let next_cursor = if has_more {
        encode_offset(next as u64)
    } else {
        String::new()
    };
    Ok((
        out,
        crate::v2::PageInfo {
            next_cursor,
            has_more,
        },
    ))
}
