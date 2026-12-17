//! Per-provider HTTP proxy (`proxy` in `models.toml`).
//!
//! reqwest is built without its `socks` feature, so only `http://` and
//! `https://` proxies work. A proxy URL may carry credentials; every function
//! here keeps them out of the strings it returns for display.

/// Checks that `raw` is an `http://` or `https://` proxy URL with a host.
///
/// The error never contains the URL, because the URL may hold credentials.
///
/// * `raw` - the configured proxy URL.
pub fn validate_proxy_url(raw: &str) -> Result<(), String> {
    let u = url::Url::parse(raw.trim()).map_err(|e| format!("invalid proxy URL: {e}"))?;
    if !matches!(u.scheme(), "http" | "https") || u.host_str().is_none() {
        return Err("invalid proxy URL: use http:// or https:// with a host".into());
    }
    Ok(())
}

/// Returns `raw` with any credentials replaced by `***`, safe to log or send
/// to a client.
///
/// * `raw` - the configured proxy URL.
#[must_use]
pub fn redact_proxy_url(raw: &str) -> String {
    let raw = raw.trim();
    let Ok(mut u) = url::Url::parse(raw) else {
        return "<invalid proxy URL>".into();
    };
    if u.username().is_empty() && u.password().is_none() {
        return raw.into();
    }
    // Both setters only fail for URLs that cannot carry userinfo, which an
    // http(s) URL with a host can; the fallback hides the whole URL anyway.
    if u.set_username("***").is_err() || u.set_password(None).is_err() {
        return "<proxy URL>".into();
    }
    u.into()
}

/// Routes every request of `builder` through `proxy`, ahead of the
/// `HTTPS_PROXY` / `HTTP_PROXY` environment, and leaves the builder alone
/// when `proxy` is `None`.
///
/// * `builder` - the client under construction.
/// * `proxy` - the provider's configured proxy URL.
pub fn apply_proxy(
    builder: reqwest::ClientBuilder,
    proxy: Option<&str>,
) -> Result<reqwest::ClientBuilder, String> {
    let Some(raw) = proxy else {
        return Ok(builder);
    };
    validate_proxy_url(raw)?;
    // `Proxy::all` ignores `NO_PROXY`: the person named this proxy for the
    // provider on purpose.
    let p = reqwest::Proxy::all(raw.trim()).map_err(|e| format!("invalid proxy URL: {e}"))?;
    Ok(builder.proxy(p))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    #[test]
    fn accepts_http_and_https_only() {
        for ok in [
            "http://127.0.0.1:7890",
            "https://proxy.example:443",
            "http://u:p@h:1",
        ] {
            assert!(validate_proxy_url(ok).is_ok(), "{}", redact_proxy_url(ok));
        }
        for bad in [
            "socks5://127.0.0.1:1080",
            "ftp://h",
            "127.0.0.1:7890",
            "http://",
            "",
        ] {
            assert!(validate_proxy_url(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn redaction_hides_credentials() {
        let r = redact_proxy_url("http://alice:s3cret@proxy:8080");
        assert!(!r.contains("alice") && !r.contains("s3cret"), "{r}");
        assert!(r.contains("proxy:8080"), "{r}");
        assert_eq!(redact_proxy_url("http://proxy:8080"), "http://proxy:8080");
        let e = validate_proxy_url("socks5://alice:s3cret@proxy:1080").unwrap_err();
        assert!(!e.contains("s3cret"), "{e}");
    }
}
