//! Domain values exchanged between the team supervisor and its host RPC client.

use async_trait::async_trait;
use hya_bus::bundle::{ApiMethod, ApiScope, PreparedAgent};
use hya_bus::{
    ActorClaim, AgentName, Envelope, Event, EventSeq, FinishCause, FinishReason, Message,
    MessageId, ModelRef, OwnerRunId, ProjectId, Projection, SessionId, TokenUsage, ToolCallId,
    ToolName, ToolSchema, UsagePurpose,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{collections::BTreeMap, sync::Arc};
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

pub use hya_bus::SESSION_FENCE_CLAIMS;

/// Lightweight metadata summary for a persisted session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSummaryMeta {
    /// Session identifier.
    pub session: SessionId,
    /// Parent session id when spawned as a child session.
    pub parent: Option<SessionId>,
    /// Bound agent id, if known.
    pub agent: Option<AgentName>,
    /// Bound model reference, if known.
    pub model: Option<ModelRef>,
    /// Session working directory.
    pub workdir: Option<String>,
    /// Display title, if set.
    pub title: Option<String>,
    /// Owning project id, if any.
    pub project: Option<ProjectId>,
    /// Whether the session is archived.
    pub archived: bool,
    /// Arbitrary session metadata JSON.
    pub metadata: Value,
    /// Number of durable events currently recorded for this session.
    pub event_count: u64,
}

/// Filter parameters for listing sessions through [`HostSessionStore`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionListFilter {
    /// Restrict to direct children of `parent`.
    pub parent: Option<SessionId>,
    /// Restrict to sessions belonging to `project`.
    pub project: Option<ProjectId>,
    /// Include archived sessions when `true`.
    pub include_archived: bool,
    /// Optional maximum number of sessions to return.
    pub limit: Option<usize>,
}

/// One atomic write of [`HostSessionStore::append_batch`]: events across
/// session logs, with the leases taken and released in the same transaction.
#[derive(Clone, Debug, Default)]
pub struct AppendBatch {
    /// The session fence the batch commits under, as for `run_turn`.
    pub fence: Option<ActorClaim>,
    /// `(session, seq)` pairs each log must still end at (`0` for an empty log).
    pub expect: Vec<(SessionId, EventSeq)>,
    /// Events, each appended to its own session's log, in order.
    pub events: Vec<(SessionId, Event)>,
    /// Host grants for foreign events in this batch.
    pub prepared: Vec<(SessionId, Event, hya_bus::wire::PreparedEventCapability)>,
    /// Leases taken as [`HostBundleStorage::acquire_claim`] takes them.
    pub acquire: Vec<BundleClaimRequest>,
    /// Leases released as [`HostBundleStorage::release_claim`] releases them.
    pub release: Vec<BundleClaimLease>,
}

/// What a committed [`AppendBatch`] wrote.
#[derive(Clone, Debug)]
pub struct AppendedBatch {
    /// The appended envelopes, in order.
    pub envelopes: Vec<Envelope>,
    /// The leases `acquire` took, in its order.
    pub acquired: Vec<BundleClaimLease>,
}

/// One key-value entry stored in the host's `bundle_state` table.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BundleStateEntry {
    /// Owning bundle identity (e.g. `hya/multi-agent`).
    pub bundle: String,
    /// Logical scope key (e.g. `global`, `session:<id>`, `project:<id>`).
    pub scope: String,
    /// Entry key within `(bundle, scope)`.
    pub key: String,
    /// JSON value payload.
    pub value: Value,
    /// Monotonic optimistic-concurrency version counter.
    pub version: u64,
    /// Last update timestamp in Unix epoch milliseconds.
    pub updated_at_millis: i64,
}

/// Request to acquire or take over a fenced lease in `bundle_claim`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BundleClaimRequest {
    /// Owning bundle identity.
    pub bundle: String,
    /// Unique resource key within `bundle`.
    pub resource_key: String,
    /// Logical owner identifier acquiring the claim.
    pub owner_id: String,
    /// Requested lease duration in milliseconds.
    pub ttl_millis: u64,
    /// Optional metadata stored with the lease.
    pub metadata: Value,
}

/// Active lease returned by `bundle_claim` acquisition or renewal.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BundleClaimLease {
    /// Owning bundle identity.
    pub bundle: String,
    /// Claimed resource key.
    pub resource_key: String,
    /// Current owner identifier.
    pub owner_id: String,
    /// Monotonic fencing epoch incremented on each acquisition.
    pub epoch: u64,
    /// Expiration timestamp in Unix epoch milliseconds.
    pub expires_at_millis: i64,
    /// Metadata attached to the lease.
    pub metadata: Value,
}

