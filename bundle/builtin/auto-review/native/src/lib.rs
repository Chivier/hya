//! `hya/auto-review`: the `auto` permission mode.
//!
//! The host sends every approval request of a session in this mode to the
//! `permission.approve` hook. The hook routes it deterministically
//! (`hya_auto_review_core::route`); calls that need judgment go to a reviewer
//! model, and code computes the outcome from the model's assessment. Each
//! settled review is journaled as an `auto-review/review_recorded` extension
//! event; the reducer folds those events into the per-turn circuit breaker.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use hya_auto_review_core::assess::{Decision, ReviewRequest, Verdict};
use hya_auto_review_core::breaker::{Breaker, BreakerInput};
use hya_auto_review_core::prompt::{self, Budgets, PRIMARY_EFFECT, ReviewInput};
use hya_auto_review_core::{PlannedAction, Route, RouteContext, feedback, route, screen};
use hya_bundle_native_v3::{bundle_config, decode_path};
use hya_bus::conversion::{decode_body, json as attach_json};
use hya_bus::dispatch::bundle::{hook, reducer as reducer_api};
use hya_bus::dispatch::host::{model_caller, session_store, turn_runner};
use hya_bus::reducer::Reducers;
use hya_bus::wire::{self as w, bundle as b, handshake as hs, host as h};
use hya_bus::{
    AttachmentData, BundleAuthor, CallContext, CallError, ModelRef, Packet, Router, SessionId,
};
use serde::Deserialize;
use serde_json::{Value, json};

mod reducer;
mod transcript;

pub use reducer::{AutoReviewReducer, AutoReviewState};

/// Bundle id.
pub const BUNDLE_ID: &str = "hya/auto-review";
/// Local id of the permission mode this bundle implements.
pub const MODE: &str = "auto";
/// Extension event kind for one settled routing or review.
pub const REVIEW_RECORDED: &str = "review_recorded";

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(90);
const MAX_ATTEMPTS: u32 = 3;
const MAX_OUTPUT_TOKENS: u32 = 4_096;

struct AutoReview {
    reducers: Reducers<AutoReviewReducer>,
}

/// Effective configuration from `[bundles."hya/auto-review"]`.
#[derive(Default, Deserialize)]
#[serde(default)]
struct Config {
    model: Option<String>,
    timeout_secs: Option<u64>,
    trusted_destinations: Vec<String>,
}

impl Config {
    async fn load(cx: &CallContext<'_>) -> Result<Self, &'static str> {
        let value = bundle_config(cx, BUNDLE_ID)
            .await
            .map_err(|_| "cannot read auto settings")?;
        if value.is_null() {
            return Ok(Self::default());
        }
        let config: Self =
            serde_json::from_value(value).map_err(|_| "invalid auto settings in config.toml")?;
        if config.timeout_secs == Some(0) {
            return Err("timeout_secs must be positive");
        }
        Ok(config)
    }

    // An invalid explicit choice must not send the transcript to another provider.
    fn reviewer(&self, session: Option<&ModelRef>) -> Result<Option<ModelRef>, &'static str> {
        if let Some(id) = &self.model {
            let id = id.trim();
            if !id
                .split_once('/')
                .is_some_and(|(provider, name)| !provider.is_empty() && !name.is_empty())
                || id.contains('#')
                || id.chars().any(|c| c.is_whitespace() || c.is_control())
            {
                return Err("reviewer must be provider/model without an effort suffix");
            }
            return Ok(Some(ModelRef::new(id)));
        }
        // A cleared session model inherits the normal host default. Effort is
        // always selected for this review, independently of the main model.
        Ok(session.map(|m| {
            let id = m.as_str();
            ModelRef::new(id.split_once('#').map_or(id, |(base, _)| base))
        }))
    }
}

impl BundleAuthor for AutoReview {
    fn new() -> Self {
        Self {
            reducers: Reducers::new(AutoReviewReducer),
        }
    }

