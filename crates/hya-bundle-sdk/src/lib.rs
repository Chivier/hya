//! Rust authoring SDK for the native ABI v3 C boundary.
#![deny(missing_docs)]

pub(crate) use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::OnceLock;
pub(crate) use std::sync::{Arc, Mutex};

pub(crate) use hya_native_v3_wire::{
    bundle_runtime::{self as rt, Callbacks, Config, Request, Response},
    ffi,
    rpc::{Encoded, MethodId},
};
pub(crate) use serde_json::Value;
pub(crate) use tokio::sync::Notify;
pub(crate) use tokio_util::sync::CancellationToken;

pub use hya_native_v3_wire::bundle_runtime::AttachmentData;
pub use hya_native_v3_wire::domain::*;
pub use hya_native_v3_wire::rpc::{CallError, FrameBatch, Method, Packet, WireMessage};
pub use hya_native_v3_wire::{conversion, dispatch, wire};
/// JSON values for tool arguments, API bodies, and bundle state.
pub use serde_json;

pub mod bus;
pub mod conduit;
pub mod reducer;
pub mod test_host;
pub mod tools;

use crate::conduit::{Conduit, ConduitConfig, Conduits};
use crate::wire::handshake::{Concurrency, DescribeResponse, InterfaceGrant, NegotiateRequest};

/// Native terminal status codes.
pub mod status {
    pub use hya_native_v3_wire::ffi::{
        STATUS_ABORTED, STATUS_ALREADY_EXISTS, STATUS_CANCELLED, STATUS_CLOSED, STATUS_DATA_LOSS,
        STATUS_DEADLINE_EXCEEDED, STATUS_FAILED_PRECONDITION, STATUS_INTERNAL,
        STATUS_INVALID_ARGUMENT, STATUS_NOT_FOUND, STATUS_OK, STATUS_OUT_OF_RANGE,
        STATUS_PERMISSION_DENIED, STATUS_RESOURCE_EXHAUSTED, STATUS_TRY_AGAIN, STATUS_UNAVAILABLE,
        STATUS_UNIMPLEMENTED,
    };
}
pub(crate) use status::{
    STATUS_ABORTED as ABORTED, STATUS_ALREADY_EXISTS as EXISTS, STATUS_CANCELLED as CANCELLED,
    STATUS_CLOSED as CLOSED, STATUS_FAILED_PRECONDITION as PRECOND, STATUS_INTERNAL as INTERNAL,
    STATUS_INVALID_ARGUMENT as INVALID, STATUS_NOT_FOUND as NOT_FOUND, STATUS_OK as OK,
    STATUS_PERMISSION_DENIED as DENIED, STATUS_RESOURCE_EXHAUSTED as EXHAUSTED,
    STATUS_TRY_AGAIN as TRY_AGAIN, STATUS_UNIMPLEMENTED as UNIMPL,
};

/// This crate's independent SDK version.
pub const SDK_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Hook point identifier for pre-request provider account selection (`INTERCEPT`).
pub const HOOK_POINT_PROVIDER_SELECT_ACCOUNT: &str = "provider.select_account";

/// Hook point identifier for provider attempt outcome telemetry (`OBSERVE` conduit).
pub const HOOK_POINT_PROVIDER_ATTEMPT: &str = "provider.attempt";

/// Build a `HookInterest` subscribing to `provider.select_account` intercepts.
#[must_use]
pub fn provider_select_account_interest() -> wire::bundle::HookInterest {
    wire::bundle::HookInterest {
        point: wire::bundle::HookPoint::Unspecified as i32,
        mode: wire::bundle::HookMode::Intercept as i32,
        hook_point_id: HOOK_POINT_PROVIDER_SELECT_ACCOUNT.into(),
        ..Default::default()
    }
}

/// Build a `HookInterest` subscribing to `provider.attempt` observations on `observe_conduit`.
#[must_use]
pub fn provider_attempt_interest(observe_conduit: impl Into<String>) -> wire::bundle::HookInterest {
    wire::bundle::HookInterest {
        point: wire::bundle::HookPoint::Unspecified as i32,
        mode: wire::bundle::HookMode::Observe as i32,
        hook_point_id: HOOK_POINT_PROVIDER_ATTEMPT.into(),
        observe_conduit: observe_conduit.into(),
        ..Default::default()
    }
}