/// The [`HostError::Unavailable`] message of a fenced turn whose sidecar was lost.
pub const SIDECAR_LOST: &str = "sidecar lost";

/// Request to execute a single turn on an existing session.
///
/// A fenced turn (`actor_claim: Some`) runs as a child of its parent's
/// binding (a session without a parent is [`HostError::InvalidInput`]): the
/// fence is a `hya/multi-agent` claim keyed by the session id, and the host
/// admits the prompt under it, resolves the agent, its system prompt, roster, and
/// resource policy from the parent, re-validates the fence before each round
/// and before opening each stream, fences every append, and keeps one
/// sidecar for the session from its first fenced turn until the fence is
/// released or the process stops. A lost sidecar fails the running turn with
/// [`HostError::Unavailable`]`(`[`SIDECAR_LOST`]`)`. An unfenced turn binds
/// the session itself and starts a sidecar per turn.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TurnStartRequest {
    /// Target session id.
    pub session: SessionId,
    /// User/directive prompt admitted before the turn; `None` runs on the
    /// log tail the caller appended.
    pub prompt: Option<String>,
    /// Agent the turn runs as. The host runs every turn as the session's own
    /// agent and refuses any other name with [`HostError::InvalidInput`].
    pub agent: Option<AgentName>,
    /// Optional model override for this turn.
    pub model: Option<ModelRef>,
    /// Optional system prompt addendum or override.
    pub system_override: Option<String>,
    /// Optional turn metadata payload.
    pub metadata: Option<Value>,
    /// Optional actor claim fencing this turn.
    pub actor_claim: Option<ActorClaim>,
    /// Guidance layer composed into the system prompt for this turn.
    pub guidance: Option<String>,
    /// Explicit model route resolved with [`HostModelCaller::resolve_model_route`].
    pub route: Option<ResolvedModelRoute>,
    /// Whether the turn queues behind an active turn or starts only when idle.
    pub start: TurnStart,
}

/// How [`HostTurnRunner::run_turn`] takes the session's single turn lease.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnStart {
    /// Wait for an active turn to end, then run.
    #[default]
    Always,
    /// Take the lease atomically, or return [`HostError::Conflict`] without
    /// admitting the prompt when a turn is active; `run_turn` returns
    /// `Conflict` for no other reason.
    IfIdle,
}

/// Terminal outcome of a driven turn.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnOutcome {
    /// Session that ran the turn.
    pub session: SessionId,
    /// Produced assistant message id, if any.
    pub message_id: Option<MessageId>,
    /// Terminal finish reason, if completed.
    pub finish_reason: Option<FinishReason>,
    /// Final visible assistant text produced by the turn.
    pub output_text: String,
    /// Error message when the turn failed.
    pub error: Option<String>,
    /// Attempts of the request's explicit route finalized during the turn,
    /// in order; empty without a route.
    pub route_outcomes: Vec<TurnRouteOutcome>,
}

/// Live execution status of a session's turn loop.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", content = "detail", rename_all = "snake_case")]
pub enum TurnStatus {
    /// Session is idle with no active turn.
    Idle,
    /// A turn is currently running.
    Running,
    /// Last turn completed cleanly.
    Completed,
    /// Last turn was cancelled.
    Cancelled,
    /// Last turn failed with a diagnostic.
    Failed(String),
}

/// Failure classification recorded when an explicit turn model route advances or fails.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnRouteFailureClass {
    /// Selected candidate succeeded with no failure.
    None,
    /// Retryable transport failure before a stream was established.
    Transport,
    /// Upstream rate limiting (`429`) before a stream was established.
    RateLimited,
    /// Retryable upstream server error (`5xx` or overloaded).
    Server,
    /// No provider route claimed the candidate model.
    UnknownModel,
    /// Authentication or authorization failure.
    Auth,
    /// Provider capability or request incompatibility.
    Incompatible,
    /// Non-retryable HTTP/provider response failure.
    Http,
    /// Malformed or truncated provider stream.
    Decode,
    /// Internal invariant, store, or claim failure after an attempt started.
    Internal,
    /// Sidecar loss or task abort after an attempt started.
    Aborted,
    /// Explicit cancellation.
    Cancelled,
}

/// One host-validated candidate in a resolved explicit model route.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedModelRouteCandidate {
    /// Base model reference.
    pub model: ModelRef,
    /// Canonical reasoning effort string (e.g. `"off"`, `"medium"`, `"high"`).
    pub reasoning: String,
}

/// Ordered explicit model route validated against the host's provider router.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedModelRoute {
    /// Full declaration-order candidates.
    pub candidates: Vec<ResolvedModelRouteCandidate>,
    /// Index of the first routable candidate at admission time.
    pub selected_index: usize,
}