    fn describe(&self) -> hs::DescribeResponse {
        use hs::registration::Descriptor;
        hs::DescribeResponse {
            concurrency: hs::Concurrency::Concurrent as i32,
            requires: [
                ("SessionStore", 1),
                ("TurnRunner", 1),
                ("ModelCaller", 1),
                ("CatalogReader", 3),
            ]
            .map(|(name, min_revision)| hs::InterfaceRequirement {
                interface: format!("hya.native.v3.host.{name}"),
                min_revision,
                min_host_release: None,
            })
            .into(),
            registrations: vec![
                hs::Registration {
                    handle: 1,
                    interface_id: hook::ID,
                    descriptor: Some(Descriptor::Hook(b::HookRegistration {
                        interests: vec![b::HookInterest {
                            point: b::HookPoint::PermissionApprove as i32,
                            mode: b::HookMode::Intercept as i32,
                            ..Default::default()
                        }],
                        ..Default::default()
                    })),
                },
                hs::Registration {
                    handle: 2,
                    interface_id: reducer_api::ID,
                    descriptor: Some(Descriptor::Reducer(b::ReducerRegistration {
                        owner_bundle: BUNDLE_ID.into(),
                        schema_version: 1,
                        observed_bundles: Vec::new(),
                    })),
                },
            ],
            ..Default::default()
        }
    }

    fn route(router: &mut Router<Self>) {
        hya_bus::register_interface!(router, hook);
        Reducers::register(router, |bundle| &bundle.reducers);
    }
}

impl hook::Handler<CallContext<'_>, AttachmentData> for AutoReview {
    async fn intercept(
        &self,
        cx: &CallContext<'_>,
        request: Packet<b::InterceptRequest, AttachmentData>,
    ) -> Result<Packet<b::InterceptResponse, AttachmentData>, CallError> {
        let mut reply = Packet::default();
        let Some(b::intercept_request::Input::PermissionApprove(input)) = &request.message.input
        else {
            return Ok(reply);
        };
        if input.mode != MODE && input.mode != format!("{BUNDLE_ID}/{MODE}") {
            return Ok(reply);
        }
        let Some(session) = request
            .message
            .session
            .as_deref()
            .and_then(|s| s.parse::<SessionId>().ok())
        else {
            return Ok(reply);
        };
        let action = planned_action(&request, input.permission.as_ref())?;
        let outcome = review(cx, session, &action).await;
        reply.message.decision_scope = b::DecisionScope::Call as i32;
        reply.message.outcome = outcome.map(|(decision, feedback)| {
            b::intercept_response::Outcome::PermissionApprove(w::PermissionOutcome {
                expires_after: None,
                decision: decision as i32,
                feedback,
            })
        });
        Ok(reply)
    }
}

/// Select the full questionnaire and its initial effort. After a referral
/// or failed attempt, every detailed assessment requests high effort.
fn detail_policy(
    required: &[hya_auto_review_core::Category],
    screening: bool,
) -> (&'static str, &'static str) {
    use hya_auto_review_core::Category::{Credential, Destructive, Egress};
    match required {
        [] if screening => (screen::LEAN_POLICY, "high"),
        [Credential | Destructive] => (screen::LOCAL_POLICY, "low"),
        [Egress]
        | [
            Credential | Destructive | Egress,
            Credential | Destructive | Egress,
        ] => (screen::LOCAL_POLICY, "none"),
        _ => (screen::POLICY, "high"),
    }
}

