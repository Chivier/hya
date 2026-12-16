use super::{AppHostRuntime, bad, unavail};
use crate::tool::host_runtime::{
    HostError, ProviderAccountCandidate, ProviderAccountProbeResult, ports,
};
use std::sync::Arc;

fn map_process_probe_outcome(
    outcome: Result<
        Result<crate::plugin::messages::ProviderModelsResult, crate::provider::CatalogFailure>,
        tokio::time::error::Elapsed,
    >,
    latency_ms: u64,
) -> ProviderAccountProbeResult {
    use crate::plugin::messages::ProviderAuthWire;
    use crate::provider::CatalogFailure;

    // The process can report both its auth state and a catalog error.
    // The catalog error wins, even when the provider also asks for auth.
    let auth = outcome
        .unwrap_or(Err(CatalogFailure::Timeout))
        .and_then(|res| match res.error {
            Some(err) => Err(err.into()),
            None => Ok(res.auth),
        });
    let (http_status, error) = match auth {
        Ok(ProviderAuthWire::Credentialed | ProviderAuthWire::Unauthenticated) => (Some(200), None),
        Ok(ProviderAuthWire::AuthRejected) => (Some(401), Some("HTTP 401".to_owned())),
        Ok(ProviderAuthWire::AuthRequired) => {
            (Some(401), Some("authentication required".to_owned()))
        }
        Err(CatalogFailure::HttpStatus { status }) => {
            (Some(u32::from(status)), Some(format!("HTTP {status}")))
        }
        Err(CatalogFailure::Timeout) => (None, Some("probe timed out".to_owned())),
        Err(CatalogFailure::InvalidUrl | CatalogFailure::UnsafeUrl) => {
            (None, Some("unsafe probe URL".to_owned()))
        }
        Err(CatalogFailure::Redirect) => (None, Some("redirect blocked".to_owned())),
        Err(
            CatalogFailure::Transport
            | CatalogFailure::Decode
            | CatalogFailure::Schema
            | CatalogFailure::BodyTooLarge
            | CatalogFailure::PaginationLimit,
        ) => (None, Some("transport error".to_owned())),
    };
    ProviderAccountProbeResult {
        ok: error.is_none(),
        http_status,
        latency_ms,
        error,
    }
}

impl AppHostRuntime {
    fn account_models(&self) -> Option<std::path::PathBuf> {
        // Allow saved accounts to be managed even if the profile cannot be loaded.
        self.models_file
            .clone()
            .or_else(|| crate::app::config::models_path(&self.config_file).ok())
    }
}

