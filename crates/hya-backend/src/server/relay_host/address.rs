//! Relay URL normalization and configuration errors.
use crate::relay_net::link::RelayAddress;
pub(crate) fn parse_proxy_url(url: &str) -> Result<RelayAddress, RelayHostError> {
    let (url, shown) = (url.trim(), crate::relay_net::link::redact_input(url.trim()));
    let norm = url
        .strip_prefix("hya+insecure://")
        .map(|r| format!("http://{r}"))
        .or_else(|| url.strip_prefix("hya://").map(|r| format!("https://{r}")))
        .unwrap_or_else(|| url.to_owned());
    RelayAddress::parse_proxy_url(&norm).map_err(|e| {
        RelayHostError::InvalidArgument(format!(
            "invalid relay URL `{shown}` ({e}); expected https://host[:port][/prefix] or http://…"
        ))
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RelayHostError {
    InvalidArgument(String),
    FailedPrecondition(String),
    Identity(String),
    Stopping,
}
impl std::fmt::Display for RelayHostError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidArgument(m) | Self::FailedPrecondition(m) => f.write_str(m),
            Self::Identity(m) => write!(f, "relay identity: {m}"),
            Self::Stopping => f.write_str("the server is shutting down"),
        }
    }
}
impl std::error::Error for RelayHostError {}