/// Route and, when needed, review one action. `None` abstains, which sends
/// the request to a person (or rejects it in headless runs).
async fn review(
    cx: &CallContext<'_>,
    session: SessionId,
    action: &PlannedAction,
) -> Option<(w::PermissionDecision, Option<String>)> {
    use w::PermissionDecision::{AllowOnce, Reject};
    let started = Instant::now();
    let workdir = session_workdir(cx, session).await;
    let mut action = action.clone();
    action.path = action.path.map(|raw| canonical(&raw, workdir.as_deref()));
    let action = &action;
    let (Ok((turn_key, transcript)), Ok((state, session_model))) = (
        transcript::read(cx, session).await,
        reducer::read(cx, session).await,
    ) else {
        let reason = "cannot read the session evidence for auto review";
        append(
            cx,
            session,
            json!({"route":"deny","rule":"unavailable_session","tool":action.tool}),
        )
        .await;
        return Some((Reject, Some(feedback::failed(reason))));
    };
    let mut breaker = state.breaker_for(&turn_key);
    let mut record = json!({
        "turn_key": turn_key,
        "tool": action.tool,
        "action": action.action,
        "resource": clip(&action.resource, 512),
        "resource_kind": action.resource_kind,
        "path": action.path,
    });
    if breaker.tripped.is_some() {
        record["route"] = json!("deny");
        record["rule"] = json!("turn_interrupted");
        append(cx, session, record).await;
        return Some((Reject, Some(feedback::TURN_INTERRUPTED.to_owned())));
    }
    // Only the executing host knows the active profile, layer provenance
    // and environment overrides, especially when routing to a daemon.
    let Some(guarded_roots) = cx
        .host()
        .runtime_context()
        .await
        .ok()
        .and_then(guarded_roots)
    else {
        record["route"] = json!("deny");
        record["rule"] = json!("unavailable_config_path");
        append(cx, session, record).await;
        return Some((
            Reject,
            Some(feedback::failed(
                "cannot locate the active Hya configuration",
            )),
        ));
    };
    let cx_route = RouteContext {
        workdir: workdir.clone(),
        guarded_roots,
    };
    let required = match route(action, &cx_route) {
        Route::Deny(text) => {
            record["route"] = json!("deny");
            append(cx, session, record).await;
            return Some((Reject, Some(text)));
        }
        Route::HumanOnly(reason) => {
            record["route"] = json!("human_only");
            record["rationale"] = json!(reason);
            append(cx, session, record).await;
            return None;
        }
        Route::FastAllow(rule) => {
            record["route"] = json!("fast_path");
            record["rule"] = json!(rule);
            append(cx, session, record).await;
            return Some((AllowOnce, None));
        }
        Route::Review(required) => required,
    };

    record["route"] = json!("review");
    record["required"] = json!(required);
    let settings = Config::load(cx).await.and_then(|config| {
        let model = config.reviewer(session_model.as_ref())?;
        Ok((config, model))
    });
    let (config, model) = match settings {
        Ok(settings) => settings,
        Err(reason) => {
            record["verdict"] = json!("fail");
            record["rule"] = json!("invalid_config");
            settle(cx, session, &mut breaker, BreakerInput::Failed, &mut record).await;
            append(cx, session, record).await;
            return Some((Reject, Some(feedback::failed(reason))));
        }
    };
    let workdir_text = workdir.as_ref().map(|p| p.display().to_string());
    let rendered = prompt::render(
        &ReviewInput {
            action: Some(action),
            transcript: &transcript,
            workdir: workdir_text.as_deref(),
            trusted_destinations: &config.trusted_destinations,
            required: &required,
        },
        Budgets::default(),
    );
    let Ok(rendered) = rendered else {
        record["verdict"] = json!("fail");
        record["rule"] = json!("action_too_large");
        settle(cx, session, &mut breaker, BreakerInput::Failed, &mut record).await;
        append(cx, session, record).await;
        return Some((
            Reject,
            Some(hya_auto_review_core::route::TOO_LARGE.to_owned()),
        ));
    };
    let request = ReviewRequest {
        effects: vec![PRIMARY_EFFECT.to_owned()],
        required: required.clone(),
        refs: rendered.refs.clone(),
        destination_trusted: hya_auto_review_core::route::names_trusted_destination(
            action,
            &config.trusted_destinations,
        ),
    };
    let screening = screen::eligible(&transcript, &required, Budgets::default());
    let (policy, initial_effort) = detail_policy(&required, screening);
    let full_prompt = screen::phase_message(&rendered.prompt, false, screening);
    let deadline = config
        .timeout_secs
        .map(Duration::from_secs)
        .unwrap_or(DEFAULT_TIMEOUT);
    let mut usage = Usage::default();
    let mut attempts = 0;
    if screening {
        record["screen"] = json!("pending");
    }
    let result = tokio::time::timeout(deadline, async {
        let mut last = Decision {
            verdict: Verdict::Fail,
            rule: "no_attempt".into(),
            risk: None,
            authorization: Default::default(),
            dropped_refs: Vec::new(),
            rationale: String::new(),
        };
        let mut repair_detail = false;
        while attempts < MAX_ATTEMPTS {
            attempts += 1;
            let quick = screening && attempts == 1;
            let (effort, text) = if quick {
                (
                    "none",
                    screen::phase_message(&rendered.prompt, true, screening),
                )
            } else {
                (
                    if attempts == 1 {
                        initial_effort
                    } else {
                        "high"
                    },
                    if repair_detail {
                        screen::retry_message(&full_prompt, &request.refs)
                    } else {
                        full_prompt.clone()
                    },
                )
            };
            match complete(
                cx,
                model.as_ref(),
                effort,
                if quick { screen::QUICK } else { policy },
                text,
            )
            .await
            {
                Ok((text, call_usage)) => {
                    usage.add(&call_usage);
                    if quick {
                        if let Some(decision) = screen::certificate(&text, &request) {
                            record["screen"] = json!("certified");
                            return decision;
                        }
                        record["screen"] = if text.trim() == "YES" {
                            json!("referred")
                        } else {
                            json!("malformed")
                        };
                        // Referral is not a denial or a retry. The full call still consumes
                        // an attempt and runs inside this same deadline.
                        continue;
                    }
                    last = screen::detail(&text, &request);
                    if last.verdict != Verdict::Fail {
                        return last;
                    }
                    repair_detail = true;
                }
                Err(err) => {
                    if quick {
                        record["screen"] = json!("unavailable");
                    }
                    last.rationale = format!("model call failed: {}", err.message);
                }
            }
            if attempts < MAX_ATTEMPTS {
                tokio::time::sleep(Duration::from_millis(200 << attempts)).await;
            }
        }
        last
    })
    .await;
    record["attempts"] = json!(attempts);
    record["usage"] = usage.to_json();
    let (decision, outcome) = match result {
        Err(_) => {
            record["verdict"] = json!("fail");
            record["rule"] = json!("timeout");
            (
                BreakerInput::Failed,
                (Reject, Some(feedback::TIMED_OUT.to_owned())),
            )
        }
        Ok(decision) => {
            record["decision"] = serde_json::to_value(&decision).unwrap_or(Value::Null);
            record["verdict"] = json!(match decision.verdict {
                Verdict::Allow => "allow",
                Verdict::Deny => "deny",
                Verdict::Fail => "fail",
            });
            match decision.verdict {
                Verdict::Allow => (BreakerInput::Allowed, (AllowOnce, None)),
                Verdict::Deny => (
                    BreakerInput::Denied,
                    (Reject, Some(feedback::denied(&decision))),
                ),
                Verdict::Fail => (
                    BreakerInput::Failed,
                    (Reject, Some(feedback::failed(&decision.rationale))),
                ),
            }
        }
    };
    record["latency_ms"] = json!(started.elapsed().as_millis() as u64);
    settle(cx, session, &mut breaker, decision, &mut record).await;
    append(cx, session, record).await;
    Some(outcome)
}