/// Observe a pending permission or question as it becomes visible.
pub const HOOK_POINT_INTERACTION_REQUESTED: &str = "interaction.requested";

/// Observe a pending permission or question leaving the queue.
pub const HOOK_POINT_INTERACTION_RESOLVED: &str = "interaction.resolved";

/// Subscribe to newly visible pending interactions on this observation conduit.
#[must_use]
pub fn interaction_requested_interest(conduit: impl Into<String>) -> wire::bundle::HookInterest {
    interaction_interest(HOOK_POINT_INTERACTION_REQUESTED, conduit.into())
}

/// Subscribe to resolved pending interactions on this observation conduit.
#[must_use]
pub fn interaction_resolved_interest(conduit: impl Into<String>) -> wire::bundle::HookInterest {
    interaction_interest(HOOK_POINT_INTERACTION_RESOLVED, conduit.into())
}

fn interaction_interest(point: &str, observe_conduit: String) -> wire::bundle::HookInterest {
    wire::bundle::HookInterest {
        point: wire::bundle::HookPoint::Unspecified as i32,
        mode: wire::bundle::HookMode::Observe as i32,
        hook_point_id: point.into(),
        observe_conduit,
        ..Default::default()
    }
}

/// Build a `ProviderAccountSelectOutcome` indicating that no eligible account
/// remains in the bundle's pool (so the host must skip the default active
/// account and fall through to Tier-2 model fallback).
#[must_use]
pub fn provider_account_pool_exhausted() -> wire::bundle::ProviderAccountSelectOutcome {
    wire::bundle::ProviderAccountSelectOutcome {
        select_account: None,
        skip_same_account_retry: false,
        pool_exhausted: true,
    }
}

/// Decode a `provider.attempt` `HookObservation.payload_json` payload.
pub fn decode_provider_attempt_observation(
    payload_json: &[u8],
) -> Res<wire::bundle::ProviderAttemptObservation> {
    serde_json::from_slice(payload_json).map_err(|e| err(INVALID, e.to_string()))
}

pub(crate) type P<M> = Packet<M, AttachmentData>;
pub(crate) type Res<T> = std::result::Result<T, CallError>;
pub(crate) type R<M> = Res<P<M>>;
pub(crate) type FutureReply<'a, T> = Pin<Box<dyn Future<Output = Res<T>> + Send + 'a>>;
pub(crate) type C<'a> = CallContext<'a>;
type Disp = Encoded<AttachmentData>;
type Req<'a> = Request<'a>;
type F<'a, T> = FutureReply<'a, T>;
type Exports = HashMap<u32, HashSet<u64>>;
type GenLocks = (OnceLock<NegotiateRequest>, Mutex<()>, Mutex<HashSet<u64>>);
type GrantsRef<'a> = &'a [InterfaceGrant];

pub(crate) fn ok(cond: bool, code: u32) -> Res<()> {
    if cond { Ok(()) } else { Err(code.into()) }
}
pub(crate) fn err(code: u32, m: impl Into<String>) -> CallError {
    let mut e = CallError::from(code);
    e.message = m.into();
    e
}
pub(crate) fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}
pub(crate) fn mk_ctx(
    encoding: u32,
    deadline_mono_ns: u64,
    budget_ns: u64,
    context_token: u64,
) -> rt::Context {
    rt::Context {
        encoding,
        deadline_mono_ns,
        budget_ns,
        context_token,
    }
}