/// One finalized candidate attempt outcome emitted during a routed turn.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnRouteOutcome {
    /// Zero-based stream-group step within the activation.
    pub step: u32,
    /// Zero-based index into [`ResolvedModelRoute::candidates`].
    pub candidate_index: u32,
    /// Model reference that handled or terminated the stream group.
    pub model: ModelRef,
    /// Canonical reasoning effort applied to that candidate.
    pub reasoning: String,
    /// Failure class causing a fallback advance or terminal failure, if any.
    pub failure_class: TurnRouteFailureClass,
}

/// Bundle-owned admission step executed by
/// [`HostTurnRunner::run_turn_with_admission`] under the session's turn lease
/// and after any fenced sidecar reaches readiness, right before the turn loop
/// starts.
#[async_trait]
pub trait TurnAdmission: Send + Sync {
    /// Persist the turn's prompt and state transitions under the active lease
    /// and ready sidecar. Returning `Ok(None)` skips the turn cleanly without
    /// running a model round.
    async fn admit(&self) -> Result<Option<MessageId>, HostError>;
}

/// Model completion request routed through the host's configured providers.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ModelCallRequest {
    /// Target model reference (`None` uses the runtime default).
    pub model: Option<ModelRef>,
    /// Optional system prompt text.
    pub system: Option<String>,
    /// Conversation messages to send.
    pub messages: Vec<Message>,
    /// Optional tool schemas advertised to the model.
    pub tools: Vec<ToolSchema>,
    /// Optional sampling temperature.
    pub temperature: Option<f32>,
    /// Optional maximum output token limit.
    pub max_tokens: Option<u32>,
    /// Optional reasoning effort label.
    pub reasoning_effort: Option<String>,
    /// Optional JSON schema constraining structured output.
    pub json_schema: Option<Value>,
    /// Optional billing/accounting purpose tag.
    pub purpose: Option<UsagePurpose>,
}

/// Completed non-streaming model response.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ModelCallResponse {
    /// Resolved serving model reference.
    pub model: ModelRef,
    /// Assistant visible text.
    pub text: String,
    /// Optional reasoning text, when returned by the route.
    pub reasoning: Option<String>,
    /// Tool calls emitted by the model.
    pub tool_calls: Vec<ModelToolCall>,
    /// Terminal finish reason.
    pub finish_reason: FinishReason,
    /// Token usage metrics, when reported.
    pub usage: Option<TokenUsage>,
}

/// A tool call emitted by a model completion.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ModelToolCall {
    /// Provider tool call identifier.
    pub id: ToolCallId,
    /// Requested canonical tool name.
    pub name: ToolName,
    /// Parsed JSON arguments object.
    pub arguments: Value,
}

/// One model entry in [`ModelCatalogSnapshot`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelCatalogEntry {
    /// Owning provider identifier.
    pub provider_id: String,
    /// Provider-local model identifier.
    pub model_id: String,
    /// Whether the exact `provider_id/model_id` is currently servable.
    pub servable: bool,
    /// Advertised reasoning effort variant labels (empty when unadvertised).
    pub reasoning_variants: Vec<String>,
}

/// Read-only snapshot of configured models, providers, and logical model
/// categories for bundle-owned model selection policies.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelCatalogSnapshot {
    /// Process default model reference.
    pub default_model: ModelRef,
    /// Configured provider (vendor) identifiers.
    pub providers: Vec<String>,
    /// Catalog models in stable order.
    pub models: Vec<ModelCatalogEntry>,
    /// Configured model categories mapped to ordered failover candidate lists.
    pub categories: BTreeMap<String, Vec<ModelRef>>,
}

/// Call options of an agent for a one-off model call made in a session
/// ([`HostCatalogReader::agent_call_options`]).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentCallOptions {
    /// The agent's prepared prompt, as the call's system prompt.
    pub system: Option<String>,
    /// The agent's effective model: its configured model or category, else
    /// its eligible remembered preference. `None` leaves the choice to the
    /// caller.
    pub model: Option<ModelRef>,
    /// The agent's reasoning effort label.
    pub reasoning: Option<String>,
}

/// Request parameters for invoking a bundle API endpoint through the host.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BundleApiInvocation {
    /// Target bundle id.
    pub bundle: String,
    /// HTTP method.
    pub method: ApiMethod,
    /// Optional session scope.
    pub session: Option<SessionId>,
    /// Request path below the bundle mount.
    pub path: String,
    /// Query parameters.
    pub query: BTreeMap<String, String>,
    /// JSON request body (`Value::Null` when absent).
    pub body: Value,
}

/// Result returned by invoking a bundle API endpoint through the host.
#[derive(Clone, Debug)]
pub struct BundleApiResult {
    /// Host-minted grants for prepared foreign extension events.
    pub prepared: Vec<(SessionId, Event, hya_bus::wire::PreparedEventCapability)>,
    /// HTTP-style status code (`200..=599`).
    pub status: u16,
    /// JSON response body.
    pub body: Value,
}