/// Fold the attempt into the breaker; on a trip, interrupt the turn.
async fn settle(
    cx: &CallContext<'_>,
    session: SessionId,
    breaker: &mut Breaker,
    input: BreakerInput,
    record: &mut Value,
) {
    record["breaker_input"] = json!(input);
    if let Some(trip) = breaker.apply(input) {
        let reason = feedback::interrupted(trip);
        record["trip"] = json!(trip);
        tracing::warn!(%session, %reason, "auto review interrupting turn");
        let _ = cx
            .host()
            .call(
                turn_runner::CANCEL_TURN,
                Packet::new(h::CancelTurnRequest {
                    session: session.to_string(),
                    reason: Some(reason),
                    turn_id: None,
                }),
            )
            .await;
    }
}

async fn append(cx: &CallContext<'_>, session: SessionId, payload: Value) {
    let mut packet = Packet::new(h::AppendExtensionEventRequest {
        session: session.to_string(),
        bundle: BUNDLE_ID.into(),
        kind: REVIEW_RECORDED.into(),
        payload: None,
        fence: None,
    });
    let Ok(body) = attach_json(&mut packet, &payload) else {
        return;
    };
    packet.message.payload = Some(body);
    if let Err(err) = cx
        .host()
        .call(session_store::APPEND_EXTENSION_EVENT, packet)
        .await
    {
        tracing::warn!(%session, error = %err.message, "auto review record not journaled");
    }
}

#[derive(Default)]
struct Usage {
    input: u64,
    output: u64,
    reasoning: u64,
    cache_read: u64,
    calls: u64,
}

impl Usage {
    fn add(&mut self, usage: &Option<w::TokenUsage>) {
        self.calls += 1;
        if let Some(u) = usage {
            self.input += u.input;
            self.output += u.output;
            self.reasoning += u.reasoning;
            self.cache_read += u.cache_read;
        }
    }

