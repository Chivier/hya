//! Spawn target authorization and model/category/effort precedence for
//! `hya/multi-agent` (`CHR-43`).
//!
//! All spawn-specific policy (the default `"hya-task"` target, caller roster
//! authorization, exact/substring dispatch model matching, category failover
//! precedence, and reasoning-effort validation) lives in this bundle rather
//! than in core `hya-engine`.

use std::collections::HashSet;

use crate::runtime_types::{AgentCallOptions, HostError, HostRuntime, ModelCatalogSnapshot};
use crate::tool_context::AgentDef;
use hya_bus::bundle::PreparedAgent;
use hya_bus::{AgentName, ModelRef, SessionId};

/// Default general-purpose worker agent spawned when `subagent_type` is empty.
pub const TASK_AGENT_ID: &str = "hya-task";

/// The `task` inputs that choose a spawned child's model.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SpawnModelRequest {
    /// Agent the child runs; empty means [`TASK_AGENT_ID`].
    pub agent: String,
    /// Model the caller named, matched against the provider catalog.
    pub model: Option<String>,
    /// Model category the caller named.
    pub category: Option<String>,
    /// Reasoning effort the caller named; a `#effort` suffix on `model`
    /// applies when this is absent.
    pub effort: Option<String>,
}

/// Why [`resolve_spawn_model`] refused a request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpawnModelError {
    /// The catalog or runtime could not be queried.
    Unavailable(String),
    /// The agent is not in the catalog.
    UnknownAgentId {
        /// Requested agent id.
        agent_id: String,
    },
    /// The caller's roster does not allow the agent.
    AgentSpawnNotAllowed {
        /// Calling agent id.
        caller: String,
        /// Target agent id.
        agent_id: String,
    },
    /// `effort` is not a known label.
    InvalidEffort {
        /// Requested effort label.
        effort: String,
        /// The child's resolved model.
        model: String,
    },
}

impl std::fmt::Display for SpawnModelError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unavailable(detail) => write!(f, "agent runtime unavailable: {detail}"),
            Self::UnknownAgentId { agent_id } => write!(f, "UNKNOWN_AGENT_ID: `{agent_id}`"),
            Self::AgentSpawnNotAllowed { caller, agent_id } => {
                write!(
                    f,
                    "AGENT_SPAWN_NOT_ALLOWED: `{caller}` cannot spawn `{agent_id}`"
                )
            }
            Self::InvalidEffort { effort, model } => {
                write!(f, "INVALID_EFFORT: `{effort}` for `{model}`")
            }
        }
    }
}

impl std::error::Error for SpawnModelError {}

/// Canonical reasoning effort levels accepted by [`apply_spawn_effort`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ParsedEffort {
    Off,
    Minimal,
    Low,
    Medium,
    High,
    XHigh,
    Max,
    Ultra,
    Persistent,
}

impl ParsedEffort {
    fn parse(label: &str) -> Option<Self> {
        match label.trim().to_ascii_lowercase().as_str() {
            "off" | "none" => Some(Self::Off),
            "minimal" => Some(Self::Minimal),
            "low" => Some(Self::Low),
            "medium" | "med" => Some(Self::Medium),
            "high" => Some(Self::High),
            "xhigh" => Some(Self::XHigh),
            "max" => Some(Self::Max),
            "ultra" => Some(Self::Ultra),
            "persistent" | "persist" | "presist" => Some(Self::Persistent),
            _ => None,
        }
    }

    const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "none",
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::XHigh => "xhigh",
            Self::Max => "max",
            Self::Ultra => "ultra",
            Self::Persistent => "persistent",
        }
    }

    /// The level tried when a model does not advertise this one. Mirrors the
    /// host's `ReasoningEffort::fallback_next`.
    const fn fallback(self) -> Option<Self> {
        match self {
            Self::Ultra | Self::Persistent => Some(Self::Max),
            Self::Max => Some(Self::XHigh),
            Self::XHigh => Some(Self::High),
            Self::High => Some(Self::Medium),
            Self::Medium | Self::Minimal => Some(Self::Low),
            Self::Low | Self::Off => None,
        }
    }
}

/// A spawned child's model, and what changed when its requested effort was
/// lowered to one the model advertises.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpawnModel {
    /// Model reference, with any `#effort` suffix.
    pub model: ModelRef,
    /// Warning for the caller when the effort was lowered or is not sent.
    pub effort_warning: Option<String>,
}

