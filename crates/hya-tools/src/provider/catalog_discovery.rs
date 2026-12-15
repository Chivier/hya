use crate::provider::{ModelCost, Protocol, RequestHeader, RequestPurpose, RouteCredential};
use futures::StreamExt as _;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde_json::{Map, Value};
use std::{
    collections::{BTreeMap, HashSet},
    future::Future,
    sync::{Arc, OnceLock},
    time::Duration,
};
use thiserror::Error;

pub(crate) const MAX_BODY_BYTES: usize = 1024 * 1024;
pub const NAME_KEYS: &[&str] = &["display_name", "displayName", "name"];
pub const LABEL_KEYS: &[&str] = &["display_name", "displayName"];
pub type RowReasoning = fn(&Map<String, Value>) -> (Option<String>, Vec<String>);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AuthPresence {
    Credentialed,
    Unauthenticated,
}

pub struct CatalogDiscoveryRequest {
    pub provider_id: String,
    pub protocol: Arc<dyn Protocol>,
    pub base_url: String,
    pub credential: Option<RouteCredential>,
    headers: BTreeMap<String, String>,
    proxy: Option<String>,
}
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DiscoveredModel {
    pub id: String,
    pub reasoning_default: Option<String>,
    pub reasoning_variants: Vec<String>,
    pub display_name: Option<String>,
    pub context_limit: Option<u32>,
    pub output_limit: Option<u32>,
    pub tools: Option<bool>,
    pub image_input: Option<bool>,
    pub cost: Option<ModelCost>,
}
pub struct RowShape {
    pub arrays: &'static [&'static str],
    pub ids: &'static [&'static str],
    pub names: &'static [&'static str],
    pub string_rows: bool,
    pub reasoning: RowReasoning,
}

impl CatalogDiscoveryRequest {
    #[must_use]
    pub fn new(
        provider_id: impl Into<String>,
        protocol: Arc<dyn Protocol>,
        base_url: impl Into<String>,
        credential: Option<RouteCredential>,
    ) -> Self {
        Self {
            provider_id: provider_id.into(),
            protocol,
            base_url: base_url.into(),
            credential: credential.filter(|c| !c.token().is_empty()),
            headers: BTreeMap::new(),
            proxy: None,
        }
    }
    #[must_use]
    pub fn with_headers(mut self, headers: BTreeMap<String, String>) -> Self {
        self.headers = headers;
        self
    }
    /// Sends the catalog request through this `http(s)://` proxy instead
    /// of the environment's.
    #[must_use]
    pub fn with_proxy(mut self, proxy: Option<String>) -> Self {
        self.proxy = proxy;
        self
    }
}
impl RowShape {
    pub const DATA: Self = Self {
        arrays: &["data"],
        ids: &["id"],
        names: NAME_KEYS,
        string_rows: false,
        reasoning: |_| (None, Vec::new()),
    };
}

#[derive(Clone, Debug, Eq, PartialEq, Error)]
pub enum CatalogFailure {
    #[error("invalid provider URL")]
    InvalidUrl,
    #[error("unsafe provider URL")]
    UnsafeUrl,
    #[error("provider catalog redirected")]
    Redirect,
    #[error("provider catalog transport failed")]
    Transport,
    #[error("provider catalog timed out")]
    Timeout,
    #[error("provider catalog returned HTTP {status}")]
    HttpStatus { status: u16 },
    #[error("provider catalog response too large")]
    BodyTooLarge,
    #[error("provider catalog response was not valid JSON")]
    Decode,
    #[error("provider catalog response schema was incompatible")]
    Schema,
    #[error("provider catalog pagination exceeded bounds")]
    PaginationLimit,
}

pub enum ProviderDiscoveryOutcome {
    Discovered {
        models: Vec<DiscoveredModel>,
        auth: AuthPresence,
    },
    Empty {
        auth: AuthPresence,
    },
    AuthRequired,
    AuthRejected,
    Failed {
        error: CatalogFailure,
    },
    Unsupported {
        kind: String,
    },
}

