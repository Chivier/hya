//! Borrowed, strictly validated binary messages for goal evaluation revision 2.
//! The bus supplies message boundaries. Each final string takes all remaining bytes.

use std::fmt;

/// Exact revision within the shared evaluation major version.
pub const REVISION: u32 = 2;
/// SHA-256 of v2.json including its final newline.
pub const SCHEMA_SHA256: [u8; 32] = [
    72, 238, 98, 171, 160, 202, 190, 1, 201, 197, 222, 142, 42, 187, 184, 37, 18, 41, 66, 196, 3,
    219, 58, 139, 5, 195, 38, 251, 214, 191, 186, 178,
];
/// Encoded bytes allowed per request or response, including its header.
pub const MAX_PAYLOAD: usize = 24 * 1024;

/// Contract violations callers can map to transport-specific errors.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    /// The full message exceeds the contract limit.
    TooLarge,
    /// The header, length, boolean or UTF-8 is malformed.
    Invalid,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::TooLarge => "goal evaluation message exceeds 24 KiB",
            Self::Invalid => "malformed binary goal evaluation message",
        })
    }
}

impl std::error::Error for Error {}

fn check_size(len: usize) -> Result<(), Error> {
    if len > MAX_PAYLOAD {
        return Err(Error::TooLarge);
    }
    Ok(())
}

fn text(bytes: &[u8]) -> Result<&str, Error> {
    std::str::from_utf8(bytes).map_err(|_| Error::Invalid)
}

/// One condition and its complete transcript.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Request<'a> {
    /// The condition to judge.
    pub condition: &'a str,
    /// The complete transcript provided by Goal.
    pub transcript: &'a str,
}

impl<'a> Request<'a> {
    /// Encode both strings without escaping or truncating either field.
    pub fn encode(&self) -> Result<Vec<u8>, Error> {
        let len = self
            .condition
            .len()
            .saturating_add(self.transcript.len())
            .saturating_add(4);
        check_size(len)?;
        let mut out = Vec::with_capacity(len);
        out.extend_from_slice(&(self.condition.len() as u32).to_le_bytes());
        out.extend_from_slice(self.condition.as_bytes());
        out.extend_from_slice(self.transcript.as_bytes());
        Ok(out)
    }

    /// Validate the length and both string boundaries, borrowing the input.
    pub fn decode(bytes: &'a [u8]) -> Result<Self, Error> {
        check_size(bytes.len())?;
        let (length, body) = bytes.split_first_chunk::<4>().ok_or(Error::Invalid)?;
        let (condition, transcript) = body
            .split_at_checked(u32::from_le_bytes(*length) as usize)
            .ok_or(Error::Invalid)?;
        Ok(Self {
            condition: text(condition)?,
            transcript: text(transcript)?,
        })
    }
}

/// One independent decision and its optional explanation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Verdict<'a> {
    /// Whether the condition was satisfied.
    pub met: bool,
    /// An empty string indicates no explanation.
    pub reason: &'a str,
}

impl<'a> Verdict<'a> {
    /// Encode the decision as a single byte followed by the reason.
    pub fn encode(&self) -> Result<Vec<u8>, Error> {
        let len = self.reason.len().saturating_add(1);
        check_size(len)?;
        let mut out = Vec::with_capacity(len);
        out.push(u8::from(self.met));
        out.extend_from_slice(self.reason.as_bytes());
        Ok(out)
    }

    /// Validate the decision and borrow its explanation from the message.
    pub fn decode(bytes: &'a [u8]) -> Result<Self, Error> {
        check_size(bytes.len())?;
        let (&flag, reason) = bytes.split_first().ok_or(Error::Invalid)?;
        let met = match flag {
            0 => false,
            1 => true,
            _ => return Err(Error::Invalid),
        };
        Ok(Self {
            met,
            reason: text(reason)?,
        })
    }
}

#[cfg(test)]
mod tests;