impl ports::ProviderAccounts for AppHostRuntime {
    host_async! { self;
        list_provider_accounts(provider: Option<&'a str>) -> Vec<(String, Vec<ProviderAccountCandidate>)> {
            let auth_file = self.auth_file.clone();
            let models_file = self.account_models();
            let filter = provider.map(str::to_owned);
            self.on_host(async move {
                crate::app::config::merged_provider_accounts(
                    auth_file.as_deref(),
                    models_file.as_deref(),
                    filter.as_deref(),
                )
                .map_err(|e| bad(e.to_string()))
            })
            .await
        }
        set_active_provider_account(provider: &'a str, account_ref: &'a str) -> ProviderAccountCandidate {
            let auth_file = self.auth_file.clone();
            let models_file = self.account_models();
            let provider = provider.to_owned();
            let account_ref = account_ref.to_owned();
            self.on_host(async move {
                crate::app::auth::validate_provider_id(&provider)
                    .map_err(|e| bad(e.to_string()))?;
                if account_ref.trim().starts_with("cfg:") {
                    return Err(bad(
                        "declarative models.toml accounts cannot be set as active in auth.json",
                    ));
                }
                let path = auth_file
                    .clone()
                    .or_else(crate::app::auth::auth_file_path)
                    .ok_or_else(|| unavail(crate::app::auth::MISSING_DATA_DIR))?;
                let store = crate::app::auth::JsonFileCredentialStore::new(path);
                let id = store.activate_by_ref(&provider, &account_ref).map_err(|e| {
                    match e.kind() {
                        std::io::ErrorKind::NotFound => HostError::NotFound(e.to_string()),
                        std::io::ErrorKind::PermissionDenied => {
                            HostError::PermissionDenied(e.to_string())
                        }
                        std::io::ErrorKind::InvalidInput => HostError::InvalidInput(e.to_string()),
                        _ => HostError::Storage(e.to_string()),
                    }
                })?;
                let groups = crate::app::config::merged_provider_accounts(
                    auth_file.as_deref(),
                    models_file.as_deref(),
                    Some(&provider),
                )
                .map_err(|e| HostError::Storage(e.to_string()))?;
                let id_str = id.to_string();
                groups
                    .into_iter()
                    .flat_map(|(_, accs)| accs)
                    .find(|a| a.account_id == id_str)
                    .ok_or_else(|| HostError::NotFound(format!("account {id} not found")))
            })
            .await
        }
        probe_provider_account(provider: &'a str, account_ref: &'a str) -> ProviderAccountProbeResult {
            let auth_file = self.auth_file.clone();
            let models_file = self.account_models();
            let kinds = self
                .provider_kinds
                .get()
                .map(|s| s.load_full())
                .unwrap_or_else(|| Arc::new(crate::app::provider_registry::ProviderKinds::core()));
            let provider = provider.to_owned();
            let account_ref = account_ref.to_owned();
            self.on_host(async move {
                use crate::provider::{RequestHeader, RequestPurpose};
                let target = crate::app::config::resolve_probe_target(
                    &kinds,
                    auth_file.as_deref(),
                    models_file.as_deref(),
                    &provider,
                    &account_ref,
                )
                .await?;
                crate::app::config::require_endpoint(&kinds, &target.provider_id, &target.kind, &target.base_url).map_err(bad)?;
                let pr = kinds.protocol(&target.kind).cloned().ok_or_else(|| {
                    HostError::Unavailable(format!(
                        "provider kind `{}` is unavailable for probing",
                        target.kind
                    ))
                })?;

                // Route through process provider discovery when backed by a process provider
                // (e.g., Anthropic sends x-api-key + anthropic-version with redirects blocked).
                if let Some(pk) = kinds.process_provider(pr.kind()) {
                    let probe_timeout = std::time::Duration::from_secs(10);
                    let started = std::time::Instant::now();
                    let outcome = tokio::time::timeout(
                        probe_timeout,
                        pk.call_models(
                            &target.provider_id,
                            Some(&target.kind),
                            &target.base_url,
                            target.credential,
                            &target.headers,
                            target.proxy.as_deref(),
                            probe_timeout,
                        ),
                    )
                    .await;
                    let latency_ms = started.elapsed().as_millis() as u64;
                    return Ok(map_process_probe_outcome(outcome, latency_ms));
                }

                // Route through native ABI v3 HostProtocol catalog_request or built-in Protocol
                // catalog auth headers (never hardcode generic Bearer).
                let (probe_url, headers) = if let Some(codec) = kinds.host_codec(pr.kind()) {
                    crate::provider::http::host_codec::probe_request(
                        codec.as_ref(),
                        &target.base_url,
                        target.credential.as_ref(),
                        &target.headers,
                    )
                    .await
                    .map_err(|_| bad("failed to build provider catalog probe request"))?
                } else {
                    let url_str = pr.models_url(&target.base_url).map_err(|_| {
                        bad("provider protocol does not support model-list probing")
                    })?;
                    let probe_url =
                        reqwest::Url::parse(&url_str).map_err(|_| bad("invalid probe URL"))?;
                    let mut headers = reqwest::header::HeaderMap::new();
                    headers.insert(
                        reqwest::header::ACCEPT,
                        reqwest::header::HeaderValue::from_static("application/json"),
                    );
                    let mut ah =
                        pr.auth_headers(target.credential.as_ref(), RequestPurpose::Catalog, None);
                    ah.extend(
                        target
                            .headers
                            .iter()
                            .map(|(k, v)| RequestHeader::new(k.clone(), v.clone(), true)),
                    );
                    crate::provider::http::insert_headers(&mut headers, ah)
                        .map_err(|_| bad("invalid account probe headers"))?;
                    (probe_url, headers)
                };

                let client = crate::provider::apply_proxy(
                    reqwest::Client::builder()
                        .redirect(reqwest::redirect::Policy::none())
                        .connect_timeout(std::time::Duration::from_secs(5))
                        .timeout(std::time::Duration::from_secs(10)),
                    target.proxy.as_deref(),
                )
                .map_err(HostError::Internal)?
                .build()
                .map_err(|e| HostError::Internal(e.to_string()))?;
                let started = std::time::Instant::now();
                match client.get(probe_url).headers(headers).send().await {
                    Ok(resp) => {
                        let status = resp.status();
                        let latency_ms = started.elapsed().as_millis() as u64;
                        let code = u32::from(status.as_u16());
                        let ok = status.is_success();
                        Ok(ProviderAccountProbeResult {
                            ok,
                            http_status: Some(code),
                            latency_ms,
                            error: (!ok).then(|| format!("HTTP {code}")),
                        })
                    }
                    Err(e) => {
                        let latency_ms = started.elapsed().as_millis() as u64;
                        let msg = if e.is_timeout() {
                            "probe timed out".to_owned()
                        } else if e.is_connect() {
                            "connection failed".to_owned()
                        } else {
                            "transport error".to_owned()
                        };
                        Ok(ProviderAccountProbeResult {
                            ok: false,
                            http_status: None,
                            latency_ms,
                            error: Some(msg),
                        })
                    }
                }
            })
            .await
        }
    }
}
