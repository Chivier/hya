//! SSRF IP/DNS validation and transport error scrubbing for `hya/network`.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use hya_bus::ToolError;
use reqwest::Url;
use tokio_util::sync::CancellationToken;

/// Controls whether private/loopback/link-local targets are permitted.
#[derive(Clone, Debug, Default)]
pub(crate) enum SsrfPolicy {
    /// Production default: block loopback, link-local/IMDS, and RFC 1918 / ULA IPs.
    #[default]
    FailClosed,
    /// Explicit opt-in (`webfetch.allow_private_networks: true`).
    AllowPrivate,
    /// Test-only: allow specific loopback ports while keeping all other private IPs blocked.
    #[cfg(test)]
    AllowLoopbackPorts(Vec<u16>),
}

impl SsrfPolicy {
    #[allow(unused_variables)]
    fn allows_url(&self, url: &Url) -> bool {
        match self {
            Self::FailClosed => false,
            Self::AllowPrivate => true,
            #[cfg(test)]
            Self::AllowLoopbackPorts(ports) => {
                let is_loopback_host = match parse_host(url) {
                    Some(ParsedHost::Ip(ip)) => ip.is_loopback(),
                    Some(ParsedHost::Domain(domain)) => domain.eq_ignore_ascii_case("localhost"),
                    None => false,
                };
                is_loopback_host
                    && url
                        .port_or_known_default()
                        .is_some_and(|port| ports.contains(&port))
            }
        }
    }
}

enum ParsedHost<'a> {
    Ip(IpAddr),
    Domain(&'a str),
}

fn parse_host(url: &Url) -> Option<ParsedHost<'_>> {
    let host = url.host_str()?;
    if let Ok(v4) = host.parse::<Ipv4Addr>() {
        return Some(ParsedHost::Ip(IpAddr::V4(v4)));
    }
    let bracketed = host
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
        .unwrap_or(host);
    if let Ok(v6) = bracketed.parse::<Ipv6Addr>() {
        return Some(ParsedHost::Ip(IpAddr::V6(v6)));
    }
    Some(ParsedHost::Domain(host))
}

/// Returns `true` when `ip` is a loopback, link-local/IMDS, private RFC 1918 / ULA,
/// unspecified, multicast, CGNAT, or otherwise non-public address.
#[must_use]
pub(crate) fn is_blocked_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_blocked_v4(v4),
        IpAddr::V6(v6) => is_blocked_v6(v6),
    }
}

fn is_blocked_v4(ip: Ipv4Addr) -> bool {
    let octets = ip.octets();
    ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_unspecified()
        || ip.is_broadcast()
        || ip.is_multicast()
        // 0.0.0.0/8 ("this network")
        || octets[0] == 0
        // 100.64.0.0/10 (RFC 6598 shared / CGNAT)
        || (octets[0] == 100 && (octets[1] & 0b1100_0000) == 64)
        // 240.0.0.0/4 (reserved)
        || octets[0] >= 240
}

fn is_blocked_v6(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_blocked_v4(v4);
    }
    if let Some(v4) = ip.to_ipv4()
        && !ip.is_unspecified()
        && !ip.is_loopback()
    {
        return is_blocked_v4(v4);
    }
    let seg0 = ip.segments()[0];
    ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_multicast()
        // fe80::/10 link-local unicast
        || (seg0 & 0xffc0) == 0xfe80
        // fc00::/7 Unique Local Address (ULA)
        || (seg0 & 0xfe00) == 0xfc00
        // fec0::/10 deprecated site-local
        || (seg0 & 0xffc0) == 0xfec0
}

fn is_blocked_hostname(domain: &str) -> bool {
    let lower = domain.trim_end_matches('.').to_ascii_lowercase();
    lower == "localhost"
        || lower.ends_with(".localhost")
        || lower == "metadata.google.internal"
        || lower == "metadata.goog"
}

