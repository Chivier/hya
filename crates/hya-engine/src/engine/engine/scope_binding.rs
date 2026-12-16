use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{
    Arc, Mutex, MutexGuard, PoisonError,
    atomic::{AtomicU64, Ordering},
};
use std::time::Duration;

use super::{SessionEngine, turn_gate::TurnLease};
use crate::core_kernel::CoreError as E;
use crate::engine::bundle_apis::{BundleApiCall, BundleApiOutcome, PublishedBundleApis};
pub use crate::engine::catalog_scope::CatalogScopeCacheConfig;
use crate::engine::catalog_scope::{CatalogScope, ScopeKey, ScopePin};
use crate::engine::runtime_registry::TurnBinding;
use crate::engine::{BundleApiError, RuntimeCandidate, RuntimeRefreshError, RuntimeRegistry};
use crate::provider::ModelRouting;
use futures::future::BoxFuture;
use hya_domain::domain::{
    AgentName, ConfigGeneration, Event, ModelRef, ProjectId, Projection, SessionId as Sid,
    SessionKind, ToolSchema,
};
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

type R<T> = Result<T, E>;
type F<'a, T> = BoxFuture<'a, R<T>>;
type WorkMap = Arc<Mutex<HashMap<Sid, (usize, CancellationToken, CancellationToken)>>>;

macro_rules! delegate {
    ($($v:vis fn $n:ident($($a:ident: $t:ty),*) $(-> $r:ty)? => $($f:ident).+ :: $m:ident($($ma:expr),*);)*) => {
        $($v fn $n(&self $(, $a: $t)*) $(-> $r)? { self.$($f).+.$m($($ma),*) })*
    };
}

#[derive(Clone, Copy)]
enum BundleBind<'a> {
    Read,
    Work,
    Turn,
    Round(&'a TurnBinding),
}
#[derive(Clone, Copy)]
struct BindOpts<'a> {
    mode: BundleBind<'a>,
    skills: bool,
    hooks: bool,
}
impl<'a> BindOpts<'a> {
    const fn new(mode: BundleBind<'a>, skills: bool, hooks: bool) -> Self {
        Self {
            mode,
            skills,
            hooks,
        }
    }
}
pub(crate) struct ScopeInvalidations {
    invalidated: broadcast::Sender<ScopeKey>,
    inputs: AtomicU64,
    service_waiters: Arc<Mutex<HashSet<(Sid, ScopeKey)>>>,
    admitted_work: WorkMap,
}
#[must_use = "dropping the lease ends the work's scope and busy admission"]
pub struct SessionScopeWorkLease {
    binding: TurnBinding,
    session: Sid,
    work: WorkMap,
    cancel: CancellationToken,
    _bundle_work: super::bundle_sessions::BundleWork,
}
pub struct BundleRefresh {
    pub binding: TurnBinding,
    pub changed: bool,
    pub errors: Vec<E>,
}
/// Background waiters need only leases and the current/pinned service sources.
/// They must not keep the entire session engine and database alive.
struct ServiceWork {
    scope_invalidations: Arc<ScopeInvalidations>,
    sessions: Arc<super::bundle_sessions::BundleSessions>,
    current: Arc<arc_swap::ArcSwap<crate::engine::RuntimeGeneration>>,
    service_leases: Arc<crate::engine::service_activity::ServiceActivity>,
}
pub(super) struct ServiceScopeHandoff(Option<(ServiceWork, Sid, ScopePin)>);

