//! Shared HTTP primitives for catalog, streaming and host-codec clients.
use super::{ProviderError, RequestHeader};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use std::sync::{Arc, OnceLock};

pub(crate) fn shared_tls() -> Result<&'static rustls::ClientConfig, String> {
    static TLS: OnceLock<Result<rustls::ClientConfig, String>> = OnceLock::new();
    TLS.get_or_init(|| {
        let (native, mut roots) = (
            rustls_native_certs::load_native_certs(),
            rustls::RootCertStore::empty(),
        );
        let (valid, invalid) = roots.add_parsable_certificates(native.certs);
        if valid == 0 && invalid > 0 {
            return Err(format!(
                "zero valid certificates found in native root store: {:?}",
                native.errors
            ));
        }
        let p = rustls::crypto::CryptoProvider::get_default()
            .cloned()
            .unwrap_or_else(|| Arc::new(rustls::crypto::ring::default_provider()));
        let mut tls = rustls::ClientConfig::builder_with_provider(p)
            .with_protocol_versions(rustls::ALL_VERSIONS)
            .map_err(|e| e.to_string())?
            .with_root_certificates(roots)
            .with_no_client_auth();
        tls.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
        Ok(tls)
    })
    .as_ref()
    .map_err(Clone::clone)
}

pub fn insert_headers(
    headers: &mut HeaderMap,
    extra: Vec<RequestHeader>,
) -> Result<(), ProviderError> {
    for h in extra {
        headers.insert(
            HeaderName::from_bytes(h.name.as_bytes())
                .map_err(|_| ProviderError::Http("invalid auth header name".into()))?,
            header_value(&h.value, h.sensitive, "invalid auth header value")?,
        );
    }
    Ok(())
}

pub(super) fn header_value(
    value: &str,
    sensitive: bool,
    error: &str,
) -> Result<HeaderValue, ProviderError> {
    let mut h = HeaderValue::from_str(value).map_err(|_| ProviderError::Http(error.to_owned()))?;
    h.set_sensitive(sensitive);
    Ok(h)
}
