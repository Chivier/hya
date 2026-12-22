//! A consistent catalog for bootstrap, provider inspection and model queries.
//! Keep transport details out of discovery, authentication display and probing.
use super::{
    control::ApiError,
    provider_control::{ProviderKeySource, ProviderSettings},
};
use crate::engine::{AgentEffortSource, SessionEngine, TurnBinding};
use crate::provider::{
    ProviderAuthState, ProviderCatalogResult, ProviderCatalogSnapshot, ProviderCatalogSource,
    ProviderError, ProviderModel, ReasoningEffort, valid_provider_id,
};
use hya_api::v2 as pb;
use hya_domain::domain::{FinishReason, ModelRef};
use std::{
    collections::BTreeMap,
    sync::Arc,
    time::{Duration, Instant},
};

fn auth_status(a: ProviderAuthState) -> i32 {
    use {ProviderAuthState as A, pb::AuthStatus as P};
    (match a {
        A::Credentialed => P::Credentialed,
        A::Unauthenticated => P::Unauthenticated,
        A::AuthRequired => P::AuthRequired,
        A::AuthRejected => P::AuthRejected,
        A::NotApplicable => P::NotApplicable,
    }) as i32
}

/// One immutable discovery snapshot, optionally enriched with redacted settings.
pub struct ProviderCatalog {
    snapshot: Arc<ProviderCatalogSnapshot>,
    settings: BTreeMap<String, ProviderSettings>,
}

impl ProviderCatalog {
    pub fn capture(engine: &SessionEngine) -> Self {
        Self {
            snapshot: engine.provider_catalog_snapshot(),
            settings: BTreeMap::new(),
        }
    }

    #[must_use]
    pub fn with_settings(mut self, settings: impl IntoIterator<Item = ProviderSettings>) -> Self {
        self.settings = settings.into_iter().map(|s| (s.id.clone(), s)).collect();
        self
    }

    pub fn models(&self) -> Vec<pb::ModelSummary> {
        let snap = &self.snapshot;
        let auths: BTreeMap<_, _> = snap
            .providers()
            .iter()
            .map(|p| (p.provider_id.as_str(), auth_status(p.auth)))
            .collect();
        snap.models()
            .iter()
            .map(|r| pb::ModelSummary {
                id: format!("{}/{}", r.provider_id, r.model_id),
                provider_id: r.provider_id.clone(),
                model_id: r.model_id.clone(),
                display_name: r.display_name.clone().unwrap_or_default(),
                reasoning: r.reasoning,
                auth: auths
                    .get(r.provider_id.as_str())
                    .copied()
                    .unwrap_or(pb::AuthStatus::NotApplicable as i32),
                context_limit: u64::from(r.capabilities.max_context),
                output_limit: u64::from(r.capabilities.max_output),
                source: r.source.as_str().into(),
                image_input: r.capabilities.image_input,
                reasoning_variants: r.reasoning_variants.clone(),
                reasoning_default: r.reasoning_default.map(|e| e.as_str().into()),
            })
            .collect()
    }
    pub fn providers(&self) -> Vec<pb::ProviderSummary> {
        use {ProviderAuthState as A, ProviderCatalogResult as R};
        let settings = &self.settings;
        let snap = &self.snapshot;
        let ks_auth = |ks| {
            (if ks == ProviderKeySource::None {
                pb::AuthStatus::Unauthenticated
            } else {
                pb::AuthStatus::Credentialed
            }) as i32
        };
        let mk = |id: &str, auth, result: &str, kind, base_url, proxy, ks: ProviderKeySource| {
            pb::ProviderSummary {
                id: id.into(),
                name: id.into(),
                auth,
                result: result.into(),
                kind,
                base_url,
                proxy,
                key_source: ks.as_str().into(),
                ..Default::default()
            }
        };
        let mut rows = BTreeMap::new();
        for p in snap.providers() {
            let cfg = settings.get(&p.provider_id);
            let auth = match (p.auth, cfg.map(|c| c.key_source)) {
                (A::AuthRejected | A::AuthRequired | A::NotApplicable, _) | (_, None) => {
                    auth_status(p.auth)
                }
                (_, Some(ks)) => ks_auth(ks),
            };
            let res = match p.result {
                R::Models => "models",
                R::Empty => "empty",
                R::Invalid => "invalid",
                _ => "unavailable",
            };
            let kind = cfg.map_or_else(
                || {
                    if p.source == ProviderCatalogSource::Offline {
                        String::new()
                    } else {
                        p.kind.clone()
                    }
                },
                |c| c.kind.clone(),
            );
            let (base_url, proxy, ks) = cfg.map_or_else(
                || (String::new(), String::new(), ProviderKeySource::None),
                |c| (c.base_url.clone(), c.proxy.clone(), c.key_source),
            );
            rows.insert(
                p.provider_id.clone(),
                mk(&p.provider_id, auth, res, kind, base_url, proxy, ks),
            );
        }
        for (id, c) in settings {
            rows.entry(id.clone()).or_insert_with(|| {
                mk(
                    id,
                    ks_auth(c.key_source),
                    "unavailable",
                    c.kind.clone(),
                    c.base_url.clone(),
                    c.proxy.clone(),
                    c.key_source,
                )
            });
        }
        for m in snap.models() {
            if let Some(r) = rows.get_mut(&m.provider_id) {
                r.model_count = r.model_count.saturating_add(1);
            }
        }
        rows.into_values().collect()
    }