/// Validate `url` against `policy`, resolving DNS hostnames and checking every
/// resolved IP address. Returns `Some((domain, addrs))` when a domain was resolved
/// and validated so the HTTP client can pin those exact addresses (preventing DNS
/// rebinding).
pub(crate) async fn resolve_and_validate(
    url: &Url,
    policy: &SsrfPolicy,
    cancel: &CancellationToken,
    timeout: Duration,
) -> Result<Option<(String, Vec<SocketAddr>)>, ToolError> {
    if cancel.is_cancelled() {
        return Err(ToolError::Cancelled);
    }
    if !matches!(url.scheme(), "http" | "https") {
        return Err(ToolError::Input(
            "url must start with http:// or https://".to_string(),
        ));
    }
    if policy.allows_url(url) {
        return Ok(None);
    }
    let Some(host) = parse_host(url) else {
        return Err(ToolError::Input("url must include a host".to_string()));
    };
    let port = url.port_or_known_default().unwrap_or(80);
    match host {
        ParsedHost::Ip(ip) => {
            if is_blocked_ip(ip) {
                return Err(ToolError::Other(
                    "webfetch blocked: target IP is loopback, link-local, or private".to_string(),
                ));
            }
            Ok(None)
        }
        ParsedHost::Domain(domain) => {
            if is_blocked_hostname(domain) {
                return Err(ToolError::Other(
                    "webfetch blocked: loopback and metadata hostnames are disallowed".to_string(),
                ));
            }
            let lookup = tokio::time::timeout(timeout, tokio::net::lookup_host((domain, port)));
            let addrs: Vec<SocketAddr> = tokio::select! {
                biased;
                () = cancel.cancelled() => return Err(ToolError::Cancelled),
                result = lookup => {
                    let iter = result
                        .map_err(|_| ToolError::Other("webfetch DNS lookup timed out".to_string()))?
                        .map_err(|error| ToolError::Other(format!("webfetch DNS lookup failed: {error}")))?;
                    iter.collect()
                }
            };
            if addrs.is_empty() {
                return Err(ToolError::Other(
                    "webfetch DNS lookup returned no addresses".to_string(),
                ));
            }
            for addr in &addrs {
                if is_blocked_ip(addr.ip()) {
                    return Err(ToolError::Other(
                        "webfetch blocked: hostname resolves to a loopback, link-local, or private IP"
                            .to_string(),
                    ));
                }
            }
            Ok(Some((domain.to_string(), addrs)))
        }
    }
}

/// Scrub URLs, query strings, and explicit secret values from transport errors
/// before returning them into transcripts.
pub(crate) fn sanitize_transport_error(
    tool: &str,
    error: reqwest::Error,
    secrets: &[&str],
) -> ToolError {
    let scrubbed = error.without_url().to_string();
    let mut message = strip_query_strings(&scrubbed);
    for secret in secrets {
        if !secret.is_empty() {
            message = message.replace(secret, "[REDACTED]");
        }
    }
    ToolError::Other(format!("{tool} transport error: {message}"))
}

fn strip_query_strings(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(idx) = rest.find("://") {
        let end_of_scheme = idx + 3;
        out.push_str(&rest[..end_of_scheme]);
        rest = &rest[end_of_scheme..];
        let token_end = rest
            .find(|ch: char| ch.is_whitespace() || matches!(ch, ')' | ']' | '"' | '\'' | ','))
            .unwrap_or(rest.len());
        let token = &rest[..token_end];
        if let Some(q_pos) = token.find('?') {
            out.push_str(&token[..q_pos]);
            out.push_str("?[REDACTED]");
        } else {
            out.push_str(token);
        }
        rest = &rest[token_end..];
    }
    out.push_str(rest);
    out
}

/// Comparable origin tuple `(scheme, host, effective_port)` for redirect checks.
pub(crate) fn origin_key(url: &Url) -> (String, String, u16) {
    (
        url.scheme().to_ascii_lowercase(),
        url.host_str().unwrap_or_default().to_ascii_lowercase(),
        url.port_or_known_default().unwrap_or(0),
    )
}