macro_rules! pub_struct {
    ($($(#[$m:meta])* $name:ident $(<$($g:tt),*>)? { $($f:ident : $t:ty),* $(,)? };)*) => {$(
        #[doc = concat!("SDK type `", stringify!($name), "`.")] $(#[$m])*
        pub struct $name $(<$($g),*>)? {
            $(#[doc = concat!("Field `", stringify!($f), "`.")] pub $f: $t,)*
        }
    )*};
}
macro_rules! rpc_impl {
    ($($svc:ident)::+, $ty:ty $(, $g:ident : $b:path)? {
        $(
            $name:ident ($self:ident, $ctx:pat, $req:ident : $in:ty, $out:ident : $ot:ty)
                => $body:expr;
        )*
    }) => {
        impl $(<$g: $b>)? $($svc)::+::Handler<crate::CallContext<'_>, crate::AttachmentData>
            for $ty
        {
            $(async fn $name(
                &$self,
                $ctx: &crate::CallContext<'_>,
                $req: crate::P<$in>,
            ) -> crate::R<$ot> {
                let mut $out = crate::P::<$ot>::default();
                $body;
                Ok($out)
            })*
        }
    };
}
pub(crate) use {pub_struct, rpc_impl};

/// A generation's authoring entry point; implement generated handler traits for routed interfaces.
pub trait BundleAuthor: Send + Sync + 'static {
    /// Construct the generation's implementation.
    fn new() -> Self;
    /// Declare exports, registrations, and reverse interface requirements.
    fn describe(&self) -> DescribeResponse;
    /// Register the handlers for the declared interfaces.
    fn route(router: &mut Router<Self>)
    where
        Self: Sized;
    /// Receive the negotiated interface and observation grants before service start.
    fn negotiate(&self, _context: &NegotiateContext) -> Res<()> {
        Ok(())
    }
    /// Notification that the host released one or more exported handles.
    fn release_handles(&self, _handles: &[u64]) {}
}

/// Negotiated host control-plane information for this generation.
pub type NegotiateContext = NegotiateRequest;

/// A typed client whose authority is bounded by the enclosing bundle call.
#[derive(Clone, Copy)]
pub struct HostRuntime<'a>(&'a CallContext<'a>);

impl HostRuntime<'_> {
    /// Invoke any generated host RPC using the current call's authority.
    pub async fn call<I: WireMessage, O: WireMessage>(&self, m: Method<I, O>, req: P<I>) -> R<O> {
        let c = self.0;
        m.call(c.0.encoding, req, |id, p| c.reverse(id, p)).await
    }
    /// Invoke a counted host RPC. Each frame is delivered with its item count.
    /// Return the number of additional item credits to grant after each frame.
    /// Check negotiation for the revision that introduced the frame format.
    pub async fn call_counted<I: WireMessage, O: WireMessage, F: WireMessage>(
        &self,
        m: Method<I, O>,
        req: P<I>,
        initial_credit: std::num::NonZeroU64,
        on_frame: impl FnMut(FrameBatch<F, AttachmentData>) -> u64,
    ) -> R<O> {
        let c = self.0;
        ok(c.has_interface(m.id.interface, m.id.since), UNIMPL)?;
        match c.1 {
            // SAFETY: the SDK call context keeps the host endpoint and context live.
            Transport::Native(host, _) => unsafe {
                host.call_counted(c.0, m, req, initial_credit, on_frame)
                    .await
            },
            Transport::Test(_) => Err(UNIMPL.into()),
        }
    }

    /// Read the executing host's profile, paths, and process kind (CatalogReader revision 2).
    /// In pure context the host returns an empty message.
    pub async fn runtime_context(&self) -> Res<wire::RuntimeContext> {
        self.call(
            dispatch::host::catalog_reader::GET_RUNTIME_CONTEXT,
            Packet::new(wire::Empty {}),
        )
        .await
        .map(|p| p.message)
    }
    /// Configure the host-native stream governor's depth-tier policy.
    pub async fn configure_stream_governor(&self, policy: wire::host::ConfigureRequest) -> Res<()> {
        let m = dispatch::host::stream_governor::CONFIGURE;
        self.call(m, Packet::new(policy)).await.map(|_| ())
    }
    /// List redacted provider accounts managed by the host (`auth.json` and `models.toml`).
    pub async fn list_provider_accounts(
        &self,
        provider: Option<String>,
    ) -> Res<wire::host::ListAccountsResponse> {
        let m = dispatch::host::provider_accounts::LIST_ACCOUNTS;
        self.call(m, Packet::new(wire::host::ListAccountsRequest { provider }))
            .await
            .map(|p| p.message)
    }
    /// Switch the host's active saved account for `provider` by numeric ID or label.
    pub async fn set_active_provider_account(
        &self,
        provider: impl Into<String>,
        account_ref: impl Into<String>,
    ) -> Res<wire::host::SetActiveAccountResponse> {
        let m = dispatch::host::provider_accounts::SET_ACTIVE_ACCOUNT;
        self.call(
            m,
            Packet::new(wire::host::SetActiveAccountRequest {
                provider: provider.into(),
                account_ref: account_ref.into(),
            }),
        )
        .await
        .map(|p| p.message)
    }
    /// Execute a host-side lightweight health probe for a bound provider account without exposing secrets.
    pub async fn probe_provider_account(
        &self,
        provider: impl Into<String>,
        account_ref: impl Into<String>,
    ) -> Res<wire::host::ProbeAccountResponse> {
        let m = dispatch::host::provider_accounts::PROBE_ACCOUNT;
        self.call(
            m,
            Packet::new(wire::host::ProbeAccountRequest {
                provider: provider.into(),
                account_ref: account_ref.into(),
            }),
        )
        .await
        .map(|p| p.message)
    }
    /// List the bundle's pending interactions, optionally limited to one session.
    pub async fn list_interactions(
        &self,
        session: Option<String>,
    ) -> Res<wire::host::ListInteractionsResponse> {
        self.call(
            dispatch::host::interactions::LIST_INTERACTIONS,
            Packet::new(wire::host::ListInteractionsRequest { session }),
        )
        .await
        .map(|packet| packet.message)
    }

    /// Answer or reject a permission or question in the bundle's interaction scope.
    pub async fn respond_interaction(
        &self,
        reply: wire::host::RespondInteractionRequest,
    ) -> Res<()> {
        self.call(
            dispatch::host::interactions::RESPOND_INTERACTION,
            Packet::new(reply),
        )
        .await
        .map(|_| ())
    }

    /// Release one or more unused prepared event grants and other host handles.
    pub fn release_handles(&self, handles: &[u64]) {
        match self.0.1 {
            Transport::Native(_, c) => c.release_handles(handles),
            Transport::Test(h) => h.release_handles(handles),
        }
    }
}