fn mlock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}
fn proj_scope(id: ProjectId, roots: Vec<String>) -> CatalogScope {
    CatalogScope::Project {
        id,
        roots: roots.into_iter().map(PathBuf::from).collect(),
    }
}
fn session_workdir(s: Sid, p: &Projection) -> R<PathBuf> {
    if p.session.id != Some(s) {
        return Err(E::Invalid(format!("session not found: {s}")));
    }
    p.session
        .workdir
        .as_deref()
        .map(PathBuf::from)
        .ok_or_else(|| E::Invalid(format!("session has no workdir: {s}")))
}
impl ScopeInvalidations {
    pub(crate) fn new() -> Self {
        Self {
            invalidated: broadcast::channel(64).0,
            inputs: AtomicU64::new(0),
            service_waiters: Arc::default(),
            admitted_work: Arc::default(),
        }
    }
}
impl SessionScopeWorkLease {
    pub(crate) fn binding(&self) -> &TurnBinding {
        &self.binding
    }
    pub fn cancellation(&self) -> &CancellationToken {
        &self.cancel
    }
}
impl Drop for SessionScopeWorkLease {
    fn drop(&mut self) {
        let done = {
            let mut w = mlock(&self.work);
            let e = w
                .get_mut(&self.session)
                .unwrap_or_else(|| unreachable!("work admitted"));
            e.0 -= 1;
            (e.0 == 0).then(|| e.2.clone()).inspect(|_| {
                w.remove(&self.session);
            })
        };
        if let Some(f) = done {
            f.cancel();
        }
    }
}
impl ScopeInvalidations {
    fn admitted(&self, s: Sid) -> bool {
        mlock(&self.admitted_work).contains_key(&s)
    }
}
impl ServiceWork {
    fn active(&self, s: Sid) -> bool {
        self.scope_invalidations.admitted(s) || self.service_leases.contains(s)
    }
    async fn wait_admitted_scope_work(&self, s: Sid) {
        loop {
            let d = mlock(&self.scope_invalidations.admitted_work)
                .get(&s)
                .map(|e| e.2.clone());
            let Some(d) = d else { return };
            d.cancelled().await;
        }
    }
    async fn wait_idle(&self, s: Sid) -> R<()> {
        self.wait_admitted_scope_work(s).await;
        let services = super::pinned::pinned(&self.sessions, s)
            .unwrap_or_else(|| self.current.load_full())
            .snapshot
            .push_services();
        for svc in services {
            svc.wait_session_idle(s)
                .await
                .map_err(|e| E::Invalid(e.to_string()))?;
        }
        self.service_leases.wait_idle(s).await;
        Ok(())
    }
    fn hold_scope_for_service(self, session: Sid, pin: ScopePin) {
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let key = (session, pin.key().clone());
        let waiters = Arc::clone(&self.scope_invalidations.service_waiters);
        if !mlock(&waiters).insert(key.clone()) {
            return;
        }
        struct Wait {
            w: Arc<Mutex<HashSet<(Sid, ScopeKey)>>>,
            k: (Sid, ScopeKey),
            _pin: ScopePin,
        }
        impl Drop for Wait {
            fn drop(&mut self) {
                mlock(&self.w).remove(&self.k);
            }
        }
        let (wait, work) = (
            Wait {
                w: waiters,
                k: key,
                _pin: pin,
            },
            self,
        );
        rt.spawn(async move {
            let _w = wait;
            if let Err(error) = work.wait_idle(session).await {
                tracing::warn!(%session, %error, "could not await scoped service work");
            }
            while work.active(session) {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        });
    }
}
impl Drop for ServiceScopeHandoff {
    fn drop(&mut self) {
        if let Some((work, session, pin)) = self.0.take()
            && work.active(session)
        {
            work.hold_scope_for_service(session, pin);
        }
    }
}
impl SessionEngine {
    pub fn forget_deleted_session_scopes(&self, ss: &[Sid]) {
        self.turn_gate.bundle_sessions.forget(ss);
        self.store.unpin_session_reducers(ss);
    }
    delegate! {
        pub fn subscribe_catalog_scope_invalidations() -> broadcast::Receiver<ScopeKey> => scope_invalidations.invalidated::subscribe();
        pub fn set_catalog_scope_cache_config(c: CatalogScopeCacheConfig) => runtime::set_catalog_scope_cache_config(c);
        pub fn tool_schemas() -> Vec<ToolSchema> => runtime::tool_schemas();
        pub fn runtime_registry() -> Arc<RuntimeRegistry> => runtime::clone();
    }
    pub(super) fn note_scope_binding(&self, _s: Sid, _k: ScopeKey) {}
    fn service_work(&self) -> ServiceWork {
        ServiceWork {
            scope_invalidations: Arc::clone(&self.scope_invalidations),
            sessions: Arc::clone(&self.turn_gate.bundle_sessions),
            current: Arc::clone(&self.generation),
            service_leases: Arc::clone(&self.service_leases),
        }
    }
    pub(super) fn scope_service_handoff(&self, s: Sid, b: &TurnBinding) -> ServiceScopeHandoff {
        ServiceScopeHandoff(b.scope_pin().map(|pin| (self.service_work(), s, pin)))
    }
    pub fn has_active_service_work(&self, s: Sid) -> bool {
        self.scope_invalidations.admitted(s) || self.service_leases.contains(s)
    }
    pub async fn wait_service_work_idle(&self, s: Sid) -> R<()> {
        self.service_work().wait_idle(s).await
    }
    pub(super) fn admitted_scope_sessions(&self) -> HashSet<Sid> {
        mlock(&self.scope_invalidations.admitted_work)
            .keys()
            .copied()
            .collect()
    }
    pub fn validate_scope_trust(&self, w: &Path, rs: &[PathBuf]) -> R<()> {
        self.catalog_refresh
            .as_ref()
            .map_or(Ok(()), |r| r.validate_scope_trust(w, rs))
    }
    pub fn sweep_catalog_scopes(&self) {
        self.evict_catalog_scopes();
    }
    pub fn runtime_semantic_fingerprint_v1(&self, b: &TurnBinding) -> Option<[u8; 32]> {
        b.semantic_fingerprint_v1(b.scoped_permission().unwrap_or(&self.permission))
    }
    pub(super) fn cancel_admitted_scope_work(&self, s: Sid) -> bool {
        let tok = mlock(&self.scope_invalidations.admitted_work)
            .get(&s)
            .map(|e| e.1.clone());
        tok.inspect(CancellationToken::cancel).is_some()
    }
    pub async fn catalog_scope_for_session(&self, s: Sid) -> R<CatalogScope> {
        Ok(self.catalog_place_for_session(s).await?.0)
    }
    pub async fn bind_scope_runtime(&self, scope: &CatalogScope, w: &Path) -> R<TurnBinding> {
        self.bind_scope_current(scope, w, true).await
    }
    pub async fn bind_root_runtime(&self, w: &Path) -> R<TurnBinding> {
        self.bind_scope_runtime(&self.catalog_scope_for_directory(Some(w)).await?, w)
            .await
    }
    pub async fn bind_global_runtime(&self) -> R<TurnBinding> {
        self.bind_scope_runtime(&CatalogScope::Global, Path::new(""))
            .await
    }
    pub async fn bind_session_runtime(&self, s: Sid, w: &Path) -> R<TurnBinding> {
        self.bind_session_runtime_with_router(
            s,
            w,
            self.provider_router_for_session(Some(s)).as_ref(),
        )
        .await
    }
    pub async fn catalog_diagnostics(&self, scope: &CatalogScope) -> Vec<String> {
        match &self.catalog_refresh {
            Some(r) => r.diagnostics(scope).await,
            None => Vec::new(),
        }
    }
    pub fn refresh_runtime(
        &self,
        build: impl FnOnce(&mut RuntimeCandidate) -> Result<(), RuntimeRefreshError>,
    ) -> Result<ConfigGeneration, RuntimeRefreshError> {
        self.runtime.refresh(build)
    }
    pub async fn bundle_apis(&self) -> Vec<PublishedBundleApis> {
        self.refresh_catalog_for_bundle_api().await;
        self.runtime.published_bundle_apis()
    }
    pub async fn session_bundle_apis(&self, s: Sid) -> R<Vec<PublishedBundleApis>> {
        Ok(self
            .acquire_session_catalog(s)
            .await?
            .published_bundle_apis())
    }
    pub async fn acquire_session_catalog(&self, s: Sid) -> R<TurnBinding> {
        let ((scope, w), root) = (
            self.catalog_place_for_session(s).await?,
            self.bundle_root(s).await?,
        );
        self.bind_selected(
            &scope,
            &w,
            s,
            root,
            BindOpts::new(BundleBind::Read, true, true),
        )
        .await
    }
    #[doc(hidden)]
    pub fn catalog_input_generation(&self) -> Option<(u64, u64)> {
        let g = self.scope_invalidations.inputs.load(Ordering::Acquire);
        Some((
            g,
            self.catalog_refresh
                .as_ref()
                .map_or(Some(0), |r| r.input_generation())?,
        ))
    }
    pub fn invalidate_catalog_inputs(&self) {
        if let Some(r) = &self.catalog_refresh {
            r.invalidate_inputs();
        }
        self.scope_invalidations
            .inputs
            .fetch_add(1, Ordering::Release);
    }
    pub fn invalidate_catalog_scope(&self, project: ProjectId) {
        self.invalidate_catalog_inputs();
        let key = ScopeKey::Project(project);
        self.runtime.drop_scope(&key);
        self.release_scope_session_hooks(&key);
        let _ = self.scope_invalidations.invalidated.send(key);
    }
    pub(super) async fn refresh_catalog_for_bundle_api(&self) {
        if let Some(r) = &self.catalog_refresh
            && let Err(e) = r.refresh_if_changed(&self.runtime).await
        {
            tracing::warn!("runtime catalog refresh before a bundle API call failed: {e:#}");
        }
    }
    pub async fn catalog_place_for_session(&self, s: Sid) -> R<(CatalogScope, PathBuf)> {
        let p = self.store.read_projection_core(s).await?;
        let w = session_workdir(s, &p)?;
        Ok((self.scope_for_projection(&p, &w).await?, w))
    }
    fn validate_catalog_trust(&self, scope: &CatalogScope, w: &Path) -> R<()> {
        self.validate_scope_trust(w, scope.roots())
            .inspect_err(|_| {
                self.runtime.drop_scope(&scope.key());
                self.release_scope_session_hooks(&scope.key());
            })
    }
    async fn bind_scope_current(
        &self,
        scope: &CatalogScope,
        w: &Path,
        skills: bool,
    ) -> R<TurnBinding> {
        let pin = self.runtime.pin_catalog_scope(scope.key());
        self.refresh_pair(scope, w, false).await?;
        self.bind_unrefreshed(scope, w, pin, skills)
    }
    pub async fn bind_session_metadata(&self, s: Sid, p: &Projection, w: &Path) -> R<TurnBinding> {
        if p.session.id != Some(s) {
            return Err(E::Invalid(format!("session not found: {s}")));
        }
        let opts = BindOpts::new(BundleBind::Read, false, false);
        self.bind_projected(s, p, w, None, opts).await
    }
    pub(super) async fn bind_session_runtime_with_router(
        &self,
        s: Sid,
        w: &Path,
        r: &dyn ModelRouting,
    ) -> R<TurnBinding> {
        let p = self.require_proj(s, "session").await?;
        self.bind_projected(
            s,
            &p,
            w,
            Some(r),
            BindOpts::new(BundleBind::Read, true, true),
        )
        .await
    }
    async fn require_proj(&self, s: Sid, lbl: &str) -> R<Arc<Projection>> {
        let p = self.store.read_projection_core(s).await?;
        (p.session.id == Some(s))
            .then_some(p)
            .ok_or_else(|| E::Invalid(format!("{lbl} not found: {s}")))
    }
    pub async fn catalog_scope_for_directory(&self, dir: Option<&Path>) -> R<CatalogScope> {
        let Some(d) = dir.filter(|d| !d.as_os_str().is_empty()) else {
            return Ok(CatalogScope::Global);
        };
        let c = crate::engine::catalog_scope::canonical_project_path(d)
            .map_err(|e| E::Invalid(format!("resolve {}: {e}", d.display())))?;
        Ok(
            match crate::engine::catalog_scope::resolve_project(self.projects.as_ref(), &c).await? {
                Some(p) => proj_scope(p.id, p.roots),
                None => CatalogScope::Directory(c),
            },
        )
    }
    pub(crate) async fn scope_for_projection(&self, p: &Projection, w: &Path) -> R<CatalogScope> {
        if let (SessionKind::Project, Some(pid)) = (p.session.kind, p.session.project)
            && let Some(f) = self.projects.get_project(pid).await?
        {
            return Ok(proj_scope(f.id, f.roots));
        }
        Ok(CatalogScope::Directory(w.to_path_buf()))
    }
    pub async fn refresh_bundles(&self, scope: &CatalogScope, w: &Path) -> R<BundleRefresh> {
        let (pin, before) = (
            self.runtime.pin_catalog_scope(scope.key()),
            self.runtime.publication_generation(),
        );
        let errors = self.refresh_pair(scope, w, true).await?;
        let binding = self.bind_unrefreshed(scope, w, pin, true)?;
        Ok(BundleRefresh {
            binding,
            changed: self.runtime.publication_generation() != before,
            errors,
        })
    }
    pub async fn refresh_session_bundles(&self, s: Sid) -> R<BundleRefresh> {
        let root = self.bundle_root(s).await?;
        let (scope, w) = self.catalog_place_for_session(root).await?;
        let out = self.refresh_bundles(&scope, &w).await?;
        let gen_ = self.current_generation();
        if let Some(members) = self
            .turn_gate
            .bundle_sessions
            .request_reload_generation(root, || {
                (Arc::clone(&gen_), out.binding.bundle_selection(false))
            })
        {
            for member in members {
                self.store.pin_session_reducers(member, gen_.reducers());
            }
            self.follow_session_hooks(root, &out.binding).await;
        }
        Ok(out)
    }
    pub async fn session_bundles_outdated(&self, s: Sid, p: &Projection) -> R<bool> {
        let root = self.bundle_root(s).await?;
        if let Some((rt_gen, _)) = self.turn_gate.bundle_sessions.generation_state(root)
            && rt_gen != self.current_generation_id()
        {
            return Ok(true);
        }
        let Some(pin) = self.turn_gate.bundle_sessions.pin(root) else {
            return Ok(false);
        };
        let scope = if root == s {
            self.scope_for_projection(p, &session_workdir(s, p)?)
                .await?
        } else {
            self.catalog_scope_for_session(root).await?
        };
        Ok(self.runtime.bundles_outdated(&scope.key(), &pin))
    }
    pub async fn session_skills_for_binding(
        &self,
        s: Sid,
        b: &TurnBinding,
    ) -> R<Vec<crate::tool::SkillCatalogEntry>> {
        let p = self.store.read_projection_core(s).await?;
        if p.session.id.is_none() {
            return Err(E::Invalid("session not found".into()));
        }
        let Some(agent) = p.session.agent.clone() else {
            return Ok(b.skills().to_vec());
        };
        let pol = b.agent_resource_policy(agent.as_str()).map_err(E::bundle)?;
        Ok(b.compile_agent_resources(&pol)
            .map_err(E::bundle)?
            .skills()
            .to_vec())
    }
    fn bind_unrefreshed(
        &self,
        scope: &CatalogScope,
        w: &Path,
        pin: Option<ScopePin>,
        skills: bool,
    ) -> R<TurnBinding> {
        let managed = match &self.catalog_refresh {
            Some(r) => {
                self.validate_catalog_trust(scope, w)?;
                r.enforces_project_trust()
            }
            None => false,
        };
        let b = self
            .runtime
            .bind_for_engine(scope, w, managed, pin, skills)
            .map_err(E::runtime_refresh)?;
        self.evict_catalog_scopes();
        Ok(b)
    }
    #[doc(hidden)]
    pub async fn rebind_round_catalog(
        &self,
        b: &TurnBinding,
        obs: &mut Option<(u64, u64)>,
        p: &Projection,
        r: &dyn ModelRouting,
        pchanged: bool,
    ) -> R<Option<TurnBinding>> {
        // Strict generation isolation: mid-turn rounds never cross to a newer
        // RuntimeGeneration. Only intra-session changes (e.g. model overrides)
        // refresh while keeping `b`'s pinned RuntimeSnapshot.
        let cur = Some((self.scope_invalidations.inputs.load(Ordering::Acquire), 0));
        if !pchanged && *obs == cur {
            return Ok(None);
        }
        *obs = cur;
        let s = p
            .session
            .id
            .ok_or_else(|| E::Invalid("round has no session".into()))?;
        let w = super::lineage::projection_workdir(p);
        let opts = BindOpts::new(BundleBind::Round(b), true, false);
        self.bind_projected(s, p, w.as_deref().unwrap_or(b.workdir()), Some(r), opts)
            .await
            .map(Some)
    }
    fn evict_catalog_scopes(&self) {
        let detached = self.runtime.scope_cache().evict(|vs, _| {
            vs.into_iter()
                .map(|k| {
                    tracing::debug!(scope = %k, "evicting cached catalog scope");
                    (
                        self.runtime.detach_scope(&k),
                        self.detach_scope_session_hooks(&k, true),
                        self.catalog_refresh
                            .as_ref()
                            .and_then(|r| r.detach_scope(&k)),
                    )
                })
                .collect::<Vec<_>>()
        });
        drop(detached);
    }
    pub fn bind_runtime(&self, w: &Path) -> R<TurnBinding> {
        let managed = match &self.catalog_refresh {
            Some(r) => {
                r.validate_scope_trust(w, &[])?;
                r.enforces_project_trust()
            }
            None => false,
        };
        if managed {
            self.runtime.bind_scoped_with_skills(
                &CatalogScope::Directory(w.to_path_buf()),
                w,
                || self.runtime.discover_skills(None, &[]).skills,
            )
        } else {
            self.runtime.bind_turn(w)
        }
        .map_err(E::runtime_refresh)
    }
    pub async fn prepare_turn_runtime(&self, lease: &TurnLease) -> R<TurnBinding> {
        let s = lease.session();
        if let Some(b) = self.active_turn_binding(s) {
            return Ok(b);
        }
        let p = self.store.read_projection_core(s).await?;
        let w = session_workdir(s, &p)?;
        let opts = BindOpts::new(BundleBind::Turn, true, true);
        let b = self.bind_projected(s, &p, &w, None, opts).await?;
        lease.set_binding(b.clone());
        Ok(b)
    }
    pub async fn prepare_fenced_turn_runtime(
        &self,
        lease: &TurnLease,
        parent: Sid,
        w: &Path,
    ) -> R<TurnBinding> {
        let b = match self.active_turn_binding(parent) {
            Some(b) => b.with_workdir(w.to_path_buf()),
            None => {
                let p = self.store.read_projection_core(parent).await?;
                let opts = BindOpts::new(BundleBind::Work, true, true);
                self.bind_projected(parent, &p, w, None, opts).await?
            }
        };
        lease.set_binding(b.clone());
        Ok(b)
    }
    pub async fn set_agent_model_override(
        &self,
        s: Sid,
        agent: AgentName,
        model: Option<ModelRef>,
    ) -> R<()> {
        self.require_proj(s, "session").await?;
        let (root, _) = self.session_lineage(s).await?;
        self.require_proj(root, "session root").await?;
        self.emit(
            root,
            Event::SessionAgentModelOverrideSet {
                session: root,
                agent,
                model,
            },
        )
        .await?;
        self.scope_invalidations
            .inputs
            .fetch_add(1, Ordering::Release);
        Ok(())
    }
    pub async fn admit_session_scope_work(&self, session: Sid) -> R<SessionScopeWorkLease> {
        let root = self.bundle_root(session).await?;
        let bw = self.turn_gate.bundle_sessions.start(session, false);
        let (scope, w) = self.catalog_place_for_session(session).await?;
        let opts = BindOpts::new(BundleBind::Work, true, true);
        let binding = self.bind_selected(&scope, &w, session, root, opts).await?;
        let work = &self.scope_invalidations.admitted_work;
        let cancel = {
            let mut m = mlock(work);
            let e = m
                .entry(session)
                .or_insert_with(|| (0, CancellationToken::new(), CancellationToken::new()));
            e.0 += 1;
            e.1.clone()
        };
        Ok(SessionScopeWorkLease {
            binding,
            session,
            work: Arc::clone(work),
            cancel,
            _bundle_work: bw,
        })
    }
    async fn refresh_pair(&self, scope: &CatalogScope, w: &Path, explicit: bool) -> R<Vec<E>> {
        let Some(r) = &self.catalog_refresh else {
            return Ok(Vec::new());
        };
        self.validate_catalog_trust(scope, w)?;
        r.watch_scope(&self.runtime, scope, w);
        let mut errs = Vec::new();
        let mut rec = |e: E, msg: &str| {
            if explicit {
                errs.push(e);
            } else {
                tracing::warn!(scope = %scope.key(), error = %e, "{msg}");
            }
        };
        let r1 = if explicit {
            r.refresh_explicit(&self.runtime).await
        } else {
            r.refresh_if_changed(&self.runtime).await
        };
        if let Err(e) = r1 {
            rec(
                e,
                "runtime catalog refresh failed; retaining published sources",
            );
        }
        let r2 = if explicit {
            r.refresh_scope_explicit(&self.runtime, scope).await
        } else {
            r.refresh_scope(&self.runtime, scope).await
        };
        if let Err(e) = r2 {
            if matches!(e, E::Invalid(_)) {
                self.release_scope_session_hooks(&scope.key());
                return Err(e);
            }
            rec(e, "scope refresh failed; retaining published sources");
        }
        Ok(errs)
    }
    async fn bind_selected(
        &self,
        scope: &CatalogScope,
        w: &Path,
        s: Sid,
        root: Sid,
        o: BindOpts<'_>,
    ) -> R<TurnBinding> {
        if let BundleBind::Round(prev) = o.mode {
            let b = prev.with_workdir(w.to_path_buf());
            let b = self
                .runtime
                .bind_session_sources(s, b)
                .map_err(E::runtime_refresh)?;
            return Ok(b);
        }
        let cur = self.bind_scope_current(scope, w, o.skills).await?;
        let bs = &self.turn_gate.bundle_sessions;
        let root_turn = matches!(o.mode, BundleBind::Turn) && s == root;
        let b = if matches!(o.mode, BundleBind::Work | BundleBind::Turn)
            || bs.pin(root).is_some()
            || bs.pinned_generation(root).is_some()
        {
            let (sel, rotated) = bs.select_or_rotate(
                root,
                root_turn,
                || self.current_generation(),
                || cur.bundle_selection(false),
            );
            if let Some((gen_, members)) = rotated {
                for member in members {
                    self.store.pin_session_reducers(member, gen_.reducers());
                }
            }
            self.runtime
                .bind_bundle_selection(cur, &sel, false)
                .map_err(E::runtime_refresh)?
        } else {
            cur
        };
        let b = self
            .runtime
            .bind_session_sources(s, b)
            .map_err(E::runtime_refresh)?;
        if o.hooks && (!matches!(o.mode, BundleBind::Read) || !self.turn_active(s)) {
            self.follow_session_hooks(s, &b).await;
        }
        Ok(b)
    }
    async fn bind_projected(
        &self,
        s: Sid,
        p: &Projection,
        w: &Path,
        router: Option<&dyn ModelRouting>,
        o: BindOpts<'_>,
    ) -> R<TurnBinding> {
        let root = self.bundle_root(s).await?;
        let ov = if p.session.parent.is_some() {
            self.require_proj(root, "session root")
                .await?
                .session
                .agent_model_overrides
                .clone()
        } else {
            p.session.agent_model_overrides.clone()
        };
        let scope = self.scope_for_projection(p, w).await?;
        let b = self.bind_selected(&scope, w, s, root, o).await?;
        let owned_router;
        let router = match router {
            Some(r) => r,
            None => {
                owned_router = self.provider_router_for_session(Some(s));
                owned_router.as_ref()
            }
        };
        Ok(b.with_session_agent_models(
            ov.into_iter()
                .filter(|(_, m)| router.resolve(m).is_some())
                .collect(),
        ))
    }
    pub async fn invoke_bundle_api(
        &self,
        call: BundleApiCall,
    ) -> Result<BundleApiOutcome, BundleApiError> {
        if let Some(s) = call.session
            && !self.store.session_exists(s).await.map_err(E::from)?
        {
            return Err(BundleApiError::SessionNotFound(s));
        }
        let work = match call.session {
            Some(s) => Some(self.admit_session_scope_work(s).await?),
            None => {
                self.refresh_catalog_for_bundle_api().await;
                None
            }
        };
        let b = work.as_ref().map(SessionScopeWorkLease::binding);
        let apis = b
            .map_or_else(
                || self.runtime.bundle_apis(&call.bundle),
                |b| b.bundle_apis(&call.bundle),
            )
            .ok_or_else(|| BundleApiError::NotFound {
                bundle: call.bundle.clone(),
                scope: call.scope(),
                path: call.path.clone(),
            })?;
        let _h = call
            .session
            .zip(b)
            .map(|(s, b)| self.scope_service_handoff(s, b));
        apis.invoke(call).await
    }
}
pub trait RuntimeCatalogRefresh: Send + Sync {
    fn refresh_if_changed<'a>(&'a self, rt: &'a RuntimeRegistry) -> F<'a, bool>;
    fn input_generation(&self) -> Option<u64> {
        None
    }
    fn detach_scope(&self, _key: &ScopeKey) -> Option<Box<dyn Send>> {
        None
    }
    fn watch_scope(&self, _rt: &RuntimeRegistry, _scope: &CatalogScope, _w: &Path) {}
    fn invalidate_inputs(&self) {}
    fn enforces_project_trust(&self) -> bool {
        false
    }
    fn validate_scope_trust(&self, _w: &Path, _roots: &[PathBuf]) -> R<()> {
        Ok(())
    }
    fn validate_additional_root_trust(&self, root: &Path) -> R<()> {
        self.validate_scope_trust(root, &[])
    }
    fn refresh_explicit<'a>(&'a self, rt: &'a RuntimeRegistry) -> F<'a, bool> {
        self.refresh_if_changed(rt)
    }
    fn refresh_scope_explicit<'a>(
        &'a self,
        rt: &'a RuntimeRegistry,
        s: &'a CatalogScope,
    ) -> F<'a, bool> {
        self.refresh_scope(rt, s)
    }
    fn refresh_scope<'a>(&'a self, _rt: &'a RuntimeRegistry, _s: &'a CatalogScope) -> F<'a, bool> {
        Box::pin(async { Ok(false) })
    }
    fn diagnostics<'a>(&'a self, _s: &'a CatalogScope) -> BoxFuture<'a, Vec<String>> {
        Box::pin(async { Vec::new() })
    }
}

#[cfg(test)]
#[tokio::test]
#[allow(clippy::unwrap_used)]
async fn service_scope_waiter_releases_storage_before_service_completion() {
    let engine = super::read_in_code_tests::engine().await;
    let store = Arc::downgrade(&engine.store);
    let work = engine.service_work();
    let session = Sid::new();
    let lease = engine.service_leases.acquire(engine.bus.clone(), session);
    let cache = engine.runtime.scope_cache();
    let key = ScopeKey::Directory(PathBuf::from("/service-scope"));
    let waiters = work.scope_invalidations.service_waiters.clone();
    for _ in 0..2 {
        let pin = cache.pin(key.clone(), &cache.admit()).unwrap();
        drop(ServiceScopeHandoff(Some((
            engine.service_work(),
            session,
            pin,
        ))));
    }
    drop(work);
    assert_eq!(mlock(&waiters).len(), 1);
    drop(engine);
    assert!(store.upgrade().is_none());
    drop(lease);
    tokio::time::timeout(Duration::from_secs(5), async {
        while !mlock(&waiters).is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}
