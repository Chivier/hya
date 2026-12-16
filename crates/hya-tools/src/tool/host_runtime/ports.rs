//! Narrow capabilities for one host generation.
//!
//! Implement only the ports an adapter actually provides. A full host supplies
//! all of them explicitly. The compatibility bridge preserves selective
//! implementations of `HostRuntime`, including the distinct `NoHost` defaults.

use super::*;

/// An asynchronous call borrows its provider and arguments until completion.
pub type Call<'a, T> = BoxFuture<'a, Result<T, HostError>>;

struct Legacy(Arc<dyn HostRuntime>);

// Keep dispatch mechanical in both directions. Neither adapter wraps a future,
// polls it, nor changes which Tokio runtime observes cancellation or Drop.
macro_rules! host_ports {
    ($($field:ident: $port:ident {
        $(fn $method:ident $(<$lt:lifetime>)? (& $($borrow:lifetime)? self $(, $arg:ident: $ty:ty)*) -> $result:ty;)*
    })*) => {
        $(
            pub trait $port: Send + Sync {
                $(fn $method $(<$lt>)? (& $($borrow)? self $(, $arg: $ty)*) -> $result;)*
            }
            impl $port for Legacy {
                $(fn $method $(<$lt>)? (& $($borrow)? self $(, $arg: $ty)*) -> $result {
                    self.0.$method($($arg),*)
                })*
            }
        )*

        /// Composition root. Individual handlers receive only their own ports.
        #[derive(Clone)]
        pub struct HostPorts {
            $(pub $field: Arc<dyn $port>,)*
        }

        impl HostPorts {
            /// Bind all roles to the same allocation. No role owns the engine.
            pub fn new<T: $($port +)* 'static>(host: Arc<T>) -> Self {
                Self { $($field: host.clone(),)* }
            }

            /// Compatibility entry for callers supplying a legacy host.
            pub fn from_runtime(host: Arc<dyn HostRuntime>) -> Self {
                Self::new(Arc::new(Legacy(host)))
            }
        }

        #[cfg(test)]
        const DELEGATED: &[&str] = &[$($(stringify!($method),)*)*];

        impl HostRuntime for HostPorts {
            $($(fn $method $(<$lt>)? (& $($borrow)? self $(, $arg: $ty)*) -> $result {
                self.$field.$method($($arg),*)
            })*)*
        }
    };
}