fn first_limit(obj: &Map<String, Value>, keys: &[&str]) -> Option<u32> {
    keys.iter().find_map(|k| {
        match k.split_once('.') {
            Some((a, b)) => obj.get(a)?.get(b)?,
            None => obj.get(*k)?,
        }
        .as_u64()
        .and_then(|n| u32::try_from(n).ok())
        .filter(|n| *n > 0)
    })
}

#[must_use]
pub fn row_metadata(
    obj: &Map<String, Value>,
    name_keys: &[&str],
) -> (Option<String>, Option<u32>, Option<u32>) {
    (
        name_keys.iter().find_map(|k| {
            obj.get(*k)?
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty() && !s.chars().any(char::is_control))
                .map(str::to_string)
        }),
        first_limit(
            obj,
            &[
                "context_length",
                "context_window",
                "max_context_length",
                "inputTokenLimit",
                "input_token_limit",
            ],
        ),
        first_limit(
            obj,
            &[
                "max_output_tokens",
                "max_completion_tokens",
                "top_provider.max_completion_tokens",
                "outputTokenLimit",
                "output_token_limit",
            ],
        ),
    )
}

pub fn parse_rows(
    payload: &Value,
    shape: &RowShape,
) -> Result<Vec<DiscoveredModel>, CatalogFailure> {
    let arr = payload
        .as_object()
        .and_then(|o| shape.arrays.iter().find_map(|k| o.get(*k)))
        .and_then(Value::as_array)
        .ok_or(CatalogFailure::Schema)?;
    let mut models = Vec::new();
    for row in arr {
        if shape.string_rows
            && let Some(id) = row.as_str()
        {
            models.push(DiscoveredModel {
                id: id.into(),
                ..DiscoveredModel::default()
            });
            continue;
        }
        let obj = row.as_object().ok_or(CatalogFailure::Schema)?;
        let id = shape
            .ids
            .iter()
            .find_map(|k| obj.get(*k))
            .and_then(Value::as_str)
            .ok_or(CatalogFailure::Schema)?;
        let (reasoning_default, reasoning_variants) = (shape.reasoning)(obj);
        let (display_name, context_limit, output_limit) = row_metadata(obj, shape.names);
        let tools = obj
            .get("tools")
            .and_then(Value::as_bool)
            .or_else(|| obj.get("tool_call").and_then(Value::as_bool))
            .or_else(|| {
                obj.get("supported_parameters")?
                    .as_array()
                    .map(|a| a.iter().any(|k| k.as_str() == Some("tools")))
            });
        let image_input = obj.get("image_input").and_then(Value::as_bool).or_else(|| {
            obj.get("architecture")?
                .get("input_modalities")?
                .as_array()
                .map(|a| a.iter().any(|k| k.as_str() == Some("image")))
        });
        let cost = obj
            .get("cost")
            .and_then(|c| serde_json::from_value::<ModelCost>(c.clone()).ok())
            .map(|c| ModelCost::checked(c.input, c.output, c.cache_read, c.cache_write))
            .unwrap_or_else(|| {
                let p = obj.get("pricing")?;
                let pm = |k| {
                    p.get(k)?
                        .as_str()?
                        .parse::<f64>()
                        .ok()
                        .map(|v| v * 1_000_000.0)
                };
                ModelCost::checked(
                    pm("prompt")?,
                    pm("completion")?,
                    pm("input_cache_read"),
                    pm("input_cache_write"),
                )
            });
        models.push(DiscoveredModel {
            id: id.into(),
            reasoning_default,
            reasoning_variants,
            display_name: display_name.filter(|n| n.trim() != id.trim()),
            context_limit,
            output_limit,
            tools,
            image_input,
            cost,
        });
    }
    Ok(models)
}

pub fn parse_catalog_payload(
    p: &dyn Protocol,
    payload: &Value,
) -> Result<Vec<DiscoveredModel>, CatalogFailure> {
    p.parse_models(payload).map(normalize_models)
}

pub(crate) fn normalize_models(models: Vec<DiscoveredModel>) -> Vec<DiscoveredModel> {
    let mut seen = HashSet::new();
    models
        .into_iter()
        .filter_map(|mut m| {
            let t = m.id.trim().to_string();
            (!t.is_empty() && !t.chars().any(char::is_control) && seen.insert(t.clone())).then(
                || {
                    m.id = t;
                    m
                },
            )
        })
        .collect()
}