/// Normalize a requested target agent id, defaulting empty strings to [`TASK_AGENT_ID`].
#[must_use]
pub fn default_spawn_target(requested: &str) -> &str {
    match requested.trim() {
        "" => TASK_AGENT_ID,
        target => target,
    }
}

/// Authorize `requested` against a known agent set and the caller's allowed
/// spawn roster. Empty `requested` defaults to [`TASK_AGENT_ID`].
///
/// # Errors
/// Returns [`SpawnModelError::UnknownAgentId`] or
/// [`SpawnModelError::AgentSpawnNotAllowed`].
pub fn authorize_spawn_target<'a>(
    caller: &str,
    requested: &str,
    known_agents: &'a [PreparedAgent],
    allowed_agents: &[AgentDef],
) -> Result<&'a PreparedAgent, SpawnModelError> {
    let target = default_spawn_target(requested);
    let definition = known_agents
        .iter()
        .find(|agent| agent.id.as_str() == target)
        .ok_or_else(|| SpawnModelError::UnknownAgentId {
            agent_id: target.to_owned(),
        })?;
    if !allowed_agents
        .iter()
        .any(|allowed| allowed.name == definition.id.as_str())
    {
        return Err(SpawnModelError::AgentSpawnNotAllowed {
            caller: caller.to_owned(),
            agent_id: definition.id.as_str().to_owned(),
        });
    }
    Ok(definition)
}

/// Resolve the model (with any `#effort` suffix) of a child spawned by `caller`
/// in `parent`, delegating authorization and catalog reads to `host`.
///
/// # Errors
/// Returns [`HostError`] when authorization, catalog lookup, or effort
/// validation fails.
pub async fn resolve_spawn_model_for_host(
    host: &dyn HostRuntime,
    parent: SessionId,
    caller: &AgentName,
    request: SpawnModelRequest,
) -> Result<ModelRef, HostError> {
    let target_name = AgentName::new(default_spawn_target(&request.agent));
    host.catalog_reader()
        .authorize_agent_run(parent, caller, &target_name)
        .await?;
    resolve_authorized_spawn_model_for_host(host, parent, request).await
}

/// Resolve the model (with any `#effort` suffix) of a child in `parent` after
/// the caller has already run `authorize_agent_run`.
///
/// Uses a single `agent_call_options` read (which already applies the agent's
/// `model_policy.{model,category}` and remembered preference), falling back to
/// `get_agent` only when a minimal host does not implement `agent_call_options`.
///
/// # Errors
/// Returns [`HostError`] when catalog lookup or effort validation fails.
pub async fn resolve_authorized_spawn_model_for_host(
    host: &dyn HostRuntime,
    parent: SessionId,
    request: SpawnModelRequest,
) -> Result<ModelRef, HostError> {
    let target_name = AgentName::new(default_spawn_target(&request.agent));
    let catalog_reader = host.catalog_reader();
    let (definition, call_options) = match catalog_reader
        .agent_call_options(parent, &target_name)
        .await
    {
        Ok(options) => (None, options),
        Err(HostError::Unavailable(_)) => (
            catalog_reader.get_agent(&target_name, Some(parent)).await?,
            None,
        ),
        Err(error) => return Err(error),
    };
    let catalog = host.model_caller().model_catalog().await?;
    resolve_spawn_model(
        &catalog,
        definition.as_ref(),
        call_options.as_ref(),
        request,
    )
    .map(|resolved| resolved.model)
    .map_err(|error| HostError::InvalidInput(error.to_string()))
}

/// Pure spawn model resolution over a [`ModelCatalogSnapshot`].
///
/// Precedence from lowest to highest:
/// 1. `catalog.default_model` (base model)
/// 2. Agent's remembered preference (carried via `call_options.model`)
/// 3. Agent's `model_policy.category`
/// 4. Agent's `model_policy.model`
/// 5. `request.category`
/// 6. `request.model` (matched against `catalog.models` / `catalog.providers`)
/// 7. Reasoning effort (`request.effort`, else `#effort` suffix from `request.model`)
///
/// # Errors
/// Returns [`SpawnModelError::InvalidEffort`] when the requested effort label
/// is unknown.
pub fn resolve_spawn_model(
    catalog: &ModelCatalogSnapshot,
    definition: Option<&PreparedAgent>,
    call_options: Option<&AgentCallOptions>,
    request: SpawnModelRequest,
) -> Result<SpawnModel, SpawnModelError> {
    let base_model = call_options
        .and_then(|options| options.model.clone())
        .unwrap_or_else(|| catalog.default_model.clone());
    let request = resolve_request_model(catalog, request);
    let model = apply_spawn_model_policy(base_model, definition, &request, catalog);
    apply_spawn_effort(catalog, model, request.effort.as_deref())
}

