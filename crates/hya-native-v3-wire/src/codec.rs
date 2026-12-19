//! Conversions between the domain model and the generated v3 transport.

mod values;

pub use values::views::{decode_agent, decode_projection};
pub use values::*;

/// Validate borrowed text crossing the native boundary. Large ASCII strings
/// can use the standard library's vectorized check before decoding.
#[inline]
pub fn utf8(bytes: &[u8]) -> Result<&str, std::str::Utf8Error> {
    if bytes.len() >= 256 && bytes.is_ascii() {
        // SAFETY: every byte is ASCII and the immutable borrow is unchanged.
        Ok(unsafe { std::str::from_utf8_unchecked(bytes) })
    } else {
        std::str::from_utf8(bytes)
    }
}

/// True when a UTF-8 JSON string needs no escaping between its quotes.
#[inline]
pub fn plain_json_string(text: &str) -> bool {
    // A reduction lets LLVM check whole vectors without branching per byte.
    text.as_bytes().iter().fold(0u8, |flags, &b| {
        flags | u8::from((b < 0x20) | (b == b'"') | (b == b'\\'))
    }) == 0
}