impl ResolvedModelRoute {
    /// Return the candidate selected at admission time.
    #[must_use]
    pub fn selected(&self) -> Option<&ResolvedModelRouteCandidate> {
        self.candidates.get(self.selected_index)
    }
}

/// Endpoint metadata declared by a [`NativeBundleApiHandler`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeApiEndpoint {
    /// Endpoint identifier matching the bundle manifest `apis:` entry.
    pub id: String,
    /// HTTP method.
    pub method: ApiMethod,
    /// Mount scope (`session` or `global`).
    pub scope: ApiScope,
    /// Path template relative to the bundle mount (e.g. `"/runs/{id}"`).
    pub path: String,
    /// Optional human-readable description.
    pub description: String,
}

/// Routed bundle API request delivered to a [`NativeBundleApiHandler`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct NativeBundleApiRequest {
    /// Matched endpoint id.
    pub api: String,
    /// HTTP method.
    pub method: ApiMethod,
    /// Mount scope (`session` or `global`).
    pub scope: ApiScope,
    /// Concrete request path below the bundle mount.
    pub path: String,
    /// Path template parameters extracted from `path`.
    pub path_params: BTreeMap<String, String>,
    /// Query string parameters.
    pub query: BTreeMap<String, String>,
    /// JSON request body (`Value::Null` when absent).
    pub body: Value,
    /// Bound session id for session-scoped endpoints.
    pub session: Option<SessionId>,
}

/// Response returned by the supervisor BundleApi.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct NativeBundleApiReply {
    /// HTTP status code (`200..=599`).
    pub status: u16,
    /// JSON response body (`Value::Null` for empty responses).
    pub body: Value,
}

/// Input passed to `tool.visibility` native hooks.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolVisibilityInput {
    /// Session preparing a turn.
    pub session: SessionId,
    /// Bound agent name for the turn, if known.
    pub agent: Option<AgentName>,
    /// Candidate tool names before visibility filtering.
    pub candidate_tools: Vec<String>,
    /// Whether an interactive user-question channel is currently connected.
    #[serde(default)]
    pub interactive: bool,
    /// Number of parent links between the session and its tree root.
    #[serde(default)]
    pub depth: u32,
}

/// Outcome returned by `tool.visibility` native hooks.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum ToolVisibilityOutcome {
    /// Leave the candidate tool list unchanged.
    Preserve,
    /// Restrict visibility by excluding these tool names.
    Hide {
        /// Tool names to hide from the model for this turn.
        tools: Vec<String>,
    },
    /// Restrict visibility strictly to the listed tool names (intersection).
    AllowOnly {
        /// Permitted tool names for this turn.
        tools: Vec<String>,
    },
}

/// Input passed to `session.start` and `session.end` native hooks.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeSessionLifecycleInput {
    /// Affected session identifier.
    pub session: SessionId,
}

/// Input passed to `message.user.before` native hooks.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeMessageUserBeforeInput {
    /// Target session id.
    pub session: SessionId,
    /// Raw user text.
    pub text: String,
}

/// The session, tree root, and agent binding of a turn being admitted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NativeTurnAdmitInput {
    /// Session running the turn.
    pub session: SessionId,
    /// The top ancestor, or `session` for a root turn.
    pub root: SessionId,
    /// The session's bound agent, when it has a recorded binding.
    pub agent: Option<AgentName>,
    /// The fence of a bundle-driven turn; `None` for a client turn.
    pub actor_claim: Option<ActorClaim>,
}

/// Input passed to `turn.stop` native hooks.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeTurnStopInput {
    /// Session the user stopped.
    pub session: SessionId,
    /// Cause the host records on the cancelled turns.
    pub cause: FinishCause,
}

/// Input passed to `session.close.before` native hooks.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeSessionCloseInput {
    /// Session about to be deleted (the root of the deleted tree).
    pub session: SessionId,
}

/// Where a headless run is when `run.headless` is dispatched.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "phase", rename_all = "snake_case")]
pub enum HeadlessRunPhase {
    /// Before the first turn.
    Start,
    /// After a turn ended with `finish`.
    TurnEnded {
        /// The ended turn's finish reason.
        finish: FinishReason,
    },
    /// Before the run exits.
    End,
}

/// Input passed to `run.headless` native hooks.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeHeadlessRunInput {
    /// Session the headless run drives.
    pub session: SessionId,
    /// Point of the run.
    pub phase: HeadlessRunPhase,
}

/// Input passed to `session.restore` native hooks.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeSessionRestoreInput {
    /// Session whose interrupted turn is being restored.
    pub session: SessionId,
}