/// Match the request's model against the live catalog.
///
/// An exact valid id or the first substring match (bare vendor ids
/// excluded) replaces the request; anything else clears it so the
/// definition and preference chain applies. A `#effort` suffix is split off
/// before matching and becomes the request's `effort` unless it named one.
#[must_use]
pub fn resolve_request_model(
    catalog: &ModelCatalogSnapshot,
    mut request: SpawnModelRequest,
) -> SpawnModelRequest {
    let Some(requested) = request
        .model
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
    else {
        request.model = None;
        return request;
    };
    let model_ids: Vec<String> = catalog
        .models
        .iter()
        .map(|row| format!("{}/{}", row.provider_id, row.model_id))
        .collect();
    let (requested, suffix) = match requested.rsplit_once('#') {
        Some((base, effort)) => (base.to_owned(), Some(effort.to_owned())),
        None => (requested, None),
    };
    if request
        .effort
        .as_deref()
        .is_none_or(|effort| effort.trim().is_empty())
    {
        request.effort = suffix.filter(|effort| !effort.trim().is_empty());
    }
    request.model = resolve_dispatch_model(&requested, &model_ids, &catalog.providers)
        .map(|model| model.to_string());
    request
}

/// Apply the spawn model/category precedence to an already-resolved base model:
/// from lowest to highest, `base_model`, the agent's category, the agent's
/// direct model, the request's category, and the request's model.
#[must_use]
pub fn apply_spawn_model_policy(
    mut model: ModelRef,
    definition: Option<&PreparedAgent>,
    request: &SpawnModelRequest,
    catalog: &ModelCatalogSnapshot,
) -> ModelRef {
    let servable: HashSet<String> = catalog
        .models
        .iter()
        .filter(|entry| entry.servable)
        .map(|entry| format!("{}/{}", entry.provider_id, entry.model_id))
        .collect();
    let resolve_category = |name: &str| -> Option<ModelRef> {
        let candidates = catalog.categories.get(name)?;
        if candidates.is_empty() {
            return None;
        }
        candidates
            .iter()
            .find(|candidate| servable.contains(candidate.as_str()))
            .cloned()
            .or_else(|| candidates.first().cloned())
    };
    if let Some(def) = definition {
        if let Some(resolved) = def
            .model_policy
            .category
            .as_deref()
            .and_then(resolve_category)
        {
            model = resolved;
        }
        if let Some(direct) = def.model_policy.model.as_deref() {
            model = ModelRef::new(direct);
        }
    }
    if let Some(resolved) = non_empty(request.category.as_deref()).and_then(resolve_category) {
        model = resolved;
    }
    if let Some(direct) = non_empty(request.model.as_deref()) {
        model = ModelRef::new(direct);
    }
    model
}

/// Apply a spawn-time `effort` as the model's `#effort` suffix, the effort
/// resolver's highest layer. A level the model's catalog row does not
/// advertise is lowered to the next one it does, with a warning. When there is
/// none the suffix stays, so that no default effort replaces it, and the host
/// sends no effort. `none` / `off` is always kept, and a row without variants
/// accepts every level.
///
/// # Errors
/// Returns [`SpawnModelError::InvalidEffort`] when `effort` is not a known label.
pub fn apply_spawn_effort(
    catalog: &ModelCatalogSnapshot,
    model: ModelRef,
    effort: Option<&str>,
) -> Result<SpawnModel, SpawnModelError> {
    let Some(label) = effort.map(str::trim).filter(|label| !label.is_empty()) else {
        return Ok(SpawnModel {
            model,
            effort_warning: None,
        });
    };
    let base = model
        .as_str()
        .rsplit_once('#')
        .map_or(model.as_str(), |(base, _)| base)
        .to_owned();
    let parsed = ParsedEffort::parse(label).ok_or_else(|| SpawnModelError::InvalidEffort {
        effort: label.to_owned(),
        model: base.clone(),
    })?;
    // A bare model ID can read like another provider's `provider/model`.
    let rows = &catalog.models;
    let advertised: Vec<ParsedEffort> = rows
        .iter()
        .find(|row| base == format!("{}/{}", row.provider_id, row.model_id))
        .or_else(|| rows.iter().find(|row| base == row.model_id))
        .into_iter()
        .flat_map(|row| &row.reasoning_variants)
        .filter_map(|variant| ParsedEffort::parse(variant))
        .collect();
    let applied = if parsed == ParsedEffort::Off || advertised.is_empty() {
        Some(parsed)
    } else {
        std::iter::successors(Some(parsed), |effort| effort.fallback())
            .find(|effort| advertised.contains(effort))
    };
    let effort_warning = (applied != Some(parsed)).then(|| {
        let used = applied.map_or_else(
            || "no effort is sent".to_owned(),
            |effort| format!("using `{}`", effort.as_str()),
        );
        format!(
            "Warning: `{base}` does not support `{}` effort; {used}.",
            parsed.as_str()
        )
    });
    let suffix = applied.unwrap_or(parsed).as_str();
    Ok(SpawnModel {
        model: ModelRef::new(format!("{base}#{suffix}")),
        effort_warning,
    })
}