    pub fn provider(&self, pid: &str) -> Option<pb::ProviderInfo> {
        let snap = &self.snapshot;
        let summary = self.providers().into_iter().find(|r| r.id == pid)?;
        let models = self
            .models()
            .into_iter()
            .filter(|m| m.provider_id == pid)
            .collect();
        let supports_oauth = snap
            .providers()
            .iter()
            .any(|p| p.provider_id == pid && p.supports_oauth);
        Some(pb::ProviderInfo {
            summary: Some(summary),
            models,
            supports_api_key: true,
            supports_oauth,
        })
    }
}

pub fn check_provider_id(pid: &str) -> Result<(), ApiError> {
    valid_provider_id(pid).then_some(()).ok_or_else(|| {
        ApiError::invalid_argument(
            "invalid provider id: use 1-64 ASCII letters, digits, '-' or '_'",
        )
    })
}
pub fn check_model_id(mid: &str) -> Result<String, ApiError> {
    let m = mid.trim();
    if m.is_empty() || m.len() > 256 || m.chars().any(char::is_control) {
        return Err(ApiError::invalid_argument(
            "invalid model id: 1-256 characters without control characters",
        ));
    }
    Ok(m.to_owned())
}
/// Probe only a model in the current catalog. Unknown models never start a request.
pub async fn test_model(
    engine: &SessionEngine,
    pid: &str,
    model: &str,
) -> Result<pb::TestProviderModelResponse, ApiError> {
    check_provider_id(pid)?;
    let mid = check_model_id(model)?;
    let snap = engine.provider_catalog_snapshot();
    if !snap
        .models()
        .iter()
        .any(|r| r.provider_id == pid && r.model_id == mid)
    {
        return Err(ApiError::not_found(format!("model not found: {pid}/{mid}")));
    }
    let out_toks = snap
        .providers()
        .iter()
        .find(|p| p.provider_id == pid)
        .map_or(1, |p| p.min_output_tokens);
    let started = Instant::now();
    let res = tokio::time::timeout(
        Duration::from_secs(60),
        engine.probe_model(&ModelRef::new(format!("{pid}/{mid}")), out_toks),
    )
    .await;
    let latency_ms = u32::try_from(started.elapsed().as_millis()).unwrap_or(u32::MAX);
    let cut = |s: String| {
        s.char_indices()
            .nth(512)
            .map_or(s.clone(), |(e, _)| s[..e].to_owned())
    };
    let resp = match res {
        Ok(Ok(r)) => {
            let fin = r.finish.map_or("", |f| match f {
                FinishReason::Stop => "stop",
                FinishReason::ToolCalls => "tool_calls",
                FinishReason::Length => "length",
                FinishReason::Cancelled => "cancelled",
                FinishReason::Error => "error",
                FinishReason::Refusal => "refusal",
            });
            pb::TestProviderModelResponse {
                ok: true,
                text: cut(r.text),
                latency_ms,
                finish_reason: fin.into(),
                ..Default::default()
            }
        }
        Ok(Err(e)) => {
            let error_code = match &e {
                ProviderError::HttpStatus { status, .. } => format!("http_{status}"),
                ProviderError::Transport(_) => "transport".into(),
                ProviderError::UnknownModel(_) => "unknown_model".into(),
                ProviderError::Incompatible(_) => "incompatible".into(),
                ProviderError::Encode(_) => "encode".into(),
                ProviderError::Decode(_) | ProviderError::Json(_) => "decode".into(),
                ProviderError::AuthExpired { .. } => "auth_expired".into(),
                _ => "provider_error".into(),
            };
            pb::TestProviderModelResponse {
                latency_ms,
                error_message: cut(e.to_string()),
                error_code,
                ..Default::default()
            }
        }
        Err(_) => pb::TestProviderModelResponse {
            latency_ms,
            error_code: "timeout".into(),
            error_message: "no complete reply within 60 seconds".into(),
            ..Default::default()
        },
    };
    Ok(resp)
}

pub async fn with_agent_effort(
    engine: &SessionEngine,
    b: &TurnBinding,
    mut row: pb::AgentModelState,
) -> Result<pb::AgentModelState, ApiError> {
    let authored = b.agent_catalog().resolve(&row.agent_id).and_then(|d| {
        d.model_policy
            .reasoning
            .as_deref()
            .and_then(ReasoningEffort::parse)
    });
    if let Some((e, src)) = engine
        .agent_effort(&row.agent_id, authored, Some(b))
        .await?
    {
        use {AgentEffortSource as S, pb::AgentEffortSource as P};
        (row.effort, row.effort_source) = (
            e.as_str().into(),
            match src {
                S::Preference => P::Preference,
                S::Configured => P::Configured,
                S::Authored => P::Authored,
            } as i32,
        );
    }
    Ok(row)
}

pub fn canonical_agent_effort(effort: &str) -> Result<&'static str, ApiError> {
    if effort.is_empty() {
        return Ok("");
    }
    ReasoningEffort::parse(effort)
        .map(ReasoningEffort::as_str)
        .ok_or_else(|| ApiError::invalid_argument(format!("unknown thinking effort `{effort}`")))
}

/// The catalog row of `base`, a reference without its `#effort`. A provider's
/// own model wins over another provider's model ID that contains the same text.
pub(super) fn catalog_model(engine: &SessionEngine, base: &str) -> Option<ProviderModel> {
    let find = |rows: &[ProviderModel]| {
        let named = |r: &&ProviderModel| {
            base.strip_prefix(r.provider_id.as_str())
                .and_then(|m| m.strip_prefix('/'))
                == Some(r.model_id.as_str())
        };
        rows.iter()
            .find(named)
            .or_else(|| rows.iter().find(|r| base == r.model_id))
            .cloned()
    };
    find(engine.provider_catalog_snapshot().models())
        .or_else(|| find(&engine.provider_router().catalog()))
}
