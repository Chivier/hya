use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
};

use futures::future::BoxFuture;
pub use hya_domain::domain::SESSION_FENCE_CLAIMS;
use hya_domain::domain::{
    ActorClaim, AgentName, CallChainId, EffectCeiling, Envelope, Event, EventSeq, ExecutionMode,
    FinishCause, FinishReason, MAX_BUS_HOPS, Message, MessageId, ModelRef, MountPoint, OwnerRunId,
    PartId, ProjectChanges, ProjectId, Projection, SessionId, TokenUsage, ToolCallId, ToolName,
    ToolSchema, TurnId, UsagePurpose,
    bundle::{ApiMethod, Bundle, PreparedAgent},
    effects::EffectClass,
    tool_error::ToolError,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::{broadcast, mpsc};
use tokio_util::sync::CancellationToken;

use crate::tool::{Action, AskOutcome, Decision, PermissionToolCall, Resource};
pub use hya_model::provider::ProviderAccountCandidate;

pub const SIDECAR_LOST: &str = "sidecar lost";
pub const SHELL_COMMAND: &str = "!";

macro_rules! dto {
    ($($(#[$m:meta])* struct $n:ident { $($(#[$fm:meta])* $f:ident: $t:ty),* $(,)? })*) => {
        $(#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)] $(#[$m])* pub struct $n { $($(#[$fm])* pub $f: $t,)* })*
    };
}
macro_rules! define_hook_points {
    ($($v:ident => $w:literal),* $(,)?) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Ord, PartialOrd, Serialize, Deserialize)] #[serde(rename_all = "snake_case")] pub enum HookPoint { $($v),* }
        impl HookPoint {
            pub const ALL: [Self; 23] = [$(Self::$v),*];
            pub const fn name(self) -> &'static str { match self { $(Self::$v => $w),* } }
            pub fn from_name(n: &str) -> Option<Self> { Self::ALL.into_iter().find(|p| p.name() == n) }
        }
    };
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, thiserror::Error)]
#[serde(tag = "type", content = "detail", rename_all = "snake_case")]
pub enum HostError {
    #[error("not found: {0}")]
    NotFound(String),
    #[error("conflict: {0}")]
    Conflict(String),
    #[error("stale claim: {0}")]
    StaleClaim(String),
    #[error("invalid input: {0}")]
    InvalidInput(String),
    #[error("permission denied: {0}")]
    PermissionDenied(String),
    #[error("unavailable: {0}")]
    Unavailable(String),
    #[error("cancelled")]
    Cancelled,
    #[error("storage error: {0}")]
    Storage(String),
    #[error("internal host error: {0}")]
    Internal(String),
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnStart {
    #[default]
    Always,
    IfIdle,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", content = "detail", rename_all = "snake_case")]
pub enum TurnStatus {
    Idle,
    Running(TurnId),
    Completed,
    Cancelled,
    Failed(String),
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnRouteFailureClass {
    None,
    Transport,
    RateLimited,
    Server,
    UnknownModel,
    Auth,
    Incompatible,
    Http,
    Decode,
    Internal,
    Aborted,
    Cancelled,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum ModelStreamChunk {
    TextDelta(String),
    ReasoningDelta(String),
    ToolCall(ModelToolCall),
    Usage(TokenUsage),
    Finished(FinishReason),
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum NativeToolBeforeOutcome {
    Continue { input: Value },
    Veto { reason: String },
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum NativeToolResult {
    Ok { output: Value, time_ms: u64 },
    Err { message: String },
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum NativeToolAfterOutcome {
    Continue { result: NativeToolResult },
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum ToolVisibilityOutcome {
    Preserve,
    Hide { tools: Vec<String> },
    AllowOnly { tools: Vec<String> },
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NativeCompactionTrigger {
    Overflow,
    Proactive,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum NativeCompactionDecision {
    Proceed,
    Skip { reason: String },
    Replace { instructions: String },
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum NativeCommandBeforeOutcome {
    Continue { text: String },
    ExecuteUserTool { tool: String, input: Value },
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "phase", rename_all = "snake_case")]
pub enum HeadlessRunPhase {
    Start,
    TurnEnded { finish: FinishReason },
    End,
}
pub enum NativeTurnAdmitOutcome {
    Admit,
    Defer {
        until: tokio::sync::oneshot::Receiver<()>,
    },
    Refuse {
        reason: String,
    },
    Steer {
        message: String,
    },
}

impl From<ToolError> for HostError {
    fn from(e: ToolError) -> Self {
        match e {
            ToolError::Input(m) => Self::InvalidInput(m),
            ToolError::Permission(e) => Self::PermissionDenied(e.to_string()),
            ToolError::Cancelled => Self::Cancelled,
            ToolError::Overloaded(m) => Self::Unavailable(m),
            ToolError::Io(e) => Self::Storage(e.to_string()),
            ToolError::Json(e) => Self::InvalidInput(e.to_string()),
            ToolError::Diagnostic(failure) => {
                use hya_domain::domain::tool_error::FailureKind as K;
                match failure.kind() {
                    K::Input => Self::InvalidInput(failure.to_string()),
                    K::Io => Self::Storage(failure.to_string()),
                    K::Permission => Self::PermissionDenied(failure.to_string()),
                    K::Conflict => Self::Conflict(failure.to_string()),
                    K::Cancelled => Self::Cancelled,
                    K::Timeout | K::Network | K::Overloaded | K::Interrupted => {
                        Self::Unavailable(failure.to_string())
                    }
                    K::Execution | K::Internal | K::Unknown => Self::Internal(failure.to_string()),
                }
            }
            o => Self::Internal(o.to_string()),
        }
    }
}
impl From<HostError> for ToolError {
    fn from(e: HostError) -> Self {
        match e {
            HostError::InvalidInput(m) => Self::Input(m),
            HostError::Cancelled => Self::Cancelled,
            HostError::Unavailable(m) => Self::Overloaded(m),
            o => Self::Other(o.to_string()),
        }
    }
}
fn unavailable<T>(what: &str) -> Result<T, HostError> {
    Err(HostError::Unavailable(what.into()))
}

dto! {
    #[derive(Eq)] struct SessionSummaryMeta { session: SessionId, parent: Option<SessionId>, agent: Option<AgentName>, model: Option<ModelRef>, workdir: Option<String>, title: Option<String>, project: Option<ProjectId>, archived: bool, metadata: Value, event_count: u64 }
    #[derive(Eq)] struct BundleStateEntry { bundle: String, scope: String, key: String, value: Value, version: u64, updated_at_millis: i64 }
    #[derive(Eq)] struct BundleClaimRequest { bundle: String, resource_key: String, owner_id: String, ttl_millis: u64, metadata: Value }
    #[derive(Eq)] struct BundleClaimLease { bundle: String, resource_key: String, owner_id: String, epoch: u64, expires_at_millis: i64, metadata: Value }
    #[derive(Eq)] struct TurnSpawnRequest { parent: Option<SessionId>, agent: AgentName, model: Option<ModelRef>, workdir: Option<PathBuf>, title: Option<String>, prompt: String, metadata: Option<Value> }
    #[derive(Eq)] struct TurnOutcome { session: SessionId, turn_id: Option<TurnId>, message_id: Option<MessageId>, finish_reason: Option<FinishReason>, output_text: String, error: Option<String>, route_outcomes: Vec<TurnRouteOutcome> }
    #[derive(Eq)] struct TurnRouteOutcome { step: u32, candidate_index: u32, model: ModelRef, reasoning: String, failure_class: TurnRouteFailureClass }
    #[derive(Eq)] struct ModelCatalogEntry { provider_id: String, model_id: String, servable: bool, reasoning_variants: Vec<String> }
    #[derive(Eq)] struct ModelCatalogSnapshot { default_model: ModelRef, providers: Vec<String>, models: Vec<ModelCatalogEntry>, categories: BTreeMap<String, Vec<ModelRef>> }
    #[derive(Eq)] struct BundleApiInvocation { bundle: String, method: ApiMethod, session: Option<SessionId>, path: String, query: BTreeMap<String, String>, body: Value }
    #[derive(Eq)] struct ToolVisibilityInput { session: SessionId, agent: Option<AgentName>, candidate_tools: Vec<String>, #[serde(default)] interactive: bool, #[serde(default)] depth: u32 }
    #[derive(Eq)] struct ModelRouteEntry { model: ModelRef, reasoning: Option<String> } #[derive(Eq)] struct ResolvedModelRouteCandidate { model: ModelRef, reasoning: String } #[derive(Eq)] struct ResolvedModelRoute { candidates: Vec<ResolvedModelRouteCandidate>, selected_index: usize }
    #[derive(Eq)] struct AgentCallOptions { system: Option<String>, model: Option<ModelRef>, reasoning: Option<String> } #[derive(Eq)] struct BundleApiResult { status: u16, body: Value } #[derive(Eq)] struct ServiceHealth { healthy: bool, status: String, details: Option<Value> }
    #[derive(Eq)] struct NativeCompactionBeforeInput { session: SessionId, trigger: NativeCompactionTrigger, messages_token_estimate: usize } #[derive(Eq)] struct NativeCompactionAfterInput { session: SessionId, summary_tokens: usize }
    #[derive(Eq)] struct NativeSessionLifecycleInput { session: SessionId } #[derive(Eq)] struct NativeSessionCloseInput { session: SessionId } #[derive(Eq)] struct NativeSessionRestoreInput { session: SessionId }
    #[derive(Eq)] struct NativeCommandBeforeInput { session: SessionId, command: String, arguments: String, text: String } #[derive(Eq)] struct NativeMessageUserBeforeInput { session: SessionId, text: String }
    #[derive(Eq)] struct NativeTextCompleteInput { session: SessionId, message: MessageId, part: PartId, text: String } #[derive(Eq)] struct NativeTurnStopInput { session: SessionId, cause: FinishCause }
    #[derive(Eq)] struct NativeModelFallbackInput { session: SessionId, root_session: SessionId, agent: Option<AgentName>, message: MessageId, model: ModelRef, error_class: String, error_message: String, attempt: u32, tried: Vec<ModelRef> }
    #[derive(Eq)] struct NativeProviderAttemptError { error_class: String, http_status: Option<u32>, retry_after_secs: Option<u64>, message: String, attempt_id: String }
    #[derive(Eq)] struct NativeProviderAccountSelectInput { session: SessionId, root_session: SessionId, agent: Option<AgentName>, provider: String, model: String, attempt: u32, candidates: Vec<ProviderAccountCandidate>, tried_accounts: Vec<String>, last_error: Option<NativeProviderAttemptError> }
    #[derive(Eq)] struct NativeProviderAccountSelectOutcome { select_account: Option<String>, skip_same_account_retry: bool, pool_exhausted: bool }
    #[derive(Eq)] struct NativeProviderAttemptObservation { session: SessionId, root_session: SessionId, agent: Option<AgentName>, provider: String, model: String, account_id: String, outcome: String, http_status: Option<u32>, retry_after_secs: Option<u64>, latency_ms: u64, input_tokens: Option<u64>, output_tokens: Option<u64>, error_class: Option<String>, attempt_id: String }
    #[derive(Eq)] struct ProviderAccountProbeResult { ok: bool, http_status: Option<u32>, latency_ms: u64, error: Option<String> }
    #[derive(Eq)] struct NativeHeadlessRunInput { session: SessionId, phase: HeadlessRunPhase } #[derive(Eq, Default)] struct DriverReport { stdout: String, stderr: String, exit_code: i32 }
    /// A host model-plane call. `json_schema` is rejected (no structured-output support yet); `purpose` is accepted but not recorded, as this path records no usage.
    struct ModelCallRequest { model: Option<ModelRef>, system: Option<String>, messages: Vec<Message>, tools: Vec<ToolSchema>, temperature: Option<f32>, max_tokens: Option<u32>, reasoning_effort: Option<String>, json_schema: Option<Value>, purpose: Option<UsagePurpose> }
    struct ModelToolCall { id: ToolCallId, name: ToolName, arguments: Value }
    struct ModelCallResponse { model: ModelRef, text: String, reasoning: Option<String>, tool_calls: Vec<ModelToolCall>, finish_reason: FinishReason, usage: Option<TokenUsage> }
    struct NativeToolBeforeInput { session: SessionId, message: MessageId, call: ToolCallId, tool: String, input: Value }
    struct NativeToolAfterInput { session: SessionId, message: MessageId, call: ToolCallId, tool: String, input: Value, result: NativeToolResult, notices: bool, #[serde(default, skip_serializing_if = "Option::is_none")] running_jobs: Option<Vec<String>> }
    struct NativeChatParamsInput { session: SessionId, root_session: SessionId, agent: Option<AgentName>, message: MessageId, params: Value }
    struct DriverRequest { session: SessionId, agent: Option<AgentName>, model: Option<ModelRef>, workdir: PathBuf, args: Value }
}

#[derive(Clone, Copy, Debug)]
pub enum HostProcessKind {
    Server,
    Cli,
}

#[derive(Clone, Debug)]
pub struct HostRuntimeContext {
    pub profile: String,
    pub config_file: PathBuf,
    pub permissions_file: PathBuf,
    pub models_file: PathBuf,
    pub additional_config_files: Vec<PathBuf>,
    pub config_dir: PathBuf,
    pub state_dir: PathBuf,
    pub profile_state_dir: PathBuf,
    pub process_kind: HostProcessKind,
}

#[derive(Clone, Debug, Default)]
pub struct AppendBatch {
    pub fence: Option<ActorClaim>,
    pub expect: Vec<(SessionId, EventSeq)>,
    pub events: Vec<(SessionId, Event)>,
    pub acquire: Vec<BundleClaimRequest>,
    pub release: Vec<BundleClaimLease>,
}
#[derive(Clone, Debug)]
pub struct AppendedBatch {
    pub envelopes: Vec<Envelope>,
    pub acquired: Vec<BundleClaimLease>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TurnStartRequest {
    pub session: SessionId,
    pub prompt: Option<String>,
    pub agent: Option<AgentName>,
    pub model: Option<ModelRef>,
    pub system_override: Option<String>,
    pub metadata: Option<Value>,
    pub actor_claim: Option<ActorClaim>,
    pub guidance: Option<String>,
    pub route: Option<ResolvedModelRoute>,
    pub start: TurnStart,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScopeCatalogSnapshot {
    pub workdir: PathBuf,
    pub project_roots: Vec<PathBuf>,
    pub bundles: Vec<Bundle>,
    pub runtime_fingerprint: String,
    pub diagnostics: Vec<String>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NativePermissionApproveInput {
    pub session: SessionId,
    pub root_session: SessionId,
    pub agent: Option<AgentName>,
    pub mode: String,
    pub action: Action,
    pub resource: Resource,
    pub tool_call: Option<Arc<PermissionToolCall>>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NativeTurnAdmitInput {
    pub session: SessionId,
    pub root: SessionId,
    pub agent: Option<AgentName>,
    pub actor_claim: Option<ActorClaim>,
}

impl ResolvedModelRoute {
    getters! { pub fn selected -> Option<&ResolvedModelRouteCandidate>: |s| s.candidates.get(s.selected_index); }
}
impl ServiceHealth {
    pub fn healthy(s: impl Into<String>) -> Self {
        Self {
            healthy: true,
            status: s.into(),
            details: None,
        }
    }
    pub fn unhealthy(s: impl Into<String>) -> Self {
        Self {
            healthy: false,
            status: s.into(),
            details: None,
        }
    }
}

pub type TurnStarted =
    Box<dyn FnOnce(SessionId, TurnId) -> BoxFuture<'static, Result<(), HostError>> + Send>;

pub trait TurnAdmission: Send + Sync {
    fn admit(
        &self,
        turn_id: Option<TurnId>,
        cancel: CancellationToken,
    ) -> BoxFuture<'_, Result<Option<MessageId>, HostError>>;
}
/// A single unary driver operation over an exact business schema. This
/// request has no JSON or command-line representation. The host chooses
/// the session and keeps authority over all provider selection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BinaryDriverRequest {
    pub session: SessionId,
    /// SHA-256 of the agreed request and reply contract.
    pub schema_sha256: [u8; 32],
    pub payload: Vec<u8>,
    /// Absolute CLOCK_MONOTONIC deadline in nanoseconds. Zero inherits
    /// the current run's deadline, if any.
    pub deadline_mono_ns: u64,
}

/// Identity comes from host selection, never from consumer-supplied text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BinaryDriverReport {
    pub provider: String,
    pub revision: u32,
    pub payload: Vec<u8>,
}

pub trait NativeDriver: Send + Sync {
    fn name(&self) -> &str;
    fn run<'a>(
        &'a self,
        r: DriverRequest,
        c: CancellationToken,
    ) -> BoxFuture<'a, Result<DriverReport, HostError>>;

    /// Explicit opt-in. Never automatically retry through Run after an
    /// unsuccessful call, since the provider may already have executed.
    fn run_binary(
        &self,
        _request: BinaryDriverRequest,
        _cancel: CancellationToken,
    ) -> BoxFuture<'_, Result<BinaryDriverReport, HostError>> {
        Box::pin(async { Err(HostError::Unavailable("binary driver unavailable".into())) })
    }
}

define_hook_points! {
    ToolExecuteBefore => "tool.execute.before", ToolExecuteAfter => "tool.execute.after", ToolVisibility => "tool.visibility", CompactionBefore => "compaction.before", CompactionAfter => "compaction.after",
    SessionStart => "session.start", SessionEnd => "session.end", CommandExecuteBefore => "command.execute.before", MessageUserBefore => "message.user.before", TurnAdmit => "turn.admit",
    TextComplete => "experimental.text.complete", ChatParams => "chat.params", ModelFallback => "model.fallback", PermissionAsk => "permission.ask", PermissionApprove => "permission.approve",
    EventObserve => "event", TurnStop => "turn.stop", SessionClose => "session.close.before", HeadlessRun => "run.headless", SessionRestore => "session.restore", RuntimeRestored => "runtime.restored",
    ProviderSelectAccount => "provider.select_account", ProviderAttempt => "provider.attempt",
}

/// An actionable request in the host queue. Visibility is checked per caller.
#[derive(Debug, PartialEq)]
pub struct PendingInteraction {
    pub id: String,
    pub session: SessionId,
    pub kind: InteractionKind,
}
#[derive(Debug, PartialEq)]
pub enum InteractionKind {
    Permission {
        action: String,
        resource: String,
        always: Vec<String>,
        tool: Option<(String, Value)>,
        follower_count: u32,
        group: Option<Value>,
    },
    Question(Value),
}
/// Preserve absent or unknown responses until the host has checked scope.
#[derive(Debug, PartialEq)]
pub struct InteractionResponse {
    pub id: String,
    pub reply: Option<InteractionReply>,
}
#[derive(Debug, PartialEq)]
pub enum InteractionReply {
    Permission {
        choice: PermissionChoice,
        feedback: Option<String>,
    },
    Question {
        answers: Vec<Vec<String>>,
        rejected: bool,
    },
}
#[derive(Debug, PartialEq, Eq)]
pub enum PermissionChoice {
    Once,
    Always,
    Reject,
    Invalid,
}

pub mod ports;

/// Backwards-compatible facade for embedders and partial hosts. New services
/// should depend on the capabilities in [`ports`] individually.
pub trait HostRuntime: Send + Sync {
    fn runtime_owner_id(&self) -> Option<OwnerRunId> {
        None
    }
    fn drain_cause(&self) -> Option<FinishCause> {
        None
    }
    fn get_transient_state(
        &self,
        _: &str,
        _: SessionId,
        _: &str,
    ) -> Result<Option<Value>, HostError> {
        unavailable("transient state is unavailable")
    }
    fn set_transient_state(
        &self,
        _: &str,
        _: SessionId,
        _: &str,
        _: Option<Value>,
    ) -> Result<(), HostError> {
        unavailable("transient state is unavailable")
    }
    fn subscribe_transient_state(
        &self,
        _: &str,
        _: SessionId,
        _: &str,
    ) -> Result<tokio::sync::watch::Receiver<Option<Value>>, HostError> {
        unavailable("transient state is unavailable")
    }
    fn subscribe(&self) -> Result<broadcast::Receiver<Envelope>, HostError> {
        unavailable("event bus unavailable")
    }
    async_defaults! { HostError;
        fn session_exists(_s: SessionId) -> bool => Ok(false);
        fn read_events(_s: SessionId, _after: Option<EventSeq>, _lim: Option<usize>) -> Vec<Envelope> => Ok(Vec::new());
        fn append_events(_s: SessionId, _c: Option<ActorClaim>, _e: Vec<Event>) -> Vec<Envelope> => unavailable("session store unavailable");
        fn append_extension_event(_s: SessionId, _b: &'a str, _k: &'a str, _p: Value, _c: Option<ActorClaim>) -> Envelope => unavailable("session store unavailable");
        fn read_projection(_s: SessionId) -> Arc<Projection> => unavailable("session store unavailable");
        fn session_metadata(_s: SessionId) -> Option<SessionSummaryMeta> => Ok(None);
        fn find_sessions_with_extension(_b: &'a str, _k: &'a str) -> Vec<SessionId> => Ok(Vec::new());
        fn append_batch(_b: AppendBatch) -> AppendedBatch => unavailable("batch append is unavailable");
        fn project_changes(_p: ProjectId, _since: i64, _lim: usize, _ex: Option<SessionId>) -> ProjectChanges => unavailable("project changes are unavailable");
        fn allowed_workspace_roots() -> Vec<PathBuf> => Ok(Vec::new());
        fn get_state(_b: &'a str, _sc: &'a str, _k: &'a str) -> Option<BundleStateEntry> => Ok(None);
        fn put_state(_b: &'a str, _sc: &'a str, _k: &'a str, _v: Value, _ev: Option<u64>) -> BundleStateEntry => unavailable("bundle storage unavailable");
        fn acquire_claim(_r: BundleClaimRequest) -> BundleClaimLease => unavailable("bundle storage unavailable");
        fn renew_claim(_l: &'a BundleClaimLease, _t: u64) -> BundleClaimLease => unavailable("bundle storage unavailable");
        fn release_claim(_l: &'a BundleClaimLease) -> () => unavailable("bundle storage unavailable");
        fn read_claim(_b: &'a str, _k: &'a str) -> Option<BundleClaimLease> => Ok(None);
        fn list_claims(_b: &'a str) -> Vec<BundleClaimLease> => Ok(Vec::new());
        fn run_turn(_r: TurnStartRequest, _c: CancellationToken) -> TurnOutcome => unavailable("turn runner unavailable");
        fn stop_fenced_sidecar(_c: ActorClaim) -> () => Ok(());
        fn spawn_session_and_run(_r: TurnSpawnRequest, _c: CancellationToken) -> TurnOutcome => unavailable("turn runner unavailable");
        fn cancel_turn(_s: SessionId, _r: Option<String>, _turn_id: Option<String>) -> bool => unavailable("turn runner unavailable");
        fn turn_status(_s: SessionId) -> TurnStatus => Ok(TurnStatus::Idle);
        fn user_text(_s: SessionId, text: String) -> String => Ok(text);
        fn complete(_r: ModelCallRequest, _c: CancellationToken) -> ModelCallResponse => unavailable("model caller unavailable");
        fn stream(_r: ModelCallRequest, _c: CancellationToken) -> mpsc::Receiver<Result<ModelStreamChunk, HostError>> => unavailable("model caller unavailable");
        fn compact_window(_m: &'a ModelRef, _msgs: &'a [Message]) -> Option<String> => Ok(None);
        fn resolve_model_route(_e: &'a [ModelRouteEntry]) -> ResolvedModelRoute => unavailable("explicit model route resolution is unavailable in this runtime");
        fn model_catalog() -> ModelCatalogSnapshot => unavailable("model catalog snapshot is unavailable in this runtime");
        fn publish_extension(_s: SessionId, _b: &'a str, _k: &'a str, _p: Value) -> () => unavailable("event bus unavailable");
        fn get_agent(_n: &'a AgentName, _s: Option<SessionId>) -> Option<PreparedAgent> => Ok(None);
        fn get_bundle(_id: &'a str) -> Option<Bundle> => Ok(None);
        fn bundle_config(_id: &'a str) -> Value => Ok(Value::Null);
        fn global_config() -> Value => Ok(Value::Null);
        fn runtime_context() -> Option<HostRuntimeContext> => Ok(None);
        fn resolve_scope_catalog(_s: Option<SessionId>, _d: Option<&'a Path>) -> ScopeCatalogSnapshot => unavailable("scope catalog resolution is unavailable in this runtime");
        fn agent_call_options(_s: SessionId, _a: &'a AgentName) -> Option<AgentCallOptions> => unavailable("agent call options are unavailable in this runtime");
        fn authorize_agent_run(_s: SessionId, _c: &'a AgentName, _a: &'a AgentName) -> () => Ok(());
        fn authorize_permission(_a: Action, _r: Resource, _t: Option<&'a str>, _ro: bool) -> () => Err(HostError::PermissionDenied("permission authorization unavailable".into()));
        fn has_bundle(_id: &'a str) -> bool => Ok(false);
        fn invoke_bundle_api(_c: BundleApiInvocation) -> BundleApiResult => unavailable("extension registry unavailable");
        fn has_hook(_s: Option<SessionId>, _p: &'a str) -> bool => Ok(false);
        fn invoke_hook(_s: Option<SessionId>, _p: &'a str, _i: Value) -> Option<Value> => Ok(None);
        fn list_interactions(_bundle: &'a str, _session: Option<SessionId>) -> Vec<PendingInteraction> => Ok(Vec::new());
        fn respond_interaction(_bundle: &'a str, _request: InteractionResponse) -> () => unavailable("pending interactions unavailable");
        fn list_provider_accounts(_p: Option<&'a str>) -> Vec<(String, Vec<ProviderAccountCandidate>)> => unavailable("provider accounts unavailable");
        fn set_active_provider_account(_p: &'a str, _a: &'a str) -> ProviderAccountCandidate => unavailable("provider accounts unavailable");
        fn probe_provider_account(_p: &'a str, _a: &'a str) -> ProviderAccountProbeResult => unavailable("provider accounts unavailable");
    }
    fn run_bundle_turn<'a>(
        &'a self,
        _bundle: &'a str,
        req: TurnStartRequest,
        adm: Option<Arc<dyn TurnAdmission>>,
        _started: Option<TurnStarted>,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<TurnOutcome, HostError>> {
        match adm {
            Some(adm) => self.run_turn_with_admission(req, adm, cancel),
            None => self.run_turn(req, cancel),
        }
    }
    fn spawn_bundle_session_and_run<'a>(
        &'a self,
        _bundle: &'a str,
        req: TurnSpawnRequest,
        _started: Option<TurnStarted>,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<TurnOutcome, HostError>> {
        self.spawn_session_and_run(req, cancel)
    }
    fn run_turn_with_admission<'a>(
        &'a self,
        req: TurnStartRequest,
        adm: Arc<dyn TurnAdmission>,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<TurnOutcome, HostError>> {
        Box::pin(async move {
            if req.start == TurnStart::IfIdle
                && matches!(self.turn_status(req.session).await?, TurnStatus::Running(_))
            {
                return Err(HostError::Conflict(format!(
                    "session `{}` has an active turn",
                    req.session
                )));
            }
            if adm.admit(None, cancel.clone()).await?.is_none() {
                return Ok(TurnOutcome {
                    session: req.session,
                    turn_id: None,
                    message_id: None,
                    finish_reason: None,
                    output_text: String::new(),
                    error: None,
                    route_outcomes: Vec::new(),
                });
            }
            self.run_turn(req, cancel).await
        })
    }
}
pub struct NoHost;
impl HostRuntime for NoHost {}

/// One visited node along a bus invocation chain used for per-chain cycle detection.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CallChainHop {
    pub instance_id: u64,
    pub bundle_id: String,
    pub mount_point: MountPoint,
    pub stack_cursor: u32,
}

/// Cross-adapter invocation envelope carried across Native, ProcessBus, Builtin, and Static mounts.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct BusCallEnvelope {
    pub call_chain_id: CallChainId,
    pub hops: Vec<CallChainHop>,
    pub session: Option<SessionId>,
    pub mount_point: MountPoint,
    pub stack_cursor: u32,
    pub mode: ExecutionMode,
    pub deadline_mono_ns: u64,
    pub effect_ceiling: Option<EffectCeiling>,
    pub write_fence: Vec<PathBuf>,
}

impl BusCallEnvelope {
    #[must_use]
    pub fn new_root(
        mount_point: MountPoint,
        mode: ExecutionMode,
        session: Option<SessionId>,
        deadline_mono_ns: u64,
    ) -> Self {
        Self {
            call_chain_id: CallChainId::new(),
            hops: Vec::new(),
            session,
            mount_point,
            stack_cursor: 0,
            mode,
            deadline_mono_ns,
            effect_ceiling: None,
            write_fence: Vec::new(),
        }
    }

    #[must_use]
    pub fn hop_count(&self) -> usize {
        self.hops.len()
    }

    #[must_use]
    pub fn contains_cycle(&self, instance_id: u64, mount_point: &MountPoint) -> bool {
        self.hops
            .iter()
            .any(|hop| hop.instance_id == instance_id && hop.mount_point == *mount_point)
    }

    /// Advance this call chain into a new hop, enforcing cycle detection and [`MAX_BUS_HOPS`].
    pub fn advance_hop(
        &self,
        instance_id: u64,
        bundle_id: impl Into<String>,
        mount_point: MountPoint,
        mode: ExecutionMode,
        stack_cursor: u32,
    ) -> Result<Self, HostError> {
        if self.hops.len() >= usize::from(MAX_BUS_HOPS) {
            return Err(HostError::Unavailable(format!(
                "bus call chain {} exceeded max hop limit ({MAX_BUS_HOPS})",
                self.call_chain_id
            )));
        }
        if self.contains_cycle(instance_id, &mount_point) {
            return Err(HostError::Unavailable(format!(
                "bus call chain {} detected cycle at `{mount_point}` (instance {instance_id})",
                self.call_chain_id
            )));
        }
        let mut next = self.clone();
        next.hops.push(CallChainHop {
            instance_id,
            bundle_id: bundle_id.into(),
            mount_point: mount_point.clone(),
            stack_cursor,
        });
        next.mount_point = mount_point;
        next.mode = mode;
        next.stack_cursor = stack_cursor;
        Ok(next)
    }

    /// Advance one slot down an `ExclusiveStack` for `bus::invoke_next`, inheriting
    /// `call_chain_id`, `session`, `deadline_mono_ns`, `effect_ceiling`, and `write_fence`.
    pub fn advance_next(
        &self,
        next_instance_id: u64,
        next_bundle_id: impl Into<String>,
    ) -> Result<Self, HostError> {
        let next_cursor = self
            .stack_cursor
            .checked_add(1)
            .ok_or_else(|| HostError::Unavailable("exclusive stack cursor overflow".into()))?;
        self.advance_hop(
            next_instance_id,
            next_bundle_id,
            self.mount_point.clone(),
            self.mode,
            next_cursor,
        )
    }

    #[must_use]
    pub fn allows_effect(&self, class: EffectClass) -> bool {
        self.effect_ceiling
            .is_none_or(|ceiling| ceiling.allows(class))
    }

    #[must_use]
    pub fn allows_write_path(&self, path: &Path) -> bool {
        self.write_fence.is_empty()
            || self
                .write_fence
                .iter()
                .any(|allowed| path.starts_with(allowed))
    }
}

/// One framed payload sent across a bidirectional bus stream bridge.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct BusStreamFrame {
    pub seq: u64,
    pub flags: u32,
    pub payload: Vec<u8>,
}

/// Negotiated backpressure and capacity bounds for opening a bridged bus stream.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct BusStreamOpenConfig {
    pub delivery_class: u32,
    pub initial_credit: u32,
    pub session_byte_cap: u64,
    pub global_byte_cap: u64,
    pub metadata: Vec<u8>,
}

/// One end of a bridged bidirectional bus stream (Native Slab Conduit or ProcessBus JSON-RPC).
pub trait BusStreamEndpoint: Send + Sync {
    fn stream_id(&self) -> u64;
    fn send(&self, frame: BusStreamFrame) -> BoxFuture<'_, Result<(), HostError>>;
    fn recv(&self) -> BoxFuture<'_, Result<Option<BusStreamFrame>, HostError>>;
    fn grant_credit(&self, credit: u32) -> BoxFuture<'_, Result<(), HostError>>;
    fn close(&self, code: u32, reason: Option<String>) -> BoxFuture<'_, Result<(), HostError>>;
}

/// Adapter-agnostic bridge for opening bidirectional streams across Native and ProcessBus runtimes.
pub trait BusStreamBridge: Send + Sync {
    fn open_stream(
        &self,
        envelope: BusCallEnvelope,
        config: BusStreamOpenConfig,
        cancel: CancellationToken,
    ) -> BoxFuture<'_, Result<Arc<dyn BusStreamEndpoint>, HostError>>;
}

/// Result of a unary bus mount invocation, including host-minted prepared extension events.
#[derive(Clone, Debug, PartialEq)]
pub struct BusInvokeOutcome {
    pub provider: String,
    pub payload: Vec<u8>,
    pub prepared_events: Vec<(SessionId, Event)>,
}

/// Adapter-agnostic dispatcher for unified mount invocation and `invoke_next` stack delegation.
pub trait BusMountDispatcher: Send + Sync {
    fn invoke_mount(
        &self,
        envelope: BusCallEnvelope,
        payload: Vec<u8>,
        cancel: CancellationToken,
    ) -> BoxFuture<'_, Result<BusInvokeOutcome, HostError>>;

    fn invoke_next(
        &self,
        envelope: BusCallEnvelope,
        payload: Vec<u8>,
        cancel: CancellationToken,
    ) -> BoxFuture<'_, Result<BusInvokeOutcome, HostError>>;
}

pub trait NativeHook: Send + Sync {
    /// Consult the ask hook with the active agent and a possible deferred expiry.
    fn permission_ask_with_expiry<'a>(
        &'a self,
        session: Option<SessionId>,
        _agent: Option<&'a str>,
        _call: Option<&'a PermissionToolCall>,
        action: Action,
        resource: &'a Resource,
    ) -> BoxFuture<'a, Result<AskOutcome, HostError>> {
        Box::pin(async move { Ok((self.permission_ask(session, action, resource).await?, None)) })
    }
    fn id(&self) -> &str;
    fn hook_points(&self) -> &[HookPoint];
    fn declared_points(&self) -> &[String] {
        &[]
    }
    fn is_healthy(&self) -> bool {
        true
    }
    fn permission_identity(&self) -> Option<[u8; 32]> {
        None
    }
    /// Clear any per-session host-side cache entries when a session ends,
    /// independent of whether the hook explicitly subscribes to `session.end`.
    fn evict_session(&self, _session: SessionId) {}
    fn on_event(&self, _: &Envelope) {}
    async_defaults! { HostError;
        fn tool_execute_before(i: NativeToolBeforeInput) -> NativeToolBeforeOutcome => Ok(NativeToolBeforeOutcome::Continue { input: i.input });
        fn tool_execute_after(i: NativeToolAfterInput) -> NativeToolAfterOutcome => Ok(NativeToolAfterOutcome::Continue { result: i.result });
        fn tool_visibility(_i: ToolVisibilityInput) -> ToolVisibilityOutcome => Ok(ToolVisibilityOutcome::Preserve);
        fn compaction_before(_i: NativeCompactionBeforeInput) -> NativeCompactionDecision => Ok(NativeCompactionDecision::Proceed);
        fn compaction_after(_i: NativeCompactionAfterInput) -> () => Ok(());
        fn session_start(_i: NativeSessionLifecycleInput) -> () => Ok(());
        fn session_end(_i: NativeSessionLifecycleInput) -> () => Ok(());
        fn command_execute_before(i: NativeCommandBeforeInput) -> NativeCommandBeforeOutcome => Ok(NativeCommandBeforeOutcome::Continue { text: i.text });
        fn message_user_before(i: NativeMessageUserBeforeInput) -> String => Ok(i.text);
        fn turn_admit(_i: NativeTurnAdmitInput) -> NativeTurnAdmitOutcome => Ok(NativeTurnAdmitOutcome::Admit);
        fn text_complete(i: NativeTextCompleteInput) -> String => Ok(i.text);
        fn chat_params(i: NativeChatParamsInput) -> Value => Ok(i.params);
        fn model_fallback(_i: NativeModelFallbackInput) -> Option<ModelRef> => Ok(None);
        fn permission_ask(_s: Option<SessionId>, _a: Action, _r: &'a Resource) -> Option<Decision> => Ok(None);
        fn permission_approve(_i: NativePermissionApproveInput) -> Option<Decision> => Ok(None);
        fn invoke_declared(_p: &'a str, _i: Value) -> Option<Value> => Ok(None);
        fn turn_stop(_i: NativeTurnStopInput) -> bool => Ok(false);
        fn session_close(_i: NativeSessionCloseInput) -> () => Ok(());
        fn headless_run(_i: NativeHeadlessRunInput) -> Option<String> => Ok(None);
        fn session_restore(_i: NativeSessionRestoreInput) -> Option<String> => Ok(None);
        fn runtime_restored() -> () => Ok(());
        fn provider_select_account(_i: NativeProviderAccountSelectInput) -> Option<NativeProviderAccountSelectOutcome> => Ok(None);
        fn provider_attempt(_i: NativeProviderAttemptObservation) -> () => Ok(());
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use hya_domain::domain::tool_error::{FailureKind as K, ToolFailure};

    #[test]
    fn diagnostic_categories_survive_host_conversion() {
        for (kind, expected) in [
            (K::Input, HostError::InvalidInput("detail".into())),
            (K::Io, HostError::Storage("detail".into())),
            (K::Permission, HostError::PermissionDenied("detail".into())),
            (K::Conflict, HostError::Conflict("detail".into())),
            (K::Cancelled, HostError::Cancelled),
            (K::Timeout, HostError::Unavailable("detail".into())),
            (K::Network, HostError::Unavailable("detail".into())),
            (K::Overloaded, HostError::Unavailable("detail".into())),
            (K::Interrupted, HostError::Unavailable("detail".into())),
            (K::Execution, HostError::Internal("detail".into())),
            (K::Internal, HostError::Internal("detail".into())),
            (K::Unknown, HostError::Internal("detail".into())),
        ] {
            let error = ToolError::from(ToolFailure::new(kind, "TEST", "detail"));
            assert_eq!(HostError::from(error), expected, "{kind:?}");
        }
    }

    #[test]
    fn bus_call_envelope_enforces_cycles_hop_cap_and_write_fence() {
        let point = MountPoint::parse("hya.tool/read").unwrap();
        let mut env = BusCallEnvelope::new_root(point.clone(), ExecutionMode::Scoped, None, 1234);
        env.effect_ceiling = Some(EffectCeiling::read_only());
        env.write_fence = vec![PathBuf::from("/workspace/a")];

        assert!(env.allows_effect(EffectClass::ReadOnly));
        assert!(!env.allows_effect(EffectClass::WorkspaceWrite));
        assert!(env.allows_write_path(Path::new("/workspace/a/file.rs")));
        assert!(!env.allows_write_path(Path::new("/workspace/b/file.rs")));

        let hop1 = env
            .advance_hop(
                10,
                "acme/decorator",
                point.clone(),
                ExecutionMode::Scoped,
                0,
            )
            .unwrap();
        assert_eq!(hop1.hop_count(), 1);
        assert!(matches!(
            hop1.advance_hop(
                10,
                "acme/decorator",
                point.clone(),
                ExecutionMode::Scoped,
                0
            ),
            Err(HostError::Unavailable(_))
        ));

        let next = hop1.advance_next(11, "builtin").unwrap();
        assert_eq!(next.stack_cursor, 1);
        assert_eq!(next.call_chain_id, env.call_chain_id);
        assert_eq!(next.deadline_mono_ns, 1234);
        assert_eq!(next.effect_ceiling, env.effect_ceiling);
        assert_eq!(next.write_fence, env.write_fence);

        let mut deep = BusCallEnvelope::new_root(point.clone(), ExecutionMode::Pure, None, 0);
        for i in 0..u64::from(MAX_BUS_HOPS) {
            deep = deep
                .advance_hop(
                    i + 1,
                    format!("acme/b{i}"),
                    point.clone(),
                    ExecutionMode::Pure,
                    0,
                )
                .unwrap();
        }
        assert!(matches!(
            deep.advance_hop(99, "acme/overflow", point, ExecutionMode::Pure, 0),
            Err(HostError::Unavailable(_))
        ));
    }
}
