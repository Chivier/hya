use crate::provider::ProviderError;
pub use crate::tool::host_runtime::{
    HeadlessRunPhase, HookPoint, NativeChatParamsInput, NativeCommandBeforeInput,
    NativeCommandBeforeOutcome, NativeCompactionAfterInput, NativeCompactionBeforeInput,
    NativeCompactionDecision, NativeCompactionTrigger, NativeHeadlessRunInput, NativeHook,
    NativeMessageUserBeforeInput, NativeModelFallbackInput, NativePermissionApproveInput,
    NativeProviderAccountSelectInput, NativeProviderAccountSelectOutcome,
    NativeProviderAttemptError, NativeProviderAttemptObservation, NativeSessionCloseInput,
    NativeSessionLifecycleInput, NativeSessionRestoreInput, NativeTextCompleteInput,
    NativeToolAfterInput, NativeToolAfterOutcome, NativeToolBeforeInput, NativeToolBeforeOutcome,
    NativeToolResult, NativeTurnStopInput, ProviderAccountCandidate, ToolVisibilityInput,
    ToolVisibilityOutcome,
};
use crate::tool::host_runtime::{HostError, NativeTurnAdmitInput, NativeTurnAdmitOutcome};
use crate::tool::{
    Action, AskOutcome, Decision, PermissionToolCall, Resource, effects::EffectClass,
};
use futures::future::BoxFuture;
pub use hya_domain::domain::hook_matcher::{HookMatcher, HookMode};
use hya_domain::domain::{Envelope, ModelRef, SessionId};
use serde_json::Value;
use std::cell::Cell;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::future::Future;
use std::path::Path;
#[cfg(test)]
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, PoisonError, RwLock};
#[cfg(test)]
use tokio::sync::mpsc;

pub use chat_params::{
    ChatParamsContext, ChatParamsHook, ChatParamsScalarPatch, ChatParamsScope, ChatParamsState,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModelFailureClass {
    Retryable,
    UnknownModel,
    Auth,
    InvalidRequest,
    Other,
}
impl ModelFailureClass {
    pub fn of(e: &ProviderError) -> Self {
        if e.is_retryable_before_stream() {
            return Self::Retryable;
        }
        match e {
            ProviderError::UnknownModel(_) => Self::UnknownModel,
            ProviderError::AuthExpired { .. }
            | ProviderError::HttpStatus {
                status: 401 | 403, ..
            } => Self::Auth,
            ProviderError::HttpStatus { status, .. } if (400..500).contains(status) => {
                Self::InvalidRequest
            }
            ProviderError::Incompatible(_) => Self::InvalidRequest,
            _ => Self::Other,
        }
    }
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Retryable => "retryable",
            Self::UnknownModel => "unknown_model",
            Self::Auth => "auth",
            Self::InvalidRequest => "invalid_request",
            Self::Other => "other",
        }
    }
}

struct ActivationCtx {
    session: SessionId,
    hooks: RwLock<Option<Arc<HookChain>>>,
    generation: Cell<u64>,
}
static NEXT_GEN: AtomicU64 = AtomicU64::new(1);
tokio::task_local! { static ACTIVATION: ActivationCtx; }

pub fn scope_activation_hooks<F: Future<Output = T>, T>(
    s: SessionId,
    h: Arc<HookChain>,
    f: F,
) -> impl Future<Output = T> {
    scope_optional_activation_hooks(s, Some(h), f)
}
pub async fn scope_optional_activation_hooks<F: Future<Output = T>, T>(
    session: SessionId,
    hooks: Option<Arc<HookChain>>,
    f: F,
) -> T {
    ACTIVATION
        .scope(
            ActivationCtx {
                session,
                hooks: RwLock::new(hooks),
                generation: Cell::new(NEXT_GEN.fetch_add(1, Ordering::Relaxed)),
            },
            Box::pin(f),
        )
        .await
}
pub fn activation_hook_generation(s: SessionId) -> u64 {
    ACTIVATION
        .try_with(|c| {
            if c.session == s {
                c.generation.get()
            } else {
                0
            }
        })
        .unwrap_or(0)
}
pub fn activation_hook_for(s: SessionId) -> Option<Arc<HookChain>> {
    ACTIVATION
        .try_with(|c| {
            (c.session == s).then(|| {
                #[cfg(test)]
                publish_counts::ACTIVATION_LOCKS.with(|n| n.set(n.get() + 1));
                c.hooks
                    .read()
                    .unwrap_or_else(PoisonError::into_inner)
                    .clone()
            })
        })
        .ok()
        .flatten()
        .flatten()
}
pub fn replace_activation_hooks(s: SessionId, h: Option<Arc<HookChain>>) {
    let _ = ACTIVATION.try_with(|c| {
        if c.session == s {
            *c.hooks.write().unwrap_or_else(PoisonError::into_inner) = h;
            c.generation.set(NEXT_GEN.fetch_add(1, Ordering::Relaxed));
        }
    });
}

pub use super::chat_params;

pub use super::tool_hooks::TurnHookGrants;
use super::tool_hooks::warn_id;
pub use super::tool_hooks::{BeforeHookOutcome, GUARD_FAILED_SAFE, HostHook, HostToolHook};

pub trait ScopedHook: Send + Sync {
    fn observes(&self, admits: &dyn Fn(&str) -> bool) -> bool;
    fn observe(&self, envelope: &Envelope, admits: &dyn Fn(&str) -> bool);
    fn observe_interaction<'a>(
        &'a self,
        _session: SessionId,
        _point: &'a str,
        _input: &'a Value,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async {})
    }
    fn invoke_declared<'a>(
        &'a self,
        session: Option<SessionId>,
        point: &'a str,
        input: Value,
    ) -> BoxFuture<'a, Result<Option<Value>, HostError>>;
}