/// One hook's decision about a turn.
pub enum NativeTurnAdmitOutcome {
    /// Continue to the next admission hook.
    Admit,
    /// Wait for a readiness signal before continuing the chain.
    Defer {
        /// A closed sender refuses admission. Turn cancellation interrupts the wait.
        until: tokio::sync::oneshot::Receiver<()>,
    },
    /// Refuse the turn and discard any accumulated steering.
    Refuse {
        /// Diagnostic presented to the caller.
        reason: String,
    },
    /// Add a system message if the chain admits the turn.
    Steer {
        /// Text of the system message.
        message: String,
    },
}

use hya_bus::ToolError;
use std::fmt;

/// Typed errors returned by [`HostRuntime`] services and native
/// extension operations.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", content = "detail", rename_all = "snake_case")]
pub enum HostError {
    /// Requested session, state entry, agent, skill, or bundle was not found.
    NotFound(String),
    /// Optimistic concurrency or claim ownership conflict.
    Conflict(String),
    /// Claim epoch or lease has expired or been superseded.
    StaleClaim(String),
    /// Caller supplied malformed or out-of-range arguments.
    InvalidInput(String),
    /// Caller lacks permission for the requested operation.
    PermissionDenied(String),
    /// Backing service, transport, or model route is unavailable.
    Unavailable(String),
    /// Cooperative cancellation triggered.
    Cancelled,
    /// Persistence or state storage error.
    Storage(String),
    /// Uncategorized internal error.
    Internal(String),
}

impl fmt::Display for HostError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound(msg) => write!(f, "not found: {msg}"),
            Self::Conflict(msg) => write!(f, "conflict: {msg}"),
            Self::StaleClaim(msg) => write!(f, "stale claim: {msg}"),
            Self::InvalidInput(msg) => write!(f, "invalid input: {msg}"),
            Self::PermissionDenied(msg) => write!(f, "permission denied: {msg}"),
            Self::Unavailable(msg) => write!(f, "unavailable: {msg}"),
            Self::Cancelled => f.write_str("cancelled"),
            Self::Storage(msg) => write!(f, "storage error: {msg}"),
            Self::Internal(msg) => write!(f, "internal host error: {msg}"),
        }
    }
}

impl std::error::Error for HostError {}

impl From<ToolError> for HostError {
    fn from(error: ToolError) -> Self {
        match error {
            ToolError::Input(msg) => Self::InvalidInput(msg),
            ToolError::Permission(err) => Self::PermissionDenied(err.to_string()),
            ToolError::Cancelled => Self::Cancelled,
            ToolError::Overloaded(msg) => Self::Unavailable(msg),
            ToolError::Io(err) => Self::Storage(err.to_string()),
            ToolError::Json(err) => Self::InvalidInput(err.to_string()),
            other => Self::Internal(other.to_string()),
        }
    }
}

impl From<HostError> for ToolError {
    fn from(error: HostError) -> Self {
        match error {
            HostError::InvalidInput(msg) => Self::Input(msg),
            HostError::Cancelled => Self::Cancelled,
            HostError::Unavailable(msg) => Self::Overloaded(msg),
            other => Self::Other(other.to_string()),
        }
    }
}

/// Session event log and projection access provided by the host.
#[async_trait]
pub trait HostSessionStore: Send + Sync {
    /// Check whether a session exists in the store.
    async fn session_exists(&self, session: SessionId) -> Result<bool, HostError>;

    /// Read durable envelopes for `session` after `after_seq`, optionally capped at `limit`.
    #[cfg(test)]
    async fn read_events(
        &self,
        _session: SessionId,
        _after_seq: Option<EventSeq>,
        _limit: Option<usize>,
    ) -> Result<Vec<Envelope>, HostError> {
        Err(HostError::Unavailable(
            "test fixture does not implement read_events".into(),
        ))
    }

    /// Append one atomic batch of domain events to `session`.
    #[cfg(test)]
    async fn append_events(
        &self,
        _session: SessionId,
        _claim: Option<ActorClaim>,
        _events: Vec<Event>,
    ) -> Result<Vec<Envelope>, HostError> {
        Err(HostError::Unavailable(
            "test fixture does not implement append_events".into(),
        ))
    }

    /// Append a bundle-owned extension event (`Event::Extension`) to `session`.
    #[cfg(test)]
    async fn append_extension_event(
        &self,
        _session: SessionId,
        _bundle: &str,
        _kind: &str,
        _payload: Value,
        _claim: Option<ActorClaim>,
    ) -> Result<Envelope, HostError> {
        Err(HostError::Unavailable(
            "test fixture does not implement append_extension_event".into(),
        ))
    }