/// The client for catalog requests to `url`: a shared one, or a fresh one
/// when `proxy` routes the request through a provider's own proxy.
///
/// * `url` - the endpoint, which picks the TLS roots.
/// * `proxy` - the provider's `proxy` URL.
pub(crate) fn discovery_client(
    url: &str,
    proxy: Option<&str>,
) -> Result<reqwest::Client, CatalogFailure> {
    static HTTP: OnceLock<Result<reqwest::Client, ()>> = OnceLock::new();
    static HTTPS: OnceLock<Result<reqwest::Client, ()>> = OnceLock::new();
    let build = |tls: rustls::ClientConfig, proxy: Option<&str>| {
        let b = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(3))
            .timeout(Duration::from_secs(8))
            .use_preconfigured_tls(tls);
        crate::provider::apply_proxy(b, proxy)
            .map_err(|_| ())?
            .build()
            .map_err(|_| ())
    };
    let plain_tls = || {
        let p = rustls::crypto::CryptoProvider::get_default()
            .cloned()
            .unwrap_or_else(|| Arc::new(rustls::crypto::ring::default_provider()));
        rustls::ClientConfig::builder_with_provider(p)
            .with_protocol_versions(rustls::ALL_VERSIONS)
            .map_err(|_| ())
            .map(|b| {
                b.with_root_certificates(rustls::RootCertStore::empty())
                    .with_no_client_auth()
            })
    };
    let plain = url.starts_with("http://");
    let tls = || crate::provider::http::shared_tls().cloned().map_err(|_| ());
    if proxy.is_some() {
        // The proxy itself may require TLS even for an HTTP endpoint.
        return tls()
            .and_then(|t| build(t, proxy))
            .map_err(|()| CatalogFailure::Transport);
    }
    let slot = if plain {
        HTTP.get_or_init(|| build(plain_tls()?, None))
    } else {
        HTTPS.get_or_init(|| build(tls()?, None))
    };
    slot.clone().map_err(|()| CatalogFailure::Transport)
}

pub fn models_resource_url(
    base: &str,
    strip_suffix: Option<&str>,
) -> Result<url::Url, CatalogFailure> {
    let mut url = url::Url::parse(base).map_err(|_| CatalogFailure::InvalidUrl)?;
    let mut path = url.path().trim_end_matches('/').to_string();
    if let Some(s) = strip_suffix
        && path.ends_with(s)
    {
        path.truncate(path.len() - s.len());
    }
    if !path.ends_with("/models") {
        url.set_path(&if path.is_empty() {
            "/models".into()
        } else {
            format!("{path}/models")
        });
    }
    url.set_query(None);
    url.set_fragment(None);
    Ok(url)
}

pub fn append_query(url: &str, key: &str, value: &str) -> Result<String, CatalogFailure> {
    let mut url = url::Url::parse(url).map_err(|_| CatalogFailure::InvalidUrl)?;
    url.query_pairs_mut().append_pair(key, value);
    Ok(url.into())
}

fn checked_url(url: &str) -> Result<url::Url, CatalogFailure> {
    let url = url::Url::parse(url).map_err(|_| CatalogFailure::InvalidUrl)?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        return Err(CatalogFailure::InvalidUrl);
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(CatalogFailure::UnsafeUrl);
    }
    Ok(url)
}

pub(crate) async fn read_bounded<E>(
    resp: reqwest::Response,
    on_err: impl Fn(reqwest::Error) -> E,
    on_big: impl Fn() -> E,
) -> Result<Vec<u8>, E> {
    let (mut body, mut stream) = (Vec::new(), resp.bytes_stream());
    while let Some(c) = stream.next().await {
        let c = c.map_err(&on_err)?;
        if body.len().saturating_add(c.len()) > MAX_BODY_BYTES {
            return Err(on_big());
        }
        body.extend_from_slice(&c);
    }
    Ok(body)
}