macro_rules! entry_setters {
    ($($vis:vis fn $fn:ident ($($arg:ident: $ty:ty),*) { $field:ident = $val:expr })*) => {
        $(#[must_use] $vis fn $fn(mut self, $($arg: $ty),*) -> Self { self.$field = $val; self })*
    };
}

#[derive(Clone)]
pub(crate) struct HookMountContext {
    pub(crate) provider_id: Arc<str>,
    pub(crate) mount_table: Arc<crate::mount_table::BusMountTable>,
    pub(crate) generation: u64,
    pub(crate) explicit_mounts: bool,
}

#[derive(Clone)]
pub struct HookEntry {
    hook: Arc<dyn NativeHook>,
    admits: Option<Arc<BTreeSet<String>>>,
    events: bool,
    live_events: bool,
    _owner: Option<Arc<dyn crate::RuntimeSourceOwner>>,
    chat_params_scope: ChatParamsScope,
    chat_params_hook: Option<Arc<dyn ChatParamsHook>>,
    tool_hooks: Option<Arc<[HostToolHook]>>,
    scoped_hook: Option<Arc<dyn ScopedHook>>,
    mount: Option<HookMountContext>,
}
impl HookEntry {
    /// Identity only for comparisons while the entries remain alive. Like
    /// Arc::ptr_eq, this ignores trait-object metadata.
    pub(crate) fn identity(&self) -> *const () {
        Arc::as_ptr(&self.hook).cast()
    }

    pub fn new(hook: Arc<dyn NativeHook>) -> Self {
        Self {
            hook,
            admits: None,
            events: true,
            live_events: false,
            _owner: None,
            chat_params_scope: ChatParamsScope::default(),
            chat_params_hook: None,
            tool_hooks: None,
            scoped_hook: None,
            mount: None,
        }
    }
    pub(crate) fn scoped(hook: Arc<dyn NativeHook>, refs: &[String]) -> Self {
        Self {
            admits: Some(Arc::new(
                refs.iter()
                    .filter_map(|n| n.rsplit_once("/hook/").map(|(_, l)| l.to_string()))
                    .collect(),
            )),
            ..Self::new(hook)
        }
    }
    pub fn retaining(hook: Arc<dyn NativeHook>, owner: Arc<dyn crate::RuntimeSourceOwner>) -> Self {
        Self {
            tool_hooks: owner.tool_hooks(),
            _owner: Some(owner),
            ..Self::new(hook)
        }
    }
    pub fn restrict(self, refs: &[String]) -> Self {
        let narrowed =
            Self::scoped(Arc::clone(&self.hook), refs)
                .admits
                .map(|n| match &self.admits {
                    Some(cur) => Arc::new(n.intersection(cur).cloned().collect()),
                    None => n,
                });
        Self {
            admits: narrowed,
            ..self
        }
    }
    pub fn hook(&self) -> &Arc<dyn NativeHook> {
        &self.hook
    }
    entry_setters! {
        pub fn retain_owner(v: Arc<dyn crate::RuntimeSourceOwner>) { _owner = Some(v) }
        pub(crate) fn with_live_events() { live_events = true }
        pub(crate) fn without_events() { events = false }
        pub fn with_chat_params_hook(v: Arc<dyn ChatParamsHook>) { chat_params_hook = Some(v) }
        pub fn with_tool_hooks(v: Arc<[HostToolHook]>) { tool_hooks = Some(v) }
        pub fn with_scoped_hook(v: Arc<dyn ScopedHook>) { scoped_hook = Some(v) }
        pub(crate) fn with_mount_context(v: HookMountContext) { mount = Some(v) }
    }
    pub(crate) fn admits(&self, n: &str) -> bool {
        self.admits.as_ref().is_none_or(|s| s.contains(n))
    }
    fn handles(&self, pt: HookPoint) -> bool {
        self.admits(pt.name()) && self.hook.hook_points().contains(&pt)
    }
    fn declares(&self, pt: &str) -> bool {
        self.admits(pt) && self.hook.declared_points().iter().any(|p| p == pt)
    }
}

#[derive(Clone, Default)]
pub struct HookChain {
    entries: Vec<HookEntry>,
    scope_pin: Option<crate::catalog_scope::ScopePin>,
}
enum AfterEntry<'a> {
    Host(&'a HostToolHook),
    Native(&'a Arc<dyn NativeHook>),
}
/// Admission hooks resolve the bundle catalog. A missing entry usually means
/// the installed bundles changed under this server, e.g. after `hya update`.
fn admission_hook_error(hook_id: &str, error: HostError) -> HostError {
    match error {
        HostError::NotFound(m) => HostError::NotFound(format!(
            "turn admission hook `{hook_id}`: {m}; the installed bundles may have changed \
             since this server loaded them (for example after `hya update`): run `/reload` \
             on the session or `hya server restart`, then retry"
        )),
        other => other,
    }
}

macro_rules! chain_dispatch {
    (first_some $(pub async fn $n:ident ($($a:ident: $t:ty),*) -> Option<$r:ty> [$pt:ident, $l:literal] |$h:ident| $c:expr;)*) => {
        $(pub async fn $n(&self, $($a: $t),*) -> Option<$r> { for $h in self.matching(HookPoint::$pt) { match $c.await { Ok(Some(v)) => return Some(v), Ok(None) => {} Err(e) => warn_id($h.id(), $l, &e) } } None })*
    };
    (notify $(pub async fn $n:ident ($($a:ident: $t:ty),*) [$pt:ident, $l:literal] |$h:ident| $c:expr;)*) => {
        $(pub async fn $n(&self, $($a: $t),*) { for $h in self.matching(HookPoint::$pt) { if let Err(e) = $c.await { warn_id($h.id(), $l, &e); } } })*
    };
    (collect_some $(pub async fn $n:ident ($($a:ident: $t:ty),*) -> Vec<$r:ty> [$pt:ident, $l:literal] |$h:ident| $c:expr;)*) => {
        $(pub async fn $n(&self, $($a: $t),*) -> Vec<$r> { let mut out = Vec::new(); for $h in self.matching(HookPoint::$pt) { match $c.await { Ok(Some(v)) => out.push(v), Ok(None) => {} Err(e) => warn_id($h.id(), $l, &e) } } out })*
    };
    (rewrite_text $(pub async fn $n:ident ($i:ident: $t:ty) [$pt:ident, $l:literal];)*) => {
        $(pub async fn $n(&self, mut $i: $t) -> String { for h in self.matching(HookPoint::$pt) { match h.$n($i.clone()).await { Ok(t) => $i.text = t, Err(e) => warn_id(h.id(), $l, &e) } } $i.text })*
    };
    (fold_or $(pub async fn $n:ident ($i:ident: $t:ty) [$pt:ident, $l:literal];)*) => {
        $(pub async fn $n(&self, $i: $t) -> bool { let mut out = false; for h in self.matching(HookPoint::$pt) { match h.$n($i.clone()).await { Ok(v) => out |= v, Err(e) => warn_id(h.id(), $l, &e) } } out })*
    };
}

impl HookChain {
    pub async fn observe_pending_interaction(
        &self,
        session: SessionId,
        point: &str,
        input: &Value,
    ) {
        for entry in self.ordered_entries_for(point, |e| e.admits(point)) {
            if let Some(hook) = &entry.scoped_hook {
                hook.observe_interaction(session, point, input).await;
            }
        }
    }

    pub fn new(entries: Vec<HookEntry>) -> Self {
        #[cfg(test)]
        publish_counts::CHAIN_BUILDS.with(|n| n.set(n.get() + 1));
        Self {
            entries,
            scope_pin: None,
        }
    }
    pub fn with_scope_pin(mut self, pin: Option<crate::catalog_scope::ScopePin>) -> Self {
        self.scope_pin = pin;
        self
    }
    pub fn scope_pin(&self) -> Option<crate::catalog_scope::ScopePin> {
        self.scope_pin.clone()
    }
    /// Preserve every process entry and the first occurrence of each added
    /// identity. Admission and point checks must occur *after* deduplication.
    pub(crate) fn with_distinct_hooks(&self, extra: impl Iterator<Item = HookEntry>) -> Self {
        let mut entries = self.entries.clone();
        let mut seen: HashSet<_> = entries.iter().map(HookEntry::identity).collect();
        entries.extend(extra.filter(|entry| seen.insert(entry.identity())));
        Self::new(entries)
    }
    pub(crate) fn resolved_for_point(self, point: &str) -> Self {
        let pin = self.scope_pin.clone();
        let entries: Vec<HookEntry> = self
            .ordered_entries_for(point, |_| true)
            .into_iter()
            .cloned()
            .collect();
        Self::new(entries).with_scope_pin(pin)
    }
    fn authoritative_mount_table(&self) -> Option<&Arc<crate::mount_table::BusMountTable>> {
        let mut best: Option<(u64, &Arc<crate::mount_table::BusMountTable>)> = None;
        for entry in &self.entries {
            if let Some(ctx) = &entry.mount
                && best.is_none_or(|(g, _)| ctx.generation >= g)
            {
                best = Some((ctx.generation, &ctx.mount_table));
            }
        }
        best.map(|(_, t)| t)
    }
    fn has_mount_resolution(&self, point_name: &str) -> bool {
        let mp = format!("hya.hook/{point_name}");
        self.authoritative_mount_table()
            .is_some_and(|t| t.get(&mp).is_some())
    }
    fn mount_allows(&self, entry: &HookEntry, point_name: &str) -> bool {
        use crate::mount_table::ResolvedMount;
        let Some(ctx) = &entry.mount else {
            return true;
        };
        let table = self.authoritative_mount_table().unwrap_or(&ctx.mount_table);
        let mp = format!("hya.hook/{point_name}");
        let pid = ctx.provider_id.as_ref();
        match table.get(&mp) {
            Some(ResolvedMount::Pipeline(pipeline)) => {
                if pipeline
                    .rejected_cyclic
                    .iter()
                    .any(|n| n.provider_id == pid)
                {
                    false
                } else if pipeline.chain.iter().any(|n| n.provider_id == pid) {
                    true
                } else if ctx.explicit_mounts || Arc::ptr_eq(&ctx.mount_table, table) {
                    false
                } else {
                    ctx.mount_table
                        .pipeline(&mp)
                        .is_none_or(|p| !p.rejected_cyclic.iter().any(|n| n.provider_id == pid))
                }
            }
            Some(ResolvedMount::FanOut(fan_out)) => {
                if fan_out.providers.iter().any(|n| n.provider_id == pid) {
                    true
                } else {
                    !(ctx.explicit_mounts || Arc::ptr_eq(&ctx.mount_table, table))
                }
            }
            Some(ResolvedMount::Exclusive(_)) => false,
            None => !ctx.explicit_mounts,
        }
    }
    fn ordered_entries_for<'a>(
        &'a self,
        point_name: &str,
        filter: impl Fn(&HookEntry) -> bool,
    ) -> Vec<&'a HookEntry> {
        use crate::mount_table::ResolvedMount;
        let eligible: Vec<(usize, &'a HookEntry)> = self
            .entries
            .iter()
            .enumerate()
            .filter(|(_, e)| filter(e))
            .collect();
        if eligible.is_empty() {
            return Vec::new();
        }
        let Some(table) = self.authoritative_mount_table() else {
            return eligible.into_iter().map(|(_, e)| e).collect();
        };
        let mp = format!("hya.hook/{point_name}");
        match table.get(&mp) {
            Some(ResolvedMount::Pipeline(pipeline)) => {
                let rank: HashMap<&str, usize> = pipeline
                    .chain
                    .iter()
                    .enumerate()
                    .map(|(i, n)| (n.provider_id.as_str(), i))
                    .collect();
                let rejected: HashSet<&str> = pipeline
                    .rejected_cyclic
                    .iter()
                    .map(|n| n.provider_id.as_str())
                    .collect();
                let mut keyed: Vec<((u8, usize, usize), &'a HookEntry)> =
                    eligible
                        .into_iter()
                        .filter_map(|(orig_idx, entry)| {
                            let Some(ctx) = &entry.mount else {
                                return Some(((0, orig_idx, orig_idx), entry));
                            };
                            let pid = ctx.provider_id.as_ref();
                            if rejected.contains(pid) {
                                return None;
                            }
                            if let Some(&r) = rank.get(pid) {
                                return Some(((1, r, orig_idx), entry));
                            }
                            if ctx.explicit_mounts || Arc::ptr_eq(&ctx.mount_table, table) {
                                return None;
                            }
                            if ctx.mount_table.pipeline(&mp).is_some_and(|p| {
                                p.rejected_cyclic.iter().any(|n| n.provider_id == pid)
                            }) {
                                return None;
                            }
                            Some(((2, orig_idx, orig_idx), entry))
                        })
                        .collect();
                keyed.sort_by_key(|(k, _)| *k);
                keyed.into_iter().map(|(_, e)| e).collect()
            }
            Some(ResolvedMount::FanOut(fan_out)) => {
                let rank: HashMap<&str, usize> = fan_out
                    .providers
                    .iter()
                    .enumerate()
                    .map(|(i, n)| (n.provider_id.as_str(), i))
                    .collect();
                let mut keyed: Vec<((u8, usize, usize), &'a HookEntry)> = eligible
                    .into_iter()
                    .filter_map(|(orig_idx, entry)| {
                        let Some(ctx) = &entry.mount else {
                            return Some(((0, orig_idx, orig_idx), entry));
                        };
                        let pid = ctx.provider_id.as_ref();
                        if let Some(&r) = rank.get(pid) {
                            return Some(((1, r, orig_idx), entry));
                        }
                        if ctx.explicit_mounts || Arc::ptr_eq(&ctx.mount_table, table) {
                            return None;
                        }
                        Some(((2, orig_idx, orig_idx), entry))
                    })
                    .collect();
                keyed.sort_by_key(|(k, _)| *k);
                keyed.into_iter().map(|(_, e)| e).collect()
            }
            Some(ResolvedMount::Exclusive(_)) => eligible
                .into_iter()
                .filter(|(_, e)| e.mount.is_none())
                .map(|(_, e)| e)
                .collect(),
            None => eligible
                .into_iter()
                .filter(|(_, e)| !e.mount.as_ref().is_some_and(|ctx| ctx.explicit_mounts))
                .map(|(_, e)| e)
                .collect(),
        }
    }
    pub fn of_hooks(hooks: impl IntoIterator<Item = Arc<dyn NativeHook>>) -> Self {
        Self::new(hooks.into_iter().map(HookEntry::new).collect())
    }
    pub fn concat<'a>(chains: impl IntoIterator<Item = &'a HookChain>) -> Self {
        Self::new(
            chains
                .into_iter()
                .flat_map(|c| c.entries.iter().cloned())
                .collect(),
        )
    }
    pub fn push(&mut self, entry: HookEntry) {
        self.entries.push(entry);
    }
    pub fn entries(&self) -> &[HookEntry] {
        &self.entries
    }
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
    fn matching(&self, pt: HookPoint) -> impl Iterator<Item = &Arc<dyn NativeHook>> {
        self.ordered_entries_for(pt.name(), move |e| e.handles(pt))
            .into_iter()
            .map(HookEntry::hook)
    }
    pub fn handles(&self, pt: HookPoint) -> bool {
        self.matching(pt).next().is_some()
    }
    pub fn observes(&self, live: bool) -> bool {
        self.entries.iter().any(|e| {
            e.events
                && (!live || e.live_events)
                && e.scoped_hook.as_ref().map_or_else(
                    || {
                        e.handles(HookPoint::EventObserve)
                            && self.mount_allows(e, HookPoint::EventObserve.name())
                    },
                    |h| h.observes(&|n| e.admits(n) && self.mount_allows(e, n)),
                )
        })
    }
    pub fn dispatch_event(&self, env: &Envelope) {
        self.enqueue_scoped_events(env);
        self.dispatch_legacy_event(env);
    }
    pub fn enqueue_scoped_events(&self, env: &Envelope) -> bool {
        let live = env.seq.0 == 0;
        let legacy = !self
            .ordered_entries_for(HookPoint::EventObserve.name(), |e| {
                e.events
                    && (!live || e.live_events)
                    && e.scoped_hook.is_none()
                    && e.handles(HookPoint::EventObserve)
            })
            .is_empty();
        for e in self.entries.iter().filter(|e| {
            e.events
                && (!live || e.live_events)
                && e.scoped_hook
                    .as_ref()
                    .is_some_and(|h| h.observes(&|n| e.admits(n) && self.mount_allows(e, n)))
        }) {
            if let Some(h) = &e.scoped_hook {
                h.observe(env, &|n| e.admits(n) && self.mount_allows(e, n));
            }
        }
        legacy
    }
    pub fn dispatch_legacy_event(&self, env: &Envelope) {
        let live = env.seq.0 == 0;
        for e in self.ordered_entries_for(HookPoint::EventObserve.name(), |e| {
            e.scoped_hook.is_none()
                && e.events
                && (!live || e.live_events)
                && e.handles(HookPoint::EventObserve)
        }) {
            e.hook.on_event(env);
        }
    }
    pub fn is_healthy(&self) -> bool {
        self.entries.iter().all(|e| e.hook.is_healthy())
    }
    pub fn permission_identity(&self) -> Option<[u8; 32]> {
        use sha2::{Digest, Sha256};
        let mut b = b"hya.hook.permission-chain/v1".to_vec();
        for e in &self.entries {
            if !e.admits(HookPoint::PermissionAsk.name()) {
                return None;
            }
        }
        let entries = if self.has_mount_resolution(HookPoint::PermissionAsk.name()) {
            self.ordered_entries_for(HookPoint::PermissionAsk.name(), |e| {
                e.handles(HookPoint::PermissionAsk)
            })
        } else {
            self.entries.iter().collect()
        };
        for e in entries {
            b.extend_from_slice(&e.hook.permission_identity()?);
        }
        Some(Sha256::digest(b).into())
    }
    pub async fn permission_ask_with_expiry(
        &self,
        session: Option<SessionId>,
        agent: Option<&str>,
        call: Option<&PermissionToolCall>,
        action: Action,
        resource: &Resource,
    ) -> AskOutcome {
        let mut expires_after = None;
        for hook in self.matching(HookPoint::PermissionAsk) {
            match hook
                .permission_ask_with_expiry(session, agent, call, action.clone(), resource)
                .await
            {
                Ok((Some(decision), _)) => return (Some(decision), None),
                Ok((None, timeout)) => {
                    expires_after = expires_after
                        .into_iter()
                        .chain(timeout.filter(|d| !d.is_zero()))
                        .min()
                }
                Err(e) => warn_id(hook.id(), "permission.ask", &e),
            }
        }
        (None, expires_after)
    }
    chain_dispatch! { first_some
        pub async fn permission_ask(session: Option<SessionId>, action: Action, resource: &Resource) -> Option<Decision> [PermissionAsk, "permission.ask"] |h| h.permission_ask(session, action.clone(), resource);
        pub async fn permission_approve(input: NativePermissionApproveInput) -> Option<Decision> [PermissionApprove, "permission.approve"] |h| h.permission_approve(input.clone());
        pub async fn model_fallback(input: NativeModelFallbackInput) -> Option<ModelRef> [ModelFallback, "model.fallback"] |h| h.model_fallback(input.clone());
        pub async fn provider_select_account(input: NativeProviderAccountSelectInput) -> Option<NativeProviderAccountSelectOutcome> [ProviderSelectAccount, "provider.select_account"] |h| h.provider_select_account(input.clone());
    }
    chain_dispatch! { notify
        pub async fn compaction_after(input: NativeCompactionAfterInput) [CompactionAfter, "compaction.after"] |h| h.compaction_after(input.clone());
        pub async fn session_start(session: SessionId) [SessionStart, "session.start"] |h| h.session_start(NativeSessionLifecycleInput { session });
        pub async fn provider_attempt(input: NativeProviderAttemptObservation) [ProviderAttempt, "provider.attempt"] |h| h.provider_attempt(input.clone());
    }
    pub async fn session_end(&self, session: SessionId) {
        for entry in &self.entries {
            entry.hook.evict_session(session);
        }
        for h in self.matching(HookPoint::SessionEnd) {
            if let Err(e) = h.session_end(NativeSessionLifecycleInput { session }).await {
                warn_id(h.id(), "session.end", &e);
            }
        }
    }
    chain_dispatch! { collect_some
        pub async fn headless_run(input: NativeHeadlessRunInput) -> Vec<String> [HeadlessRun, "run.headless"] |h| h.headless_run(input.clone());
        pub async fn session_restore(session: SessionId) -> Vec<String> [SessionRestore, "session.restore"] |h| h.session_restore(NativeSessionRestoreInput { session });
    }
    chain_dispatch! { rewrite_text
        pub async fn text_complete(input: NativeTextCompleteInput) [TextComplete, "text.complete"];
        pub async fn message_user_before(input: NativeMessageUserBeforeInput) [MessageUserBefore, "message.user.before"];
    }
    pub async fn tool_visibility(&self, input: ToolVisibilityInput) -> ToolVisibilityOutcome {
        let (mut rem, mut hidden, mut allow_only) =
            (input.candidate_tools.clone(), Vec::new(), false);
        for h in self.matching(HookPoint::ToolVisibility) {
            match h
                .tool_visibility(ToolVisibilityInput {
                    candidate_tools: rem.clone(),
                    ..input.clone()
                })
                .await
            {
                Ok(ToolVisibilityOutcome::Preserve) => {}
                Ok(ToolVisibilityOutcome::Hide { tools }) => {
                    rem.retain(|n| !tools.contains(n));
                    for t in tools {
                        if !hidden.contains(&t) {
                            hidden.push(t);
                        }
                    }
                }
                Ok(ToolVisibilityOutcome::AllowOnly { tools }) => {
                    rem.retain(|n| tools.contains(n));
                    allow_only = true;
                }
                Err(e) => warn_id(h.id(), "tool.visibility", &e),
            }
        }
        if allow_only {
            ToolVisibilityOutcome::AllowOnly { tools: rem }
        } else if !hidden.is_empty() {
            ToolVisibilityOutcome::Hide { tools: hidden }
        } else {
            ToolVisibilityOutcome::Preserve
        }
    }
    pub async fn command_execute_before(
        &self,
        mut input: NativeCommandBeforeInput,
    ) -> NativeCommandBeforeOutcome {
        for h in self.matching(HookPoint::CommandExecuteBefore) {
            match h.command_execute_before(input.clone()).await {
                Ok(NativeCommandBeforeOutcome::Continue { text }) => input.text = text,
                Ok(c @ NativeCommandBeforeOutcome::ExecuteUserTool { .. }) => return c,
                Err(e) => warn_id(h.id(), "command.execute.before", &e),
            }
        }
        NativeCommandBeforeOutcome::Continue { text: input.text }
    }
    pub async fn turn_admit(&self, input: NativeTurnAdmitInput) -> Result<Vec<String>, HostError> {
        let mut steering = Vec::new();
        for h in self.matching(HookPoint::TurnAdmit) {
            let outcome = h
                .turn_admit(input.clone())
                .await
                .map_err(|e| admission_hook_error(h.id(), e))?;
            match outcome {
                NativeTurnAdmitOutcome::Admit => {}
                NativeTurnAdmitOutcome::Defer { until } => until.await.map_err(|_| {
                    HostError::Unavailable(format!("admission hook `{}` dropped readiness", h.id()))
                })?,
                NativeTurnAdmitOutcome::Refuse { reason } => {
                    return Err(HostError::InvalidInput(reason));
                }
                NativeTurnAdmitOutcome::Steer { message } => steering.push(message),
            }
        }
        Ok(steering)
    }
    pub async fn chat_params(
        &self,
        ctx: ChatParamsContext,
        req: &mut crate::provider::CompletionRequest,
    ) {
        self.chat_params_with_edits(ctx, req).await;
    }
    pub async fn chat_params_with_edits(
        &self,
        ctx: ChatParamsContext,
        req: &mut crate::provider::CompletionRequest,
    ) -> chat_params::ChatParamsEdits {
        let mut st = ChatParamsState::new(req);
        for e in self.ordered_entries_for(HookPoint::ChatParams.name(), |e| {
            e.handles(HookPoint::ChatParams)
        }) {
            if let Some(h) = e
                .chat_params_hook
                .as_deref()
                .or_else(|| e._owner.as_deref().and_then(|o| o.chat_params_hook()))
            {
                h.patch_chat_params(&ctx, &mut st).await;
                continue;
            }
            let (scope, scalars) = (e.chat_params_scope, st.scalar_params());
            let mut params = scalars.clone();
            st.add_history_if(scope, &mut params, |_| true);
            let inp = NativeChatParamsInput {
                session: ctx.session,
                root_session: ctx.root_session,
                agent: ctx.agent.clone(),
                message: ctx.message,
                params: Value::Object(params),
            };
            if let Err(err) = e
                .hook
                .chat_params(inp)
                .await
                .and_then(|o| st.apply_native_patch(scope, &scalars, o))
            {
                warn_id(e.hook.id(), "chat.params", &err);
            }
        }
        st.finish()
    }
    pub async fn tool_execute_before(
        &self,
        input: NativeToolBeforeInput,
    ) -> NativeToolBeforeOutcome {
        self.dispatch_tool_before(input, None, &TurnHookGrants::default(), Path::new("."))
            .await
    }
    pub async fn dispatch_tool_before(
        &self,
        input: NativeToolBeforeInput,
        eff: Option<EffectClass>,
        cache: &TurnHookGrants,
        wd: &Path,
    ) -> NativeToolBeforeOutcome {
        let mut shared = Arc::new(input);
        for e in self.ordered_entries_for(HookPoint::ToolExecuteBefore.name(), |e| {
            e.handles(HookPoint::ToolExecuteBefore)
        }) {
            if let Some(hooks) = &e.tool_hooks {
                for h in hooks.iter() {
                    if !h.handles(HookPoint::ToolExecuteBefore)
                        || !h.matches(&shared.tool, eff, None)
                    {
                        continue;
                    }
                    match h.before(&shared, cache, eff, wd).await {
                        BeforeHookOutcome::Rewrite(i) => Arc::make_mut(&mut shared).input = i,
                        BeforeHookOutcome::Veto(reason) => {
                            return NativeToolBeforeOutcome::Veto { reason };
                        }
                        BeforeHookOutcome::Continue | BeforeHookOutcome::Grant { .. } => {}
                    }
                }
            } else {
                match e.hook.tool_execute_before((*shared).clone()).await {
                    Ok(NativeToolBeforeOutcome::Continue { input }) => {
                        Arc::make_mut(&mut shared).input = input
                    }
                    Ok(v @ NativeToolBeforeOutcome::Veto { .. }) => return v,
                    Err(err) => {
                        warn_id(e.hook.id(), "tool.execute.before", &err);
                        return NativeToolBeforeOutcome::Veto {
                            reason: format!("{GUARD_FAILED_SAFE}: {} ({err})", e.hook.id()),
                        };
                    }
                }
            }
        }
        NativeToolBeforeOutcome::Continue {
            input: Arc::unwrap_or_clone(shared).input,
        }
    }
    pub fn needs_before_effects(&self, n: &str, par: bool) -> bool {
        self.ordered_entries_for(HookPoint::ToolExecuteBefore.name(), |e| {
            e.handles(HookPoint::ToolExecuteBefore)
        })
        .into_iter()
        .any(|e| {
            e.tool_hooks
                .as_ref()
                .map_or(par, |hs| hs.iter().any(|h| h.needs_before_effects(n, par)))
        })
    }
    pub fn has_tool_after(&self, n: &str, eff: Option<EffectClass>) -> bool {
        self.after_entries(n, eff, None).next().is_some()
    }
    pub fn needs_ordered_tool_after(&self, n: &str, eff: Option<EffectClass>) -> bool {
        self.after_entries(n, eff, None).any(|e| match e {
            AfterEntry::Host(h) => h.requires_ordered_completion(),
            AfterEntry::Native(_) => true,
        })
    }
    fn after_entries<'a>(
        &'a self,
        n: &'a str,
        eff: Option<EffectClass>,
        notices: Option<bool>,
    ) -> impl Iterator<Item = AfterEntry<'a>> {
        self.ordered_entries_for(HookPoint::ToolExecuteAfter.name(), |e| {
            e.handles(HookPoint::ToolExecuteAfter)
        })
        .into_iter()
        .flat_map(move |e| {
            let explicit = e
                .tool_hooks
                .as_deref()
                .into_iter()
                .flatten()
                .filter(move |h| {
                    h.handles(HookPoint::ToolExecuteAfter) && h.matches(n, eff, notices)
                })
                .map(AfterEntry::Host);
            e.tool_hooks
                .is_none()
                .then_some(AfterEntry::Native(&e.hook))
                .into_iter()
                .chain(explicit)
        })
    }
    pub async fn tool_execute_after(&self, input: NativeToolAfterInput) -> NativeToolResult {
        self.dispatch_tool_after(input.clone(), None)
            .await
            .unwrap_or(input.result)
    }
    pub async fn dispatch_tool_after(
        &self,
        input: NativeToolAfterInput,
        eff: Option<EffectClass>,
    ) -> Option<NativeToolResult> {
        let shared = Arc::new(input);
        let mut cur = Arc::clone(&shared);
        for e in self.after_entries(&shared.tool, eff, Some(shared.notices)) {
            let res = match e {
                AfterEntry::Host(h) => h.after(&cur).await,
                AfterEntry::Native(h) => match h.tool_execute_after((*cur).clone()).await {
                    Ok(NativeToolAfterOutcome::Continue { result }) => Some(result),
                    Err(err) => {
                        warn_id(h.id(), "tool.execute.after", &err);
                        None
                    }
                },
            };
            if let Some(res) = res
                && res != cur.result
            {
                Arc::make_mut(&mut cur).result = res;
            }
        }
        (cur.result != shared.result).then(|| Arc::unwrap_or_clone(cur).result)
    }
    pub async fn compaction_before(
        &self,
        input: NativeCompactionBeforeInput,
    ) -> NativeCompactionDecision {
        let mut repl = None;
        for h in self.matching(HookPoint::CompactionBefore) {
            match h.compaction_before(input.clone()).await {
                Ok(NativeCompactionDecision::Proceed) => {}
                Ok(NativeCompactionDecision::Replace { instructions }) => repl = Some(instructions),
                Ok(skip @ NativeCompactionDecision::Skip { .. }) => return skip,
                Err(e) => warn_id(h.id(), "compaction.before", &e),
            }
        }
        repl.map_or(NativeCompactionDecision::Proceed, |instructions| {
            NativeCompactionDecision::Replace { instructions }
        })
    }
    chain_dispatch! { fold_or pub async fn turn_stop(input: NativeTurnStopInput) [TurnStop, "turn.stop"]; }
    pub async fn session_close(&self, input: NativeSessionCloseInput) -> Result<(), HostError> {
        let mut hooks: Vec<_> = self.matching(HookPoint::SessionClose).collect();
        if !self.has_mount_resolution(HookPoint::SessionClose.name()) {
            hooks.reverse();
        }
        for h in hooks {
            h.session_close(input.clone()).await?;
        }
        Ok(())
    }
    pub async fn runtime_restored(&self) -> Result<(), HostError> {
        let mut first = None;
        for h in self.matching(HookPoint::RuntimeRestored) {
            if let Err(e) = h.runtime_restored().await {
                warn_id(h.id(), "runtime.restored", &e);
                first.get_or_insert(e);
            }
        }
        first.map_or(Ok(()), Err)
    }
    pub fn declares(&self, pt: &str) -> bool {
        !self.ordered_entries_for(pt, |e| e.declares(pt)).is_empty()
    }
    #[cfg(test)]
    pub(crate) async fn invoke_declared(&self, pt: &str, input: Value) -> Option<Value> {
        self.invoke_declared_in(None, pt, input).await
    }
    pub async fn invoke_declared_in(
        &self,
        session: Option<SessionId>,
        pt: &str,
        input: Value,
    ) -> Option<Value> {
        let mut entries = self.ordered_entries_for(pt, |e| e.declares(pt));
        if !self.has_mount_resolution(pt) {
            entries.reverse();
        }
        for e in entries {
            let r = match &e.scoped_hook {
                Some(h) => h.invoke_declared(session, pt, input.clone()).await,
                None => e.hook.invoke_declared(pt, input.clone()).await,
            };
            match r {
                Ok(Some(v)) => return Some(v),
                Ok(None) => {}
                Err(err) => warn_id(e.hook.id(), pt, &err),
            }
        }
        None
    }
}

