//! Default session titles.

/// Whether `title` is a default fallback title (`Untitled Session_YYYY-MM-DD-HH-MM`).
#[must_use]
pub fn is_default_or_fallback_title(title: &str) -> bool {
    let Some(ts) = title.strip_prefix("Untitled Session_") else {
        return false;
    };
    ts.len() == 16
        && ts.bytes().enumerate().all(|(i, b)| match i {
            4 | 7 | 10 | 13 => b == b'-',
            _ => b.is_ascii_digit(),
        })
}