pub(crate) async fn fetch_page(
    client: &reqwest::Client,
    url: url::Url,
    headers: &HeaderMap,
) -> Result<Vec<u8>, CatalogFailure> {
    let map_err = |e: reqwest::Error| {
        if e.is_timeout() {
            CatalogFailure::Timeout
        } else {
            CatalogFailure::Transport
        }
    };
    let resp = client
        .get(url)
        .headers(headers.clone())
        .send()
        .await
        .map_err(map_err)?;
    if resp.status().is_redirection() {
        return Err(CatalogFailure::Redirect);
    }
    if !resp.status().is_success() {
        return Err(CatalogFailure::HttpStatus {
            status: resp.status().as_u16(),
        });
    }
    if resp
        .content_length()
        .is_some_and(|n| n > MAX_BODY_BYTES as u64)
    {
        return Err(CatalogFailure::BodyTooLarge);
    }
    read_bounded(resp, map_err, || CatalogFailure::BodyTooLarge).await
}

pub(crate) async fn run_paginated<S, F, Fut>(
    auth: AuthPresence,
    mut state: S,
    mut step: F,
) -> ProviderDiscoveryOutcome
where
    F: FnMut(S, Option<String>) -> Fut,
    Fut: Future<Output = Result<(S, Vec<DiscoveredModel>, Option<String>), CatalogFailure>>,
{
    let res = async {
        let (mut models, mut cursor, mut cursors) = (Vec::new(), None, HashSet::new());
        for page in 0..8 {
            let (next_state, batch, next) = step(state, cursor.take()).await?;
            state = next_state;
            models.extend(batch);
            models = normalize_models(models);
            if models.len() > 2_000 {
                return Err(CatalogFailure::PaginationLimit);
            }
            let Some(next) = next else { return Ok(models) };
            if page + 1 == 8 || !cursors.insert(next.clone()) {
                return Err(CatalogFailure::PaginationLimit);
            }
            cursor = Some(next);
        }
        Err(CatalogFailure::PaginationLimit)
    }
    .await;
    match res {
        Ok(m) if m.is_empty() => ProviderDiscoveryOutcome::Empty { auth },
        Ok(models) => ProviderDiscoveryOutcome::Discovered { models, auth },
        Err(CatalogFailure::HttpStatus { status: 401 | 403 }) => {
            if auth == AuthPresence::Credentialed {
                ProviderDiscoveryOutcome::AuthRejected
            } else {
                ProviderDiscoveryOutcome::AuthRequired
            }
        }
        Err(error) => ProviderDiscoveryOutcome::Failed { error },
    }
}

pub async fn discover_models(req: CatalogDiscoveryRequest) -> ProviderDiscoveryOutcome {
    let auth = if req.credential.is_some() {
        AuthPresence::Credentialed
    } else {
        AuthPresence::Unauthenticated
    };
    let (p, mut headers) = (req.protocol.as_ref(), HeaderMap::new());
    let setup = (|| {
        let ep: String = p
            .models_url(&req.base_url)
            .and_then(|u| checked_url(&u).map(String::from))?;
        headers.insert(
            HeaderName::from_static("accept"),
            HeaderValue::from_static("application/json"),
        );
        let mut ah = p.auth_headers(req.credential.as_ref(), RequestPurpose::Catalog, None);
        ah.extend(
            req.headers
                .into_iter()
                .map(|(k, v)| RequestHeader::new(k, v, true)),
        );
        crate::provider::http::insert_headers(&mut headers, ah)
            .map_err(|_| CatalogFailure::UnsafeUrl)?;
        Ok((discovery_client(&ep, req.proxy.as_deref())?, ep))
    })();
    let (client, endpoint) = match setup {
        Ok(v) => v,
        Err(error) => return ProviderDiscoveryOutcome::Failed { error },
    };
    let client = &client;
    run_paginated(auth, (), |(), cursor| {
        let (ep, h) = (&endpoint, &headers);
        async move {
            let url = p
                .models_page_url(ep, cursor.as_deref())
                .and_then(|u| checked_url(&u))?;
            let payload: Value = serde_json::from_slice(&fetch_page(client, url, h).await?)
                .map_err(|_| CatalogFailure::Decode)?;
            Ok((
                (),
                parse_catalog_payload(p, &payload)?,
                p.models_next_cursor(&payload)?,
            ))
        }
    })
    .await
}