#[cfg(test)]
pub(crate) mod publish_counts {
    use std::cell::Cell;
    thread_local! {
        pub(crate) static PLUGIN_LOCKS: Cell<usize> = const { Cell::new(0) };
        pub(crate) static ACTIVATION_LOCKS: Cell<usize> = const { Cell::new(0) };
        pub(crate) static CHAIN_BUILDS: Cell<usize> = const { Cell::new(0) };
        pub(crate) static LIVE_CLOCKS: Cell<usize> = const { Cell::new(0) };
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use hya_domain::domain::{Message, MessageId};
    use serde_json::json;

    struct TestHook {
        name: &'static str,
        declared: Vec<String>,
        fail_msg: bool,
        refuse: bool,
        perm: Option<Decision>,
        calls: Arc<Mutex<Vec<String>>>,
    }
    impl TestHook {
        fn named(name: &'static str) -> Arc<dyn NativeHook> {
            Arc::new(Self {
                name,
                declared: vec!["test/bundle:point".into()],
                fail_msg: false,
                refuse: false,
                perm: None,
                calls: Arc::default(),
            })
        }
    }
    #[test]
    fn hya_bus_chain_preserves_process_duplicates_and_first_admission() {
        let process = TestHook::named("process");
        let repeated = TestHook::named("same");
        let later = TestHook::named("same");
        let prefix = HookChain::of_hooks([Arc::clone(&process), Arc::clone(&process)]);
        let entries = [
            HookEntry::new(process),
            HookEntry::scoped(Arc::clone(&repeated), &["test/hook/event".into()]),
            HookEntry::new(Arc::clone(&repeated)),
            HookEntry::new(Arc::clone(&later)),
        ];
        let actual = prefix.with_distinct_hooks(entries.into_iter());
        assert_eq!(actual.entries().len(), 4);
        assert!(Arc::ptr_eq(actual.entries()[2].hook(), &repeated));
        assert!(!actual.entries()[2].admits("test/bundle:point"));
        assert!(Arc::ptr_eq(actual.entries()[3].hook(), &later));
        assert!(actual.entries()[3].admits("test/bundle:point"));
    }

    impl NativeHook for TestHook {
        fn id(&self) -> &str {
            self.name
        }
        fn hook_points(&self) -> &[HookPoint] {
            &HookPoint::ALL
        }
        fn declared_points(&self) -> &[String] {
            &self.declared
        }
        fn message_user_before<'a>(
            &'a self,
            i: NativeMessageUserBeforeInput,
        ) -> BoxFuture<'a, Result<String, HostError>> {
            Box::pin(async move {
                if self.fail_msg {
                    Err(HostError::Internal("boom".into()))
                } else {
                    Ok(format!("{}{}", self.name, i.text))
                }
            })
        }
        fn model_fallback<'a>(
            &'a self,
            _: NativeModelFallbackInput,
        ) -> BoxFuture<'a, Result<Option<ModelRef>, HostError>> {
            Box::pin(async move { Ok((self.name != "defer").then(|| ModelRef::new(self.name))) })
        }
        fn invoke_declared<'a>(
            &'a self,
            _: &'a str,
            _: Value,
        ) -> BoxFuture<'a, Result<Option<Value>, HostError>> {
            Box::pin(async move { Ok(Some(json!(self.name))) })
        }
        fn permission_ask<'a>(
            &'a self,
            _: Option<SessionId>,
            _: Action,
            _: &'a Resource,
        ) -> BoxFuture<'a, Result<Option<Decision>, HostError>> {
            Box::pin(async move { Ok(self.perm.clone()) })
        }
        fn turn_stop<'a>(
            &'a self,
            _: NativeTurnStopInput,
        ) -> BoxFuture<'a, Result<bool, HostError>> {
            Box::pin(async move {
                self.calls
                    .lock()
                    .unwrap()
                    .push(format!("{}:stop", self.name));
                Ok(self.refuse)
            })
        }
        fn session_close<'a>(
            &'a self,
            _: NativeSessionCloseInput,
        ) -> BoxFuture<'a, Result<(), HostError>> {
            Box::pin(async move {
                self.calls
                    .lock()
                    .unwrap()
                    .push(format!("{}:close", self.name));
                if self.refuse {
                    Err(HostError::InvalidInput(format!("{} refuses", self.name)))
                } else {
                    Ok(())
                }
            })
        }
        fn headless_run<'a>(
            &'a self,
            i: NativeHeadlessRunInput,
        ) -> BoxFuture<'a, Result<Option<String>, HostError>> {
            Box::pin(async move {
                Ok((i.phase == HeadlessRunPhase::End).then(|| format!("{} pending", self.name)))
            })
        }
        fn session_restore<'a>(
            &'a self,
            _: NativeSessionRestoreInput,
        ) -> BoxFuture<'a, Result<Option<String>, HostError>> {
            Box::pin(async move { Ok(Some(format!("{} restored", self.name))) })
        }
        fn runtime_restored<'a>(&'a self) -> BoxFuture<'a, Result<(), HostError>> {
            Box::pin(async move {
                self.calls
                    .lock()
                    .unwrap()
                    .push(format!("{}:restored", self.name));
                if self.refuse {
                    Err(HostError::Unavailable(format!(
                        "{} cannot restore",
                        self.name
                    )))
                } else {
                    Ok(())
                }
            })
        }
    }

    struct DeferHook;
    impl NativeHook for DeferHook {
        fn id(&self) -> &str {
            "defer"
        }
        fn hook_points(&self) -> &[HookPoint] {
            &HookPoint::ALL
        }
    }

    #[tokio::test]
    async fn hook_chain_dispatch_scoping_lifecycle_and_permissions() {
        let session = SessionId::new();
        scope_optional_activation_hooks(session, None, async {
            assert!(activation_hook_for(session).is_none());
            replace_activation_hooks(session, Some(Arc::new(HookChain::default())));
            assert!(activation_hook_for(session).is_some());
            replace_activation_hooks(session, None);
            assert!(activation_hook_for(session).is_none());
        })
        .await;

        let fb_in = NativeModelFallbackInput {
            session,
            root_session: session,
            agent: None,
            message: MessageId::new(),
            model: ModelRef::new("alpha"),
            error_class: ModelFailureClass::Retryable.as_str().into(),
            error_message: "reset".into(),
            attempt: 1,
            tried: vec![ModelRef::new("alpha")],
        };
        let fb_chain = HookChain::of_hooks([
            Arc::new(DeferHook) as Arc<dyn NativeHook>,
            TestHook::named("beta"),
            TestHook::named("gamma"),
        ]);
        assert_eq!(
            fb_chain.model_fallback(fb_in.clone()).await,
            Some(ModelRef::new("beta"))
        );
        assert_eq!(
            HookChain::of_hooks([Arc::new(DeferHook) as Arc<dyn NativeHook>])
                .model_fallback(fb_in)
                .await,
            None
        );

        let failing: Arc<dyn NativeHook> = Arc::new(TestHook {
            name: "fail",
            declared: vec![],
            fail_msg: true,
            refuse: false,
            perm: None,
            calls: Arc::default(),
        });
        let rw = HookChain::new(vec![
            HookEntry::new(TestHook::named("a")),
            HookEntry::new(failing),
            HookEntry::scoped(TestHook::named("x"), &["acme/hook/chat.params".into()]),
            HookEntry::new(TestHook::named("b")),
        ]);
        assert_eq!(
            rw.message_user_before(NativeMessageUserBeforeInput {
                session,
                text: "body".into()
            })
            .await,
            "babody"
        );

        let decl = HookChain::new(vec![
            HookEntry::new(TestHook::named("early")),
            HookEntry::new(TestHook::named("late")),
            HookEntry::scoped(TestHook::named("hidden"), &["acme/hook/event".into()]),
        ]);
        assert!(decl.declares("test/bundle:point") && !decl.declares("other/bundle:point"));
        assert_eq!(
            decl.invoke_declared("test/bundle:point", Value::Null).await,
            Some(json!("late"))
        );

        let calls = Arc::new(Mutex::new(Vec::new()));
        let mk = |name, refuse, perm| {
            Arc::new(TestHook {
                name,
                declared: vec![],
                fail_msg: false,
                refuse,
                perm,
                calls: Arc::clone(&calls),
            }) as Arc<dyn NativeHook>
        };
        let lc = HookChain::of_hooks([
            mk("first", true, None),
            mk(
                "second",
                false,
                Some(Decision::Reject {
                    feedback: Some("no".into()),
                }),
            ),
            mk("third", false, Some(Decision::AllowOnce)),
        ]);
        assert_eq!(
            lc.session_close(NativeSessionCloseInput { session }).await,
            Err(HostError::InvalidInput("first refuses".into()))
        );
        assert_eq!(
            std::mem::take(&mut *calls.lock().unwrap()),
            ["third:close", "second:close", "first:close"]
        );
        assert!(
            lc.turn_stop(NativeTurnStopInput {
                session,
                cause: hya_domain::domain::FinishCause::UserCancel
            })
            .await
        );
        assert_eq!(
            lc.runtime_restored().await,
            Err(HostError::Unavailable("first cannot restore".into()))
        );
        assert_eq!(
            lc.headless_run(NativeHeadlessRunInput {
                session,
                phase: HeadlessRunPhase::End
            })
            .await,
            ["first pending", "second pending", "third pending"]
        );
        assert_eq!(
            lc.session_restore(session).await,
            ["first restored", "second restored", "third restored"]
        );

        let res = Resource::Command("ls".into());
        assert!(matches!(
            lc.permission_ask(None, Action::Bash, &res).await,
            Some(Decision::Reject { .. })
        ));
        let allow_hook = mk("allow", false, Some(Decision::AllowOnce));
        assert!(
            HookChain::new(vec![HookEntry::scoped(
                Arc::clone(&allow_hook),
                &["acme/hook/event".into()]
            )])
            .permission_ask(None, Action::Bash, &res)
            .await
            .is_none()
        );
        assert!(matches!(
            HookChain::new(vec![HookEntry::scoped(
                allow_hook,
                &["acme/hook/permission.ask".into()]
            )])
            .permission_ask(None, Action::Bash, &res)
            .await,
            Some(Decision::AllowOnce)
        ));
    }

    #[tokio::test]
    async fn tool_hooks_matching_observers_and_directory_grants() {
        struct Probe {
            seen: mpsc::UnboundedSender<Arc<NativeToolBeforeInput>>,
            release: Option<Arc<tokio::sync::Notify>>,
        }
        impl HostHook for Probe {
            fn id(&self) -> &str {
                "probe"
            }
            fn before<'a>(
                &'a self,
                i: Arc<NativeToolBeforeInput>,
            ) -> BoxFuture<'a, Result<BeforeHookOutcome, HostError>> {
                Box::pin(async move {
                    self.seen.send(i).unwrap();
                    if let Some(r) = &self.release {
                        r.notified().await;
                        return Ok(BeforeHookOutcome::Veto("obs".into()));
                    }
                    Ok(BeforeHookOutcome::Continue)
                })
            }
        }
        let m = HookMatcher::parse(
            "write|ext__* && effect == workspace_write && notices == true",
            true,
        )
        .unwrap();
        assert!(
            m.matches_tool("ext__update", Some(EffectClass::WorkspaceWrite))
                && !m.matches_tool("write", Some(EffectClass::ReadOnly))
        );
        assert!(
            m.matches_notices(true)
                && !m.matches_notices(false)
                && HookMatcher::parse("notices == true", false).is_err()
        );

        let (seen, mut rec) = mpsc::unbounded_channel();
        let release = Arc::new(tokio::sync::Notify::new());
        let mk = |pat, mode, rel| {
            HostToolHook::new(
                HookPoint::ToolExecuteBefore,
                HookMatcher::parse(pat, false).unwrap(),
                mode,
                Arc::new(Probe {
                    seen: seen.clone(),
                    release: rel,
                }),
            )
        };
        let chain = HookChain::new(vec![HookEntry::new(Arc::new(DeferHook)).with_tool_hooks(
            Arc::from([
                mk("write|edit", HookMode::Intercept, None),
                mk("*", HookMode::Observe, Some(release.clone())),
                mk("read", HookMode::Intercept, None),
            ]),
        )]);
        let base_in = NativeToolBeforeInput {
            session: SessionId::new(),
            message: MessageId::new(),
            call: hya_domain::domain::ToolCallId::new(),
            tool: "read".into(),
            input: json!({"path": "note.txt"}),
        };
        assert_eq!(
            chain.tool_execute_before(base_in.clone()).await,
            NativeToolBeforeOutcome::Continue {
                input: base_in.input.clone()
            }
        );
        let (a, b) = (rec.recv().await.unwrap(), rec.recv().await.unwrap());
        assert!(Arc::ptr_eq(&a, &b) && rec.try_recv().is_err());
        release.notify_one();

        struct GrantCounter(std::sync::atomic::AtomicUsize);
        impl HostHook for GrantCounter {
            fn id(&self) -> &str {
                "grant"
            }
            fn before<'a>(
                &'a self,
                _: Arc<NativeToolBeforeInput>,
            ) -> BoxFuture<'a, Result<BeforeHookOutcome, HostError>> {
                Box::pin(async move {
                    self.0.fetch_add(1, Ordering::Relaxed);
                    Ok(BeforeHookOutcome::Grant {
                        directory: Some("docs".into()),
                    })
                })
            }
        }
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("docs")).unwrap();
        let counter = Arc::new(GrantCounter(0.into()));
        let grant_chain = HookChain::new(vec![
            HookEntry::new(Arc::new(DeferHook)).with_tool_hooks(Arc::from([HostToolHook::new(
                HookPoint::ToolExecuteBefore,
                HookMatcher::parse("read", false).unwrap(),
                HookMode::Intercept,
                counter.clone(),
            )
            .caching_grants()])),
        ]);
        let (turn, next_turn) = (TurnHookGrants::default(), TurnHookGrants::default());
        for (path, cache, count) in [
            ("docs/a", &turn, 1),
            ("docs/b", &turn, 1),
            ("docs-other/c", &turn, 2),
            ("docs/../out", &turn, 3),
            ("docs/b", &next_turn, 4),
        ] {
            let inp = NativeToolBeforeInput {
                input: json!({"path": path}),
                ..base_in.clone()
            };
            assert_eq!(
                grant_chain
                    .dispatch_tool_before(inp.clone(), None, cache, root.path())
                    .await,
                NativeToolBeforeOutcome::Continue { input: inp.input }
            );
            assert_eq!(counter.0.load(Ordering::Relaxed), count);
        }
    }

    #[tokio::test]
    async fn missing_bundle_in_admission_hook_is_actionable_not_overloaded() {
        struct Stale;
        impl NativeHook for Stale {
            fn id(&self) -> &str {
                "hya/agent-channels"
            }
            fn hook_points(&self) -> &[HookPoint] {
                &[HookPoint::TurnAdmit]
            }
            fn turn_admit<'a>(
                &'a self,
                _: NativeTurnAdmitInput,
            ) -> BoxFuture<'a, Result<NativeTurnAdmitOutcome, HostError>> {
                Box::pin(async {
                    Err(HostError::NotFound(
                        "native status 5: prepared bundle hya/agent-channels is unavailable in this scope".into(),
                    ))
                })
            }
        }
        let session = SessionId::new();
        let err = HookChain::of_hooks([Arc::new(Stale) as Arc<dyn NativeHook>])
            .turn_admit(NativeTurnAdmitInput {
                session,
                root: session,
                agent: None,
                actor_claim: None,
            })
            .await
            .unwrap_err();
        let HostError::NotFound(m) = &err else {
            panic!("{err:?}");
        };
        assert!(
            m.starts_with("turn admission hook `hya/agent-channels`: native status 5"),
            "{m}"
        );
        assert!(m.contains("hya update") && m.contains("/reload"), "{m}");
        let tool = crate::tool::ToolError::from(err);
        assert!(
            !matches!(tool, crate::tool::ToolError::Overloaded(_)),
            "{tool:?}"
        );
        assert!(!tool.to_string().starts_with("overloaded"), "{tool}");
    }

    #[tokio::test]
    async fn erroring_tool_before_guards_fail_closed() {
        struct Broken;
        impl HostHook for Broken {
            fn id(&self) -> &str {
                "broken"
            }
            fn before<'a>(
                &'a self,
                _: Arc<NativeToolBeforeInput>,
            ) -> BoxFuture<'a, Result<BeforeHookOutcome, HostError>> {
                Box::pin(async { Err(HostError::Unavailable("peer went away".into())) })
            }
        }
        impl NativeHook for Broken {
            fn id(&self) -> &str {
                "broken"
            }
            fn hook_points(&self) -> &[HookPoint] {
                &[HookPoint::ToolExecuteBefore]
            }
            fn tool_execute_before<'a>(
                &'a self,
                _: NativeToolBeforeInput,
            ) -> BoxFuture<'a, Result<NativeToolBeforeOutcome, HostError>> {
                Box::pin(async { Err(HostError::Unavailable("peer went away".into())) })
            }
        }
        let host = HookChain::new(vec![HookEntry::new(Arc::new(DeferHook)).with_tool_hooks(
            Arc::from([HostToolHook::new(
                HookPoint::ToolExecuteBefore,
                HookMatcher::parse("*", false).unwrap(),
                HookMode::Intercept,
                Arc::new(Broken),
            )]),
        )]);
        let legacy = HookChain::of_hooks([Arc::new(Broken) as Arc<dyn NativeHook>]);
        for chain in [host, legacy] {
            let out = chain
                .tool_execute_before(NativeToolBeforeInput {
                    session: SessionId::new(),
                    message: MessageId::new(),
                    call: hya_domain::domain::ToolCallId::new(),
                    tool: "bash".into(),
                    input: json!({"command": "echo hello"}),
                })
                .await;
            assert!(
                matches!(&out, NativeToolBeforeOutcome::Veto { reason } if reason.starts_with("guard failed safe: broken")),
                "{out:?}"
            );
        }
    }

    #[test]
    fn chat_params_ordered_patches_restore_base_buffers() {
        let msg = |s: &str| Message::System {
            id: MessageId::new(),
            content: s.into(),
        };
        let original = vec![msg("prefix"), msg("last")];
        let tools = vec![crate::fixtures::object_tool("read", "Read")];
        let mut req = crate::provider::CompletionRequest {
            tools,
            model: ModelRef::new("test/model"),
            system: Some("sys".into()),
            messages: original.clone(),
            temperature: None,
            max_output_tokens: None,
            reasoning: None,
            headers: Default::default(),
            account_selector: None,
            skip_transient_retry: false,
        };
        let (tools_ptr, msgs_ptr) = (req.tools.as_ptr(), req.messages.as_ptr());
        let mut state = ChatParamsState::new(&mut req);
        state.replace_messages(ChatParamsScope::LastMessage, vec![]);
        state.replace_messages(ChatParamsScope::LastMessage, vec![msg("tail")]);
        state.replace_messages(ChatParamsScope::FullHistory, vec![msg("full")]);
        state.replace_messages(ChatParamsScope::LastMessage, vec![msg("final")]);
        state.replace_tools(vec![]);
        state.replace_tools(vec![]);
        let mut edits = state.finish();
        assert!(
            matches!(&req.messages[..], [Message::System { content, .. }] if content == "final")
        );
        assert!(req.tools.is_empty());
        assert_eq!(edits.tools.take().map(|t| t.as_ptr()), Some(tools_ptr));
        let restored = edits.restore_messages(req.messages);
        assert_eq!(json!(restored), json!(original));
        assert_eq!(restored.as_ptr(), msgs_ptr);
    }
}