pub(crate) enum Transport<'a> {
    Native(rt::Host, &'a Arc<Conduits>),
    Test(&'a test_host::TestHost),
}

/// Call lifetime, cancellation, inherited budget, and typed reverse client.
pub struct CallContext<'a>(
    pub(crate) rt::Context,
    pub(crate) Transport<'a>,
    pub(crate) GrantsRef<'a>,
    pub(crate) CancellationToken,
    pub(crate) u64,
    pub(crate) bool,
);

impl<'a> CallContext<'a> {
    /// Host reverse interfaces.
    pub fn host(&'a self) -> HostRuntime<'a> {
        HostRuntime(self)
    }
    /// Encoding selected for this call and its conduit records.
    pub fn encoding(&self) -> wire::Encoding {
        match self.0.encoding {
            ffi::ENCODING_PROTOBUF => wire::Encoding::Protobuf,
            _ => wire::Encoding::Protojson,
        }
    }
    /// Absolute monotonic deadline in nanoseconds, or zero.
    pub fn deadline_mono_ns(&self) -> u64 {
        self.0.deadline_mono_ns
    }
    /// Whole run budget in nanoseconds, or zero.
    pub fn budget_ns(&self) -> u64 {
        self.0.budget_ns
    }
    /// Stage authority for a submitted tool invocation, or zero.
    pub fn staging_token(&self) -> u64 {
        self.4
    }
    /// Triggered when the caller requests cancellation.
    pub fn cancellation(&self) -> &CancellationToken {
        &self.3
    }
    /// Whether negotiation granted a reverse interface at the supplied revision.
    pub fn has_interface(&self, interface: u32, revision: u32) -> bool {
        self.2
            .iter()
            .any(|g| g.interface_id == interface && g.revision >= revision)
    }
    /// Open a scoped conduit. Hand its ID to the peer over a control RPC.
    pub fn open_conduit(&self, config: ConduitConfig) -> Res<Conduit<'_>> {
        match self.1 {
            Transport::Native(_, c) => c.open(self.0.context_token, config),
            Transport::Test(h) => h.open_conduit(config),
        }
    }
    /// Bind a conduit returned by the peer or supplied by negotiation.
    pub fn conduit(&self, id: u64) -> Res<Conduit<'_>> {
        match self.1 {
            Transport::Native(_, c) => Ok(c.bind(id)),
            Transport::Test(h) => h.conduit(id),
        }
    }
    /// Start generation-owned work from `Service.Start` and stop it from `Service.Stop`.
    pub fn spawn_service(
        &self,
        work: impl for<'t> FnOnce(&'t C<'t>) -> F<'t, ()> + Send + 'static,
    ) -> Res<ServiceTask> {
        ok(self.5, PRECOND)?;
        let h = tokio::runtime::Handle::try_current();
        let h = h.map_err(|e| err(PRECOND, e.to_string()))?;
        let (tok, grants, enc) = (CancellationToken::new(), self.2.to_vec(), self.0.encoding);
        let cancel = tok.clone();
        let owned = match self.1 {
            Transport::Native(host, c) => Ok((host, Arc::clone(c))),
            Transport::Test(h) => Err(h.clone()),
        };
        let worker = h.spawn(async move {
            let tr = match &owned {
                Ok((host, c)) => Transport::Native(*host, c),
                Err(h) => Transport::Test(h),
            };
            let ctx = CallContext(mk_ctx(enc, 0, 0, 0), tr, &grants, cancel, 0, false);
            let fut = hya_native_v3_wire::panic::contain_future("native service", work(&ctx));
            fut.await.map_err(|m| err(INTERNAL, m))?
        });
        Ok(ServiceTask(tok, worker))
    }
    async fn reverse(&self, id: MethodId, pkt: Disp) -> Res<Disp> {
        ok(self.has_interface(id.interface, id.since), UNIMPL)?;
        match self.1 {
            // SAFETY: call context cannot escape dispatch; tool contexts live until terminal.
            Transport::Native(h, _) => {
                let r = unsafe { h.call_packet(self.0, id.interface, id.method, pkt).await };
                r.into()
            }
            Transport::Test(h) => h.dispatch(self, id, pkt).await,
        }
    }
}