    fn to_json(&self) -> Value {
        json!({
            "calls": self.calls,
            "input": self.input,
            "output": self.output,
            "reasoning": self.reasoning,
            "cache_read": self.cache_read,
        })
    }
}

async fn complete(
    cx: &CallContext<'_>,
    model: Option<&ModelRef>,
    effort: &str,
    policy: &str,
    prompt_text: String,
) -> Result<(String, Option<w::TokenUsage>), CallError> {
    let mut request = hya_bundle_native_v3::session::model_prompt(
        model,
        Some(policy.to_owned()),
        prompt_text,
        MAX_OUTPUT_TOKENS,
        w::UsagePurpose::Unspecified,
    )?;
    request.message.reasoning_effort = Some(effort.to_owned());
    let reply = cx.host().call(model_caller::COMPLETE, request).await?;
    let text = match &reply.message.text_body {
        Some(reference) => {
            String::from_utf8_lossy(&reply.attachment(reference)?.bytes).into_owned()
        }
        None => reply.message.text.clone(),
    };
    Ok((text, reply.message.usage))
}

fn planned_action(
    request: &Packet<b::InterceptRequest, AttachmentData>,
    ask: Option<&b::PermissionAskInput>,
) -> Result<PlannedAction, CallError> {
    let Some(ask) = ask else {
        return Ok(PlannedAction {
            truncated: true,
            ..Default::default()
        });
    };
    let resource = ask.resource.clone().unwrap_or_default();
    let call = ask.call.clone().unwrap_or_default();
    let arguments = match &call.arguments {
        Some(_) => decode_body::<_, Value>(request, &call.arguments)?,
        None => None,
    };
    Ok(PlannedAction {
        tool: call.tool,
        action: ask
            .action
            .as_ref()
            .map(|a| a.name.to_ascii_lowercase())
            .unwrap_or_default(),
        resource_kind: resource.kind.to_ascii_lowercase(),
        resource: resource.identifier.unwrap_or_default(),
        path: resource
            .path
            .map(|bytes| decode_path(bytes).display().to_string()),
        arguments,
        truncated: ask.tool_input_truncated,
    })
}

/// Resolve a relative path against the session's working directory, then
/// resolve links where the path (or its parent, for new files) exists.
fn canonical(raw: &str, workdir: Option<&std::path::Path>) -> String {
    let path = PathBuf::from(raw);
    let path = match workdir {
        Some(base) if path.is_relative() => base.join(path),
        _ => path,
    };
    resolved_target(&path).unwrap_or(path).display().to_string()
}

fn resolved_target(path: &std::path::Path) -> Option<PathBuf> {
    std::fs::canonicalize(path).ok().or_else(|| {
        let parent = std::fs::canonicalize(path.parent()?).ok()?;
        Some(parent.join(path.file_name()?))
    })
}

async fn session_workdir(cx: &CallContext<'_>, session: SessionId) -> Option<PathBuf> {
    let reply = cx
        .host()
        .call(
            session_store::SESSION_METADATA,
            Packet::new(w::SessionRef {
                session: session.to_string(),
            }),
        )
        .await
        .ok()?;
    let workdir = decode_path(reply.message.metadata?.workdir?);
    Some(std::fs::canonicalize(&workdir).unwrap_or(workdir))
}