    /// Read the folded projection for `session`.
    async fn read_projection(&self, session: SessionId) -> Result<Arc<Projection>, HostError>;

    /// Read session header metadata (`session` + `last_seq`) without messages or extensions.
    async fn read_session_header(&self, session: SessionId) -> Result<Arc<Projection>, HostError> {
        self.read_projection(session).await
    }

    /// Read folded extension state for `(session, bundle)`, if any exists.
    async fn read_extension_state(
        &self,
        session: SessionId,
        bundle: &str,
    ) -> Result<Option<Value>, HostError>;

    /// Read folded extension state for `(session, bundle)` together with `session`'s `last_seq`.
    async fn read_extension_state_with_seq(
        &self,
        session: SessionId,
        bundle: &str,
    ) -> Result<(Option<Value>, EventSeq), HostError> {
        let projection = self.read_projection(session).await?;
        Ok((
            projection.extensions.get(bundle).cloned(),
            EventSeq(projection.last_seq),
        ))
    }

    /// Read summary metadata for `session`.
    async fn session_metadata(
        &self,
        session: SessionId,
    ) -> Result<Option<SessionSummaryMeta>, HostError>;

    /// List sessions matching `filter`.
    #[cfg(test)]
    async fn list_sessions(
        &self,
        _filter: SessionListFilter,
    ) -> Result<Vec<SessionSummaryMeta>, HostError> {
        Ok(Vec::new())
    }

    /// Stable process-instance owner id used to detect stale runs across restarts.
    async fn runtime_owner_id(&self) -> Result<Option<OwnerRunId>, HostError>;

    /// Stage an `Event::Extension` for `target`'s log that commits in the same
    /// store transaction as the tool result `during` is producing.
    ///
    /// Call it from a `tool.execute.after` hook. When the result commits, the
    /// host runs `on_commit` after the commit, in staging order; otherwise it
    /// drops the event and `on_commit`. Returns `InvalidInput` when `during`
    /// has no tool result in its after-hooks.
    #[cfg(test)]
    async fn stage_extension_event(
        &self,
        _during: SessionId,
        _target: SessionId,
        _bundle: &str,
        _kind: &str,
        _payload: Value,
        _on_commit: Option<Box<dyn FnOnce() + Send>>,
    ) -> Result<(), HostError> {
        Err(HostError::Unavailable(
            "staged extension events are unavailable".into(),
        ))
    }

    /// Commit `batch` in one transaction: its events (each to its own
    /// session log), the leases it acquires, and the leases it releases.
    ///
    /// The batch commits only when `fence` (if any) is the current holder of
    /// its session fence and each `(session, seq)` in `expect` is still that
    /// session's last sequence; otherwise nothing is written and the call
    /// returns [`HostError::StaleClaim`] or [`HostError::Conflict`]. A lease
    /// `acquire` cannot take, or one `release` no longer holds, fails the
    /// whole batch with the error `acquire_claim` or `release_claim` returns.
    /// A released session fence ends its kept sidecar, as `release_claim` does.
    async fn append_batch(&self, _batch: AppendBatch) -> Result<AppendedBatch, HostError> {
        Err(HostError::Unavailable("batch append is unavailable".into()))
    }
}

/// Generic bundle KV (`bundle_state`) and fenced lease (`bundle_claim`) storage.
#[async_trait]
pub trait HostBundleStorage: Send + Sync {
    /// Read a process-local JSON value in a bundle's session scope.
    async fn get_transient_state(
        &self,
        _bundle: &str,
        _session: SessionId,
        _key: &str,
    ) -> Result<Option<Value>, HostError> {
        Err(HostError::Unavailable(
            "transient state is unavailable".into(),
        ))
    }

    /// Set a process-local value, or remove it with `None`.
    async fn set_transient_state(
        &self,
        _bundle: &str,
        _session: SessionId,
        _key: &str,
        _value: Option<Value>,
    ) -> Result<(), HostError> {
        Err(HostError::Unavailable(
            "transient state is unavailable".into(),
        ))
    }

    /// Read one `bundle_state` entry.
    async fn get_state(
        &self,
        bundle: &str,
        scope: &str,
        key: &str,
    ) -> Result<Option<BundleStateEntry>, HostError>;

    /// Write one `bundle_state` entry, optionally enforcing `expected_version` CAS.
    async fn put_state(
        &self,
        bundle: &str,
        scope: &str,
        key: &str,
        value: Value,
        expected_version: Option<u64>,
    ) -> Result<BundleStateEntry, HostError>;

    /// Acquire a fenced lease on `(bundle, resource_key)`.
    async fn acquire_claim(
        &self,
        request: BundleClaimRequest,
    ) -> Result<BundleClaimLease, HostError>;