/// A service worker scoped to its SDK executor. Dropping the owner aborts it.
pub struct ServiceTask(CancellationToken, tokio::task::JoinHandle<Res<()>>);

impl ServiceTask {
    /// Whether the worker has finished.
    pub fn is_finished(&self) -> bool {
        self.1.is_finished()
    }
    /// Request cancellation and wait for the worker to relinquish its host calls.
    pub async fn stop(mut self) -> Res<()> {
        self.0.cancel();
        (&mut self.1)
            .await
            .map_err(|e| err(INTERNAL, e.to_string()))?
    }
}
impl Drop for ServiceTask {
    fn drop(&mut self) {
        self.1.abort();
    }
}

type Route<B> =
    dyn for<'a, 'c> Fn(&'a B, &'a C<'a>, &'a mut Req<'c>, Disp) -> F<'a, Disp> + Send + Sync;

/// Map generated interfaces to their bundle handlers.
pub struct Router<B>(
    HashMap<u32, Box<Route<B>>>,
    HashMap<u64, bus::binary::Route>,
);

impl<B> Router<B> {
    /// Register a generated service or a bundle-private interface.
    #[doc(hidden)]
    pub fn register(
        &mut self,
        id: u32,
        f: impl for<'a, 'c> Fn(&'a B, &'a C<'a>, &'a mut Req<'c>, Disp) -> F<'a, Disp>
        + Send
        + Sync
        + 'static,
    ) {
        assert!(self.0.insert(id, Box::new(f)).is_none(), "dup {id}");
    }
}

/// Register a generated handler trait implemented by the bundle from [crate::dispatch].
#[macro_export]
macro_rules! register_interface {
    ($r:expr, $c:path) => {
        $crate::register_interface!(@field $r, $c, |b| b);
    };
    (@field $r:expr, $c:path, $f:expr) => {{
        use $c as c;
        $r.register(c::ID, move |b, ctx, q, p| {
            Box::pin(c::dispatch($f(b), ctx, c::REVISION, q.method, q.context.encoding, p))
        });
    }};
}

struct Generation<B>(
    B,
    DescribeResponse,
    GenLocks,
    Exports,
    Router<B>,
    Arc<Conduits>,
);

impl<B: BundleAuthor> Generation<B> {
    async fn dispatch(&self, mut req: Request<'_>) -> Res<Disp> {
        let (enc, pkt) = (req.context.encoding, req.take_packet());
        if req.interface == dispatch::INTERFACE_HANDSHAKE {
            return match req.method {
                dispatch::HANDSHAKE_DESCRIBE => {
                    pkt.decode::<wire::Empty>(enc)?;
                    Packet::new(self.1.clone()).encode(enc)
                }
                dispatch::HANDSHAKE_NEGOTIATE => {
                    let n = pkt.decode::<NegotiateRequest>(enc)?.message;
                    let _g = lock(&self.2.1);
                    self.negotiate(n)?;
                    Packet::new(wire::Empty {}).encode(enc)
                }
                _ => Err(UNIMPL.into()),
            };
        }
        let neg = self.2.0.get().ok_or(PRECOND)?;
        ok(neg.encodings.contains(&(enc as i32)), INVALID)?;
        let route = self.4.0.get(&req.interface).ok_or(UNIMPL)?;
        if let Some(hs) = self.3.get(&req.interface)
            && let Some(h) = export_handle(req.interface, req.method, enc, &pkt.message)?
        {
            let live = hs.contains(&h) && !lock(&self.2.2).contains(&h);
            ok(live, NOT_FOUND)?;
        }
        let tr = Transport::Native(req.host(), &self.5);
        let c = req.cancellation().clone();
        let (i, m) = (req.interface, req.method);
        let may = i == dispatch::INTERFACE_SERVICE && m == dispatch::SERVICE_START;
        let ctx = CallContext(req.context, tr, &neg.granted, c, 0, may);
        route(&self.0, &ctx, &mut req, pkt).await
    }
    fn negotiate(&self, req: NegotiateRequest) -> Res<()> {
        ok(self.2.0.get().is_none(), EXISTS)?;
        let ok_e = req.encodings.contains(&req.encoding)
            && req.encodings.iter().all(|e| self.1.encodings.contains(e));
        ok(ok_e, PRECOND)?;
        for r in &self.1.requires {
            let has =
                |g: &InterfaceGrant| g.interface == r.interface && g.revision >= r.min_revision;
            if !req.granted.iter().any(has) {
                return Err(err(PRECOND, format!("missing {}", r.interface)));
            }
        }
        self.0.negotiate(&req)?;
        self.2.0.set(req).map_err(|_| EXISTS.into())
    }
}

fn exported_handles(d: &DescribeResponse) -> Exports {
    use dispatch::*;
    use wire::handshake::registration::Descriptor as D;
    let mut hs = Exports::new();
    for e in &d.exports {
        let mut id = e.interface_id;
        if id == 0 {
            id = INTERFACES
                .iter()
                .find_map(|&(n, i)| (n == e.interface).then_some(i))
                .unwrap_or(0);
        }
        hs.entry(id).or_default().insert(e.handle);
    }
    for r in &d.registrations {
        let id = match (r.interface_id, &r.descriptor) {
            (id, _) if id != 0 => id,
            (_, Some(D::Hook(_))) => INTERFACE_HOOK,
            (_, Some(D::Api(_))) => INTERFACE_BUNDLE_API,
            (_, Some(D::Uri(_))) => INTERFACE_URI_HANDLER,
            (_, Some(D::Reducer(_))) => INTERFACE_REDUCER,
            (_, Some(D::Tool(_))) => INTERFACE_TOOL,
            (_, Some(D::Protocol(_))) => INTERFACE_PROTOCOL,
            (_, Some(D::Oauth(_))) => INTERFACE_OAUTH,
            _ => 0,
        };
        hs.entry(id).or_default().insert(r.handle);
    }
    hs
}

fn export_handle(iface: u32, method: u32, enc: u32, msg: &[u8]) -> Res<Option<u64>> {
    use dispatch::*;
    use hya_native_v3_wire::rpc::decode_message as dec;
    use wire::provider::{CompactEncodeRequest as Cmp, EncodeRequest as Enc};
    if !INTERFACES.iter().any(|&(_, id)| id == iface) {
        return Ok(None);
    }
    Ok(match (iface, method) {
        (INTERFACE_COMMIT_OBSERVER, _)
        | (INTERFACE_OAUTH, OAUTH_ADVANCE | OAUTH_RELEASE)
        | (
            INTERFACE_PROTOCOL,
            PROTOCOL_DECODE_READ | PROTOCOL_RELEASE_DECODER | PROTOCOL_RELEASE_ENCODER,
        ) => None,
        (INTERFACE_PROTOCOL, PROTOCOL_ENCODE) => dec::<Enc>(msg, enc)?.input.map(|i| i.handle),
        (INTERFACE_PROTOCOL, PROTOCOL_COMPACT_REQUEST) => {
            dec::<Cmp>(msg, enc)?.input.map(|i| i.handle)
        }
        _ => Some(dec::<wire::bundle::ExportRef>(msg, enc)?.handle),
    })
}

/// Export the ABI v3 entry for one `BundleAuthor` implementation.
#[macro_export]
macro_rules! export_native_bundle_v3 {
    ($bundle:ty, id = $id:literal, version = $version:expr $(,)?) => {
        #[cfg(panic = "abort")]
        compile_error!("native Rust bundles require panic unwinding for FFI isolation");
        #[unsafe(no_mangle)]
        unsafe extern "C" fn hya_v3_entry(
            host: *const $crate::__private::HostTable,
            output: *mut $crate::__private::BundleTable,
        ) -> $crate::__private::StatusCode {
            // SAFETY: the C ABI requires the host to supply live table prefixes.
            unsafe { $crate::__private::enter::<$bundle>($id, $version, host, output) }
        }
    };
}

#[doc(hidden)]
pub mod __private {
    use super::*;
    pub use hya_native_v3_wire::ffi::{BundleTable, HostTable, StatusCode};

    /// # Safety
    /// The host must supply ABI v3 table prefixes and guarantee their lifetimes.
    pub unsafe fn enter<B: BundleAuthor>(
        id: &'static str,
        ver: &'static str,
        host: *const HostTable,
        output: *mut BundleTable,
    ) -> StatusCode {
        let init = || {
            let bundle = B::new();
            let mut desc = bundle.describe();
            desc.bundle_id = id.into();
            desc.bundle_version = ver.into();
            desc.sdk = SDK_VERSION.into();
            desc.encodings = vec![
                wire::Encoding::Protobuf as i32,
                wire::Encoding::Protojson as i32,
            ];
            if desc.concurrency == Concurrency::Unspecified as i32 {
                desc.concurrency = Concurrency::Serial as i32;
            }
            let (concurrency, mut router) =
                (desc.concurrency(), Router(HashMap::new(), HashMap::new()));
            B::route(&mut router);
            let locks = (OnceLock::new(), Mutex::default(), Mutex::default());
            let exp = exported_handles(&desc);
            let cs = Arc::new(unsafe { Conduits::from_host(host) });
            let s = Arc::new(Generation(bundle, desc, locks, exp, router, cs));
            let (d, n) = (Arc::clone(&s), Arc::clone(&s));
            let binary = (!s.4.1.is_empty()).then(|| Arc::clone(&s) as Arc<dyn rt::BinaryDriver>);
            let cfg = Config {
                concurrency,
                bootstrap_encoding: ffi::ENCODING_PROTOJSON,
                dispatch: Box::new(move |req| {
                    let s = Arc::clone(&d);
                    Box::pin(async move { Response::from(s.dispatch(req).await) })
                }),
            };
            let cb = Callbacks {
                conduit_notify: Box::new(move |id, edge| n.5.notify(id, edge)),
                release_handles: Box::new(move |hs| {
                    lock(&s.2.2).extend(hs);
                    s.0.release_handles(hs);
                }),
                transfer_response_slabs: true,
            };
            (cfg, Some(cb), binary)
        };
        unsafe { rt::enter_managed_with_binary(id, host, output, init) }
    }
}