host_ports! {
    sessions: SessionRead {
        fn session_exists<'a>(&'a self, session: SessionId) -> Call<'a, bool>;
        fn read_events<'a>(&'a self, session: SessionId, after: Option<EventSeq>, limit: Option<usize>) -> Call<'a, Vec<Envelope>>;
        fn read_projection<'a>(&'a self, session: SessionId) -> Call<'a, Arc<Projection>>;
        fn session_metadata<'a>(&'a self, session: SessionId) -> Call<'a, Option<SessionSummaryMeta>>;
        fn find_sessions_with_extension<'a>(&'a self, bundle: &'a str, kind: &'a str) -> Call<'a, Vec<SessionId>>;
        fn project_changes<'a>(&'a self, project: ProjectId, since: i64, limit: usize, exclude: Option<SessionId>) -> Call<'a, ProjectChanges>;
        fn allowed_workspace_roots<'a>(&'a self) -> Call<'a, Vec<PathBuf>>;
    }
    feed: EventFeed {
        fn subscribe(&self) -> Result<broadcast::Receiver<Envelope>, HostError>;
    }
    catalog: OfflineCatalogRead {
        fn get_bundle<'a>(&'a self, id: &'a str) -> Call<'a, Option<Bundle>>;
        fn bundle_config<'a>(&'a self, id: &'a str) -> Call<'a, Value>;
        fn runtime_context<'a>(&'a self) -> Call<'a, Option<HostRuntimeContext>>;
        fn resolve_scope_catalog<'a>(&'a self, session: Option<SessionId>, directory: Option<&'a Path>) -> Call<'a, ScopeCatalogSnapshot>;
    }
    agents: AgentCatalog {
        fn get_agent<'a>(&'a self, name: &'a AgentName, session: Option<SessionId>) -> Call<'a, Option<PreparedAgent>>;
        fn global_config<'a>(&'a self) -> Call<'a, Value>;
        fn agent_call_options<'a>(&'a self, session: SessionId, agent: &'a AgentName) -> Call<'a, Option<AgentCallOptions>>;
    }
    authorization: Authorization {
        fn authorize_agent_run<'a>(&'a self, session: SessionId, caller: &'a AgentName, agent: &'a AgentName) -> Call<'a, ()>;
        fn authorize_permission<'a>(&'a self, action: Action, resource: Resource, tool: Option<&'a str>, read_only: bool) -> Call<'a, ()>;
    }
    interactions: Interactions {
        fn list_interactions<'a>(&'a self, bundle: &'a str, session: Option<SessionId>) -> Call<'a, Vec<PendingInteraction>>;
        fn respond_interaction<'a>(&'a self, bundle: &'a str, request: InteractionResponse) -> Call<'a, ()>;
    }
    models: ModelCalls {
        fn complete<'a>(&'a self, request: ModelCallRequest, cancel: CancellationToken) -> Call<'a, ModelCallResponse>;
        fn stream<'a>(&'a self, request: ModelCallRequest, cancel: CancellationToken) -> Call<'a, mpsc::Receiver<Result<ModelStreamChunk, HostError>>>;
        fn compact_window<'a>(&'a self, model: &'a ModelRef, messages: &'a [Message]) -> Call<'a, Option<String>>;
        fn resolve_model_route<'a>(&'a self, entries: &'a [ModelRouteEntry]) -> Call<'a, ResolvedModelRoute>;
        fn model_catalog<'a>(&'a self) -> Call<'a, ModelCatalogSnapshot>;
    }
    accounts: ProviderAccounts {
        fn list_provider_accounts<'a>(&'a self, provider: Option<&'a str>) -> Call<'a, Vec<(String, Vec<ProviderAccountCandidate>)>>;
        fn set_active_provider_account<'a>(&'a self, provider: &'a str, account: &'a str) -> Call<'a, ProviderAccountCandidate>;
        fn probe_provider_account<'a>(&'a self, provider: &'a str, account: &'a str) -> Call<'a, ProviderAccountProbeResult>;
    }
    state: BundleState {
        fn get_state<'a>(&'a self, bundle: &'a str, scope: &'a str, key: &'a str) -> Call<'a, Option<BundleStateEntry>>;
        fn put_state<'a>(&'a self, bundle: &'a str, scope: &'a str, key: &'a str, value: Value, expected_version: Option<u64>) -> Call<'a, BundleStateEntry>;
    }
    transient: TransientState {
        fn get_transient_state(&self, bundle: &str, session: SessionId, key: &str) -> Result<Option<Value>, HostError>;
        fn set_transient_state(&self, bundle: &str, session: SessionId, key: &str, value: Option<Value>) -> Result<(), HostError>;
        fn subscribe_transient_state(&self, bundle: &str, session: SessionId, key: &str) -> Result<tokio::sync::watch::Receiver<Option<Value>>, HostError>;
    }
    status: RuntimeStatus {
        fn runtime_owner_id(&self) -> Option<OwnerRunId>;
        fn drain_cause(&self) -> Option<FinishCause>;
    }
    extensions: ExtensionDispatch {
        fn has_bundle<'a>(&'a self, id: &'a str) -> Call<'a, bool>;
        fn invoke_bundle_api<'a>(&'a self, call: BundleApiInvocation) -> Call<'a, BundleApiResult>;
        fn has_hook<'a>(&'a self, session: Option<SessionId>, point: &'a str) -> Call<'a, bool>;
        fn invoke_hook<'a>(&'a self, session: Option<SessionId>, point: &'a str, input: Value) -> Call<'a, Option<Value>>;
    }
    claims: ClaimLease {
        fn acquire_claim<'a>(&'a self, request: BundleClaimRequest) -> Call<'a, BundleClaimLease>;
        fn renew_claim<'a>(&'a self, lease: &'a BundleClaimLease, ttl: u64) -> Call<'a, BundleClaimLease>;
        fn release_claim<'a>(&'a self, lease: &'a BundleClaimLease) -> Call<'a, ()>;
        fn read_claim<'a>(&'a self, bundle: &'a str, key: &'a str) -> Call<'a, Option<BundleClaimLease>>;
        fn list_claims<'a>(&'a self, bundle: &'a str) -> Call<'a, Vec<BundleClaimLease>>;
    }
    commits: SessionCommit {
        fn append_events<'a>(&'a self, session: SessionId, claim: Option<ActorClaim>, events: Vec<Event>) -> Call<'a, Vec<Envelope>>;
        fn append_extension_event<'a>(&'a self, session: SessionId, bundle: &'a str, kind: &'a str, payload: Value, claim: Option<ActorClaim>) -> Call<'a, Envelope>;
        fn append_batch<'a>(&'a self, batch: AppendBatch) -> Call<'a, AppendedBatch>;
        fn publish_extension<'a>(&'a self, session: SessionId, bundle: &'a str, kind: &'a str, payload: Value) -> Call<'a, ()>;
    }
    turns: TurnControl {
        fn run_turn<'a>(&'a self, request: TurnStartRequest, cancel: CancellationToken) -> Call<'a, TurnOutcome>;
        fn stop_fenced_sidecar<'a>(&'a self, claim: ActorClaim) -> Call<'a, ()>;
        fn spawn_session_and_run<'a>(&'a self, request: TurnSpawnRequest, cancel: CancellationToken) -> Call<'a, TurnOutcome>;
        fn cancel_turn<'a>(&'a self, session: SessionId, reason: Option<String>, turn_id: Option<String>) -> Call<'a, bool>;
        fn turn_status<'a>(&'a self, session: SessionId) -> Call<'a, TurnStatus>;
        fn user_text<'a>(&'a self, session: SessionId, text: String) -> Call<'a, String>;
        fn run_bundle_turn<'a>(&'a self, bundle: &'a str, request: TurnStartRequest, admission: Option<Arc<dyn TurnAdmission>>, started: Option<TurnStarted>, cancel: CancellationToken) -> Call<'a, TurnOutcome>;
        fn spawn_bundle_session_and_run<'a>(&'a self, bundle: &'a str, request: TurnSpawnRequest, started: Option<TurnStarted>, cancel: CancellationToken) -> Call<'a, TurnOutcome>;
        fn run_turn_with_admission<'a>(&'a self, request: TurnStartRequest, admission: Arc<dyn TurnAdmission>, cancel: CancellationToken) -> Call<'a, TurnOutcome>;
    }
}

// Signature changes or duplicate delegations already fail to compile. A new
// facade method with a default, however, can silently bypass the full host.
#[test]
fn every_facade_method_has_an_explicit_port() {
    let source = include_str!("../host_runtime.rs");
    let Some((_, rest)) = source.split_once("pub trait HostRuntime:") else {
        panic!("missing HostRuntime declaration");
    };
    let Some((body, _)) = rest.split_once("\n}") else {
        panic!("missing end of HostRuntime");
    };
    // Include the declarations inside async_defaults! as well as ordinary fns.
    let mut methods: Vec<_> = body
        .lines()
        .filter_map(|line| {
            line.trim_start()
                .strip_prefix("fn ")?
                .split(['(', '<'])
                .next()
        })
        .collect();
    let mut delegated = DELEGATED.to_vec();
    methods.sort_unstable();
    delegated.sort_unstable();
    assert_eq!(delegated, methods);
}