    /// Extend an existing lease; returns [`HostError::StaleClaim`] if superseded.
    async fn renew_claim(
        &self,
        lease: &BundleClaimLease,
        ttl_millis: u64,
    ) -> Result<BundleClaimLease, HostError>;

    /// Release an active lease; returns [`HostError::StaleClaim`] if superseded.
    async fn release_claim(&self, lease: &BundleClaimLease) -> Result<(), HostError>;

    /// Inspect the current claim on `(bundle, resource_key)`, if any.
    async fn read_claim(
        &self,
        bundle: &str,
        resource_key: &str,
    ) -> Result<Option<BundleClaimLease>, HostError>;

    /// List all active (non-expired) claims owned by `bundle`.
    async fn list_claims(&self, _bundle: &str) -> Result<Vec<BundleClaimLease>, HostError> {
        Ok(Vec::new())
    }
}

/// Session creation and turn-driving capability without linking `hya-engine`.
#[async_trait]
pub trait HostTurnRunner: Send + Sync {
    /// Run a turn whose durable admission step executes *under* the session's
    /// turn lease and *after* any fenced sidecar reaches readiness.
    ///
    /// For [`TurnStart::IfIdle`], an already-active session returns
    /// [`HostError::Conflict`] without invoking `admission`. If `admission`
    /// returns `Ok(None)`, the turn ends immediately without running a model
    /// round (`TurnOutcome` with `finish_reason: None`).
    #[cfg(not(test))]
    async fn run_turn_with_admission(
        &self,
        request: TurnStartRequest,
        admission: Arc<dyn TurnAdmission>,
        cancel: CancellationToken,
    ) -> Result<TurnOutcome, HostError>;

    #[cfg(test)]
    /// Run a scripted turn in a unit test.
    async fn run_turn(
        &self,
        _request: TurnStartRequest,
        _cancel: CancellationToken,
    ) -> Result<TurnOutcome, HostError> {
        Err(HostError::Unavailable("no scripted turn".into()))
    }

    /// Run a turn whose durable admission step executes *under* the session's
    /// turn lease and *after* any fenced sidecar reaches readiness.
    ///
    /// For [`TurnStart::IfIdle`], an already-active session returns
    /// [`HostError::Conflict`] without invoking `admission`. If `admission`
    /// returns `Ok(None)`, the turn ends immediately without running a model
    /// round (`TurnOutcome` with `finish_reason: None`).
    #[cfg(test)]
    async fn run_turn_with_admission(
        &self,
        request: TurnStartRequest,
        admission: Arc<dyn TurnAdmission>,
        cancel: CancellationToken,
    ) -> Result<TurnOutcome, HostError> {
        if request.start == TurnStart::IfIdle
            && matches!(
                self.turn_status(request.session).await?,
                TurnStatus::Running
            )
        {
            return Err(HostError::Conflict(format!(
                "session `{}` has an active turn",
                request.session
            )));
        }
        let Some(_prompt) = admission.admit().await? else {
            return Ok(TurnOutcome {
                session: request.session,
                message_id: None,
                finish_reason: None,
                output_text: String::new(),
                error: None,
                route_outcomes: Vec::new(),
            });
        };
        self.run_turn(request, cancel).await
    }

    /// Stop any persistent fenced sidecar retained for `claim`, returning its
    /// shutdown error diagnostic when termination fails so callers can record
    /// the failure durably before releasing the claim.
    async fn stop_fenced_sidecar(&self, _claim: ActorClaim) -> Result<(), HostError> {
        Ok(())
    }

    /// Request cancellation of an active turn; returns `true` if a live turn was signalled.
    async fn cancel_turn(
        &self,
        session: SessionId,
        reason: Option<String>,
    ) -> Result<bool, HostError>;

    /// Query the current turn status of `session`.
    async fn turn_status(&self, session: SessionId) -> Result<TurnStatus, HostError>;

    /// `text` after `session`'s `message.user.before` hooks (plugins, then
    /// its agent's bundle hooks), as a prompt admitted on `session` would
    /// read; nothing is appended. A host without such hooks returns `text`.
    async fn user_text(&self, _session: SessionId, text: String) -> Result<String, HostError> {
        Ok(text)
    }

    /// The cause the host drains with once it began stopping (a failed
    /// headless lead, a user interrupt, a shutdown); `None` while it runs.
    /// Services read it in [`crate::NativeService::stop`].
    async fn drain_cause(&self) -> Result<Option<FinishCause>, HostError> {
        Ok(None)
    }
}

/// Direct and streaming model invocation routed through the host.
#[async_trait]
pub trait HostModelCaller: Send + Sync {
    /// Execute a single non-streaming completion request.
    async fn complete(
        &self,
        request: ModelCallRequest,
        cancel: CancellationToken,
    ) -> Result<ModelCallResponse, HostError>;