/// Protect the specific files, never their shared parent (possibly the project).
/// Missing or relative paths cannot safely identify the active configuration.
fn guarded_roots(context: w::RuntimeContext) -> Option<Vec<PathBuf>> {
    let env = |key: &str| {
        std::env::var_os(key)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    let home = env("HOME");
    let mut roots = Vec::new();
    // An edit target is canonicalized. Keep the selected spelling too for
    // commands and for writes that only supply a path in their arguments.
    if context.additional_config_files.is_empty() {
        return None;
    }
    let config = decode_path(context.config_file);
    let settings = config
        .with_file_name("bundles")
        .join(format!("{BUNDLE_ID}.toml"));
    let files = [
        config,
        decode_path(context.permissions_file),
        decode_path(context.models_file),
        settings,
    ];
    for path in files
        .into_iter()
        .chain(context.additional_config_files.into_iter().map(decode_path))
    {
        if !path.is_absolute() {
            return None;
        }
        if let Some(resolved) = resolved_target(&path) {
            roots.push(resolved);
        }
        roots.push(path);
    }
    roots.extend(env("HYA_HOME"));
    roots.extend(env("XDG_CONFIG_HOME").map(|p| p.join("hya")));
    roots.extend(env("XDG_DATA_HOME").map(|p| p.join("hya")));
    roots.extend(env("XDG_STATE_HOME").map(|p| p.join("hya")));
    if let Some(home) = home {
        roots.push(home.join(".config/hya"));
        roots.push(home.join(".local/share/hya"));
        roots.push(home.join(".local/state/hya"));
        roots.push(home.join(".hya"));
    }
    roots.sort();
    roots.dedup();
    Some(roots)
}

fn clip(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

hya_bus::export_native_bundle_v3!(AutoReview, id = "hya/auto-review", version = "0.1.1");

#[cfg(test)]
mod tests {
    use super::*;
    use hya_auto_review_core::Category::*;

    #[test]
    fn active_config_and_companions_are_human_only() -> Result<(), &'static str> {
        let mut runtime = w::RuntimeContext {
            config_file: b"/work/project/project.toml".to_vec(),
            permissions_file: b"/work/project/access.toml".to_vec(),
            ..Default::default()
        };
        assert!(guarded_roots(runtime.clone()).is_none());
        runtime.models_file = b"/work/project/profile/providers.toml".to_vec();
        assert!(guarded_roots(runtime.clone()).is_none());
        runtime.additional_config_files = vec![
            b"/work/project/profiles/ci.toml".to_vec(),
            b"/work/project/profiles/base.toml".to_vec(),
            b"/work/project/tool-priority.toml".to_vec(),
        ];
        let context = RouteContext {
            guarded_roots: guarded_roots(runtime).ok_or("absolute configuration paths required")?,
            workdir: Some("/work/project".into()),
        };
        let edit = |name: &str| PlannedAction {
            tool: "edit".into(),
            action: "edit".into(),
            path: Some(canonical(name, context.workdir.as_deref())),
            arguments: Some(json!({"path": name, "old": "a", "new": "b"})),
            ..Default::default()
        };
        for name in [
            "project.toml",
            "access.toml",
            "profile/providers.toml",
            "profiles/ci.toml",
            "profiles/base.toml",
            "tool-priority.toml",
            "bundles/hya/auto-review.toml",
        ] {
            assert!(
                matches!(route(&edit(name), &context), Route::HumanOnly(_)),
                "{name}"
            );
        }
        assert_eq!(
            route(&edit("other.toml"), &context),
            Route::FastAllow("project_edit")
        );
        Ok(())
    }

    #[test]
    fn reviewer_follows_session_or_explicit_pin() {
        let session = ModelRef::new("local/main#low");
        let mut config = Config::default();
        assert_eq!(
            config.reviewer(Some(&session)),
            Ok(Some(ModelRef::new("local/main")))
        );
        assert_eq!(config.reviewer(None), Ok(None));
        config.model = Some("mock/a/b".into());
        assert_eq!(
            config.reviewer(Some(&session)),
            Ok(Some(ModelRef::new("mock/a/b")))
        );
        for bad in ["", "/name", "provider/", "invalid", "m/x#high"] {
            config.model = Some(bad.to_owned());
            assert!(config.reviewer(Some(&session)).is_err());
        }
    }

    #[test]
    fn detail_policy_depends_on_mandatory_categories() {
        assert_eq!(detail_policy(&[], true), (screen::LEAN_POLICY, "high"));
        for category in [Destructive, Credential] {
            assert_eq!(
                detail_policy(&[category], false),
                (screen::LOCAL_POLICY, "low")
            );
        }
        for categories in [
            &[Egress][..],
            &[Egress, Credential],
            &[Egress, Destructive],
            &[Credential, Destructive],
        ] {
            assert_eq!(
                detail_policy(categories, false),
                (screen::LOCAL_POLICY, "none")
            );
        }
        for categories in [
            &[][..],
            &[Weakening],
            &[ControlPlane],
            &[Egress, Weakening],
            &[Egress, Credential, Destructive],
        ] {
            assert_eq!(detail_policy(categories, false), (screen::POLICY, "high"));
        }
    }
}