/// Resolve a dispatch-time model request against the current catalog.
///
/// Selection branches, in order:
/// 1. Exact valid id (`provider/model`) present in `model_ids`.
/// 2. First substring match in `model_ids`, disabled when `requested` is
///    exactly a provider (vendor) id in `provider_ids`.
/// 3. `None` otherwise so the caller falls through to the configured chain.
#[must_use]
pub fn resolve_dispatch_model(
    requested: &str,
    model_ids: &[String],
    provider_ids: &[String],
) -> Option<ModelRef> {
    let requested = requested.trim();
    if requested.is_empty() {
        return None;
    }
    if model_ids.iter().any(|id| id == requested) {
        return Some(ModelRef::new(requested));
    }
    if provider_ids.iter().any(|provider| provider == requested) {
        return None;
    }
    model_ids
        .iter()
        .find(|id| id.contains(requested))
        .map(|id| ModelRef::new(id.clone()))
}

fn non_empty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use std::collections::BTreeMap;

    use crate::runtime_types::ModelCatalogEntry;
    use hya_bus::bundle::{AgentRole, HandoffPolicy, ModelPolicy, ResourceView};

    use super::*;

    fn sample_catalog() -> ModelCatalogSnapshot {
        let mut categories = BTreeMap::new();
        categories.insert("bundle-cat".into(), vec![ModelRef::new("cat/bundle-model")]);
        categories.insert(
            "spawn-cat".into(),
            vec![
                ModelRef::new("unservable/first"),
                ModelRef::new("cat/spawn-model"),
            ],
        );
        ModelCatalogSnapshot {
            default_model: ModelRef::new("base/model"),
            providers: vec![
                "anthropic".into(),
                "cat".into(),
                "fake".into(),
                "hya".into(),
                "openai".into(),
            ],
            models: vec![
                ModelCatalogEntry {
                    provider_id: "anthropic".into(),
                    model_id: "claude-opus".into(),
                    servable: true,
                    reasoning_variants: vec!["low".into(), "high".into()],
                },
                ModelCatalogEntry {
                    provider_id: "anthropic".into(),
                    model_id: "claude-sonnet".into(),
                    servable: true,
                    reasoning_variants: vec![],
                },
                ModelCatalogEntry {
                    provider_id: "cat".into(),
                    model_id: "bundle-model".into(),
                    servable: true,
                    reasoning_variants: vec![],
                },
                ModelCatalogEntry {
                    provider_id: "cat".into(),
                    model_id: "spawn-model".into(),
                    servable: true,
                    reasoning_variants: vec![],
                },
                ModelCatalogEntry {
                    provider_id: "fake".into(),
                    model_id: "model".into(),
                    servable: true,
                    reasoning_variants: vec![],
                },
                ModelCatalogEntry {
                    provider_id: "fake".into(),
                    model_id: "override-target".into(),
                    servable: true,
                    reasoning_variants: vec![],
                },
                ModelCatalogEntry {
                    provider_id: "fake".into(),
                    model_id: "pref-target".into(),
                    servable: true,
                    reasoning_variants: vec![],
                },
                ModelCatalogEntry {
                    provider_id: "hya".into(),
                    model_id: "offline".into(),
                    servable: true,
                    reasoning_variants: vec!["low".into(), "high".into()],
                },
                ModelCatalogEntry {
                    provider_id: "openai".into(),
                    model_id: "gpt-6.3-astra".into(),
                    servable: true,
                    reasoning_variants: vec![
                        "low".into(),
                        "medium".into(),
                        "high".into(),
                        "xhigh".into(),
                        "max".into(),
                        "ultra".into(),
                        "persistent".into(),
                    ],
                },
            ],
            categories,
        }
    }

    fn worker_agent(id: &str, model_policy: ModelPolicy) -> PreparedAgent {
        PreparedAgent {
            id: AgentName::new(id),
            description: None,
            role: AgentRole::Child,
            color: None,
            prompt: None,
            prompt_source: None,
            prompt_digest: None,
            model_policy,
            workdir: None,
            resource_view: ResourceView::default(),
            can_spawn: Vec::new(),
            private: false,
            advertise: Vec::new(),
            handoff: HandoffPolicy::default(),
            hook_refs: Vec::new(),
        }
    }

    #[test]
    fn resolve_dispatch_model_matches_exact_and_non_vendor_substrings() {
        let catalog = sample_catalog();
        let models: Vec<String> = catalog
            .models
            .iter()
            .map(|row| format!("{}/{}", row.provider_id, row.model_id))
            .collect();
        for (query, expected) in [
            ("fake/pref-target", Some("fake/pref-target")),
            ("target", Some("fake/override-target")),
            ("sonnet", Some("anthropic/claude-sonnet")),
            ("model", Some("cat/bundle-model")),
            ("fake", None),
            ("anthropic", None),
            ("deepseek", None),
            ("", None),
            ("   ", None),
            ("nonexistent-xyz", None),
        ] {
            assert_eq!(
                resolve_dispatch_model(query, &models, &catalog.providers).map(|m| m.to_string()),
                expected.map(str::to_string),
                "query={query:?}"
            );
        }
    }

    #[test]
    fn spawn_model_precedence_and_effort_validation() {
        let catalog = sample_catalog();
        let cases = [
            ("base", None, None, None, None, "base/model"),
            (
                "bundle-cat",
                None,
                Some("bundle-cat"),
                None,
                None,
                "cat/bundle-model",
            ),
            (
                "bundle-model",
                Some("bundle/model"),
                Some("bundle-cat"),
                None,
                None,
                "bundle/model",
            ),
            (
                "spawn-cat",
                Some("bundle/model"),
                Some("bundle-cat"),
                None,
                Some("spawn-cat"),
                "cat/spawn-model",
            ),
            (
                "unresolvable-model-defers",
                Some("bundle/model"),
                Some("bundle-cat"),
                Some("inline/model"),
                Some("spawn-cat"),
                "cat/spawn-model",
            ),
            (
                "spawn-model",
                Some("bundle/model"),
                Some("bundle-cat"),
                Some("offline"),
                Some("spawn-cat"),
                "hya/offline",
            ),
        ];
        for (label, b_mod, b_cat, s_mod, s_cat, expected) in cases {
            let def = worker_agent(
                "worker",
                ModelPolicy {
                    model: b_mod.map(str::to_string),
                    category: b_cat.map(str::to_string),
                    reasoning: None,
                },
            );
            let resolved = resolve_spawn_model(
                &catalog,
                Some(&def),
                None,
                SpawnModelRequest {
                    agent: "worker".into(),
                    model: s_mod.map(str::to_string),
                    category: s_cat.map(str::to_string),
                    effort: None,
                },
            )
            .unwrap_or_else(|e| panic!("{label}: {e}"));
            assert_eq!(resolved.model.as_str(), expected, "{label}");
        }

        // Remembered preference + effort suffix + explicit effort override + invalid effort.
        let def = worker_agent("worker", ModelPolicy::default());
        let remembered = AgentCallOptions {
            system: None,
            model: Some(ModelRef::new("remembered/model")),
            reasoning: None,
        };
        let resolve = |model: Option<&str>, effort: Option<&str>| {
            resolve_spawn_model(
                &catalog,
                Some(&def),
                Some(&remembered),
                SpawnModelRequest {
                    agent: "worker".into(),
                    model: model.map(str::to_string),
                    category: None,
                    effort: effort.map(str::to_string),
                },
            )
            .map(|resolved| resolved.model.to_string())
        };
        assert_eq!(resolve(None, None).unwrap(), "remembered/model");
        assert_eq!(
            resolve(Some("explicit/model"), None).unwrap(),
            "remembered/model"
        );
        assert_eq!(
            resolve(None, Some("high")).unwrap(),
            "remembered/model#high"
        );
        assert_eq!(
            resolve(Some("offline#low"), None).unwrap(),
            "hya/offline#low"
        );
        assert_eq!(
            resolve(Some("offline#low"), Some("high")).unwrap(),
            "hya/offline#high"
        );
        assert!(matches!(
            resolve(None, Some("ludicrous")),
            Err(SpawnModelError::InvalidEffort { effort, .. }) if effort == "ludicrous"
        ));
        // `none` is always allowed even if not listed in reasoning_variants.
        assert_eq!(
            resolve(Some("offline"), Some("none")).unwrap(),
            "hya/offline#none"
        );
        // `max`, `ultra`, and `persistent` (with `presist` alias) validate against advertised variants.
        assert_eq!(
            resolve(Some("gpt-6.3-astra"), Some("max")).unwrap(),
            "openai/gpt-6.3-astra#max"
        );
        assert_eq!(
            resolve(Some("gpt-6.3-astra"), Some("ultra")).unwrap(),
            "openai/gpt-6.3-astra#ultra"
        );
        assert_eq!(
            resolve(Some("gpt-6.3-astra"), Some("presist")).unwrap(),
            "openai/gpt-6.3-astra#persistent"
        );
        // An unadvertised level is lowered to the next advertised one, or kept but not
        // sent when there is none; the caller is told. `none` never becomes active.
        let warned = |effort: &str, variants: &[&str]| {
            let mut catalog = sample_catalog();
            for row in &mut catalog.models {
                row.reasoning_variants = variants.iter().map(|v| (*v).to_string()).collect();
            }
            let resolved =
                apply_spawn_effort(&catalog, ModelRef::new("hya/offline"), Some(effort)).unwrap();
            (resolved.model.to_string(), resolved.effort_warning)
        };
        for (effort, variants, expected, used) in [
            ("medium", &["low", "high"][..], "hya/offline#low", "`low`"),
            ("ultra", &["low", "high"], "hya/offline#high", "`high`"),
            ("presist", &["low", "max"], "hya/offline#max", "`max`"),
            ("minimal", &["low", "high"], "hya/offline#low", "`low`"),
            ("low", &["high"], "hya/offline#low", "no effort is sent"),
        ] {
            let (model, warning) = warned(effort, variants);
            assert_eq!(model, expected, "{effort}");
            let warning = warning.unwrap();
            assert!(warning.contains(used), "{warning}");
        }
        // Another provider's model ID can read like this model's reference.
        let mut catalog = sample_catalog();
        let row = |provider: &str, model: &str, variants: &[&str]| ModelCatalogEntry {
            provider_id: provider.into(),
            model_id: model.into(),
            servable: true,
            reasoning_variants: variants.iter().map(|v| (*v).to_string()).collect(),
        };
        catalog.models = vec![
            row("aihub", "openai/gpt-5", &["low"]),
            row("openai", "gpt-5", &["low", "high", "max"]),
        ];
        let resolved =
            apply_spawn_effort(&catalog, ModelRef::new("openai/gpt-5"), Some("max")).unwrap();
        assert_eq!(resolved.model.as_str(), "openai/gpt-5#max");
        assert_eq!(resolved.effort_warning, None);
        for (effort, variants) in [("none", &["low"][..]), ("high", &["high"]), ("ultra", &[])] {
            let expected = format!("hya/offline#{effort}");
            assert_eq!(warned(effort, variants), (expected, None));
        }
    }

    #[test]
    fn authorize_spawn_target_defaults_empty_to_task_agent_and_enforces_roster() {
        let known = vec![worker_agent(TASK_AGENT_ID, ModelPolicy::default())];
        let allowed = vec![AgentDef {
            name: TASK_AGENT_ID.into(),
            description: None,
            category: None,
            mode: "subagent".into(),
            effort: None,
            effort_source: None,
        }];
        let def = authorize_spawn_target("hya-main", "", &known, &allowed).unwrap();
        assert_eq!(def.id.as_str(), TASK_AGENT_ID);
        assert!(matches!(
            authorize_spawn_target("hya-main", "missing", &known, &allowed),
            Err(SpawnModelError::UnknownAgentId { agent_id }) if agent_id == "missing"
        ));
        assert!(matches!(
            authorize_spawn_target("hya-main", "", &known, &[]),
            Err(SpawnModelError::AgentSpawnNotAllowed { caller, agent_id })
                if caller == "hya-main" && agent_id == TASK_AGENT_ID
        ));
    }
}