    /// Snapshot the live provider model catalog, default model, and configured
    /// model-category failover chains.
    async fn model_catalog(&self) -> Result<ModelCatalogSnapshot, HostError> {
        Err(HostError::Unavailable(
            "model catalog snapshot is unavailable in this runtime".into(),
        ))
    }
}

/// Live event publication and subscription bus.
#[async_trait]
pub trait HostEventBus: Send + Sync {
    /// Subscribe to live [`Envelope`] broadcasts.
    async fn subscribe(&self) -> Result<broadcast::Receiver<Envelope>, HostError>;

    /// Convenience helper to emit a live extension event for `(session, bundle, kind)`.
    async fn publish_extension(
        &self,
        session: SessionId,
        bundle: &str,
        kind: &str,
        payload: Value,
    ) -> Result<(), HostError>;
}

/// Read-only access to agents, skills, bundles, and effective configuration.
#[async_trait]
pub trait HostCatalogReader: Send + Sync {
    /// Fetch a prepared agent definition by name.
    async fn get_agent(
        &self,
        name: &AgentName,
        session: Option<SessionId>,
    ) -> Result<Option<PreparedAgent>, HostError>;

    /// Read effective per-bundle configuration JSON (`~/.config/hya/bundles/<id>/config.yml`).
    async fn bundle_config(&self, bundle_id: &str) -> Result<Value, HostError>;

    /// Resolve the prompt, effective model, and reasoning of `agent` for a
    /// one-off model call billed to `session`. Answers for any agent the
    /// session's binding resolves, private agents included; it neither spawns
    /// nor lists agents. `Ok(None)` when the binding resolves no `agent`.
    async fn agent_call_options(
        &self,
        _session: SessionId,
        _agent: &AgentName,
    ) -> Result<Option<AgentCallOptions>, HostError> {
        Err(HostError::Unavailable(
            "agent call options are unavailable in this runtime".into(),
        ))
    }

    /// Authorize spawning `agent` from `caller` within `session`'s active scope.
    async fn authorize_agent_run(
        &self,
        _session: SessionId,
        _caller: &AgentName,
        _agent: &AgentName,
    ) -> Result<(), HostError> {
        Ok(())
    }
}

/// Query and cross-invoke registered tools, bundle APIs, and extensions.
#[async_trait]
pub trait HostExtensionRegistry: Send + Sync {
    /// Return `true` if `bundle_id` is currently loaded and active.
    async fn has_bundle(&self, bundle_id: &str) -> Result<bool, HostError>;

    /// Invoke an endpoint on a loaded bundle's API surface.
    async fn invoke_bundle_api(
        &self,
        call: BundleApiInvocation,
    ) -> Result<BundleApiResult, HostError>;

    /// Return `true` if any loaded bundle implements hook `point` for `session`.
    async fn has_hook(&self, _session: Option<SessionId>, _point: &str) -> Result<bool, HostError> {
        Ok(true)
    }

    /// Dispatch the bundle-declared hook point `point` for `session`: the
    /// first implementer that answers wins, a failing implementer is skipped
    /// with a warning, and `Ok(None)` means no implementer answered.
    ///
    /// # Errors
    /// [`HostError::InvalidInput`] when no loaded bundle declares `point`.
    async fn invoke_hook(
        &self,
        session: Option<SessionId>,
        point: &str,
        input: Value,
    ) -> Result<Option<Value>, HostError> {
        let _ = (session, point, input);
        Ok(None)
    }
}

/// Host operations used by the supervisor.
///
/// Each method returns a reference to one of the seven host capability planes,
/// allowing native bundles to interact with sessions, KV/claim storage, turn
/// execution, models, the event bus, catalogs, and sibling extensions without
/// linking internal host crates.
pub trait HostRuntime: Send + Sync {
    /// Access the session event log and projection store.
    fn session_store(&self) -> &dyn HostSessionStore;

    /// Access generic bundle KV (`bundle_state`) and lease (`bundle_claim`) storage.
    fn bundle_storage(&self) -> &dyn HostBundleStorage;

    /// Access session creation and turn execution.
    fn turn_runner(&self) -> &dyn HostTurnRunner;

    /// Access model completion and streaming routes.
    fn model_caller(&self) -> &dyn HostModelCaller;

    /// Access the live event publication and subscription bus.
    fn event_bus(&self) -> &dyn HostEventBus;

    /// Access read-only agent, skill, bundle, and config catalogs.
    fn catalog_reader(&self) -> &dyn HostCatalogReader;

    /// Query and invoke registered extensions and bundle APIs.
    fn extension_registry(&self) -> &dyn HostExtensionRegistry;
}
