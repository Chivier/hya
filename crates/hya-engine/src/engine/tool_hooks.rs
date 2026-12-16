//! Host tool registrations, scoped grants and ordered observation delivery.
use crate::tool::{
    effects::EffectClass,
    host_runtime::{
        HookPoint, HostError, NativeToolAfterInput, NativeToolBeforeInput, NativeToolResult,
    },
    project_scope::resolve_path,
};
use futures::future::BoxFuture;
use hya_domain::domain::hook_matcher::{HookMatcher, HookMode};
use serde_json::Value;
use std::collections::HashMap;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use tokio::sync::{Mutex as AsyncMutex, mpsc};
use tokio_util::task::task_tracker::TaskTrackerToken;

/// Reason prefix of the veto a failed `tool.execute.before` guard yields.
pub const GUARD_FAILED_SAFE: &str = "guard failed safe";
pub(super) fn warn_id(hook_id: &str, point: &str, error: &HostError) {
    tracing::warn!(hook_id, point, %error, "hook failed; skipping it");
}

pub trait HostHook: Send + Sync {
    fn id(&self) -> &str;
    fn track_observation(&self) -> ControlFlow<(), Option<TaskTrackerToken>> {
        ControlFlow::Continue(None)
    }
    fn enqueue_before(&self, _input: &NativeToolBeforeInput) -> bool {
        false
    }
    fn enqueue_after(&self, _input: &NativeToolAfterInput) -> bool {
        false
    }
    fn before<'a>(
        &'a self,
        _input: Arc<NativeToolBeforeInput>,
    ) -> BoxFuture<'a, Result<BeforeHookOutcome, HostError>> {
        Box::pin(async move { Ok(BeforeHookOutcome::Continue) })
    }
    fn after<'a>(
        &'a self,
        _input: Arc<NativeToolAfterInput>,
    ) -> BoxFuture<'a, Result<Option<NativeToolResult>, HostError>> {
        Box::pin(async move { Ok(None) })
    }
}

pub enum BeforeHookOutcome {
    Continue,
    Rewrite(Value),
    Veto(String),
    Grant { directory: Option<PathBuf> },
}
#[derive(Clone)]
pub struct HostToolHook(Arc<Registration>);
struct Registration {
    id: u64,
    point: HookPoint,
    matcher: HookMatcher,
    mode: HookMode,
    callback: Arc<dyn HostHook>,
    stateful: bool,
    cache_grants: bool,
    observations: OnceLock<mpsc::UnboundedSender<(Observation, Option<TaskTrackerToken>)>>,
}
enum Observation {
    Before(Arc<NativeToolBeforeInput>),
    After(Arc<NativeToolAfterInput>),
}
type HookGrants = Arc<AsyncMutex<Vec<CachedGrant>>>;
#[derive(Clone, Default)]
pub(crate) struct TurnHookGrants(Arc<Mutex<HashMap<u64, HookGrants>>>);
struct CachedGrant(String, Option<EffectClass>, Option<PathBuf>);
impl CachedGrant {
    fn matches(&self, inp: &NativeToolBeforeInput, eff: Option<EffectClass>, wd: &Path) -> bool {
        self.0 == inp.tool
            && self.1 == eff
            && self.2.as_ref().is_none_or(|dir| {
                inp.input
                    .get("path")
                    .and_then(Value::as_str)
                    .is_some_and(|p| {
                        !p.is_empty()
                            && !p.contains("://")
                            && resolve_path(&wd.join(p)).is_ok_and(|p| p.starts_with(dir))
                    })
            })
    }
}
impl HostToolHook {
    pub fn new(
        point: HookPoint,
        matcher: HookMatcher,
        mode: HookMode,
        callback: Arc<dyn HostHook>,
    ) -> Self {
        static NEXT_ID: AtomicU64 = AtomicU64::new(0);
        Self(Arc::new(Registration {
            id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
            point,
            matcher,
            mode,
            callback,
            stateful: false,
            cache_grants: false,
            observations: OnceLock::new(),
        }))
    }
    fn reg_mut(&mut self) -> &mut Registration {
        Arc::get_mut(&mut self.0)
            .unwrap_or_else(|| unreachable!("configure registration before sharing"))
    }
    pub fn ordered_completion(mut self) -> Self {
        self.reg_mut().stateful = true;
        self
    }
    pub fn caching_grants(mut self) -> Self {
        self.reg_mut().cache_grants = true;
        self
    }
    pub(super) fn handles(&self, pt: HookPoint) -> bool {
        self.0.point == pt
    }
    pub(super) fn matches(&self, n: &str, eff: Option<EffectClass>, notices: Option<bool>) -> bool {
        self.0.matcher.matches_tool(n, eff)
            && notices.is_none_or(|v| self.0.matcher.matches_notices(v))
    }
    pub(super) fn requires_ordered_completion(&self) -> bool {
        self.0.matcher.uses_notices() || (self.0.mode == HookMode::Intercept && self.0.stateful)
    }
    pub(super) fn needs_before_effects(&self, n: &str, par: bool) -> bool {
        self.0.point == HookPoint::ToolExecuteBefore
            && self.0.matcher.matches_name(n)
            && (self.0.matcher.uses_effect()
                || self.0.cache_grants
                || (par && self.0.mode == HookMode::Intercept))
    }
    pub(super) async fn before(
        &self,
        inp: &Arc<NativeToolBeforeInput>,
        cache: &TurnHookGrants,
        eff: Option<EffectClass>,
        wd: &Path,
    ) -> BeforeHookOutcome {
        if self.0.mode == HookMode::Observe {
            if !self.0.callback.enqueue_before(inp) {
                self.observe(Observation::Before(Arc::clone(inp)));
            }
            return BeforeHookOutcome::Continue;
        }
        let call = || async {
            self.0
                .callback
                .before(Arc::clone(inp))
                .await
                .unwrap_or_else(|e| {
                    let id = self.0.callback.id();
                    warn_id(id, HookPoint::ToolExecuteBefore.name(), &e);
                    BeforeHookOutcome::Veto(format!("{GUARD_FAILED_SAFE}: {id} ({e})"))
                })
        };
        let mut grants_guard = if self.0.cache_grants {
            let entry = cache
                .0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .entry(self.0.id)
                .or_default()
                .clone();
            let grants = entry.lock_owned().await;
            if grants.iter().any(|g| g.matches(inp, eff, wd)) {
                return BeforeHookOutcome::Continue;
            }
            Some(grants)
        } else {
            None
        };
        match call().await {
            BeforeHookOutcome::Grant { directory } => {
                let Some(grants) = &mut grants_guard else {
                    tracing::warn!(
                        hook_id = self.0.callback.id(),
                        "hook returned a grant without cache_grants"
                    );
                    return BeforeHookOutcome::Continue;
                };
                let dir = match directory {
                    Some(p) => match wd.join(p).canonicalize() {
                        Ok(p) if p.is_dir() => Some(p),
                        _ => return BeforeHookOutcome::Continue,
                    },
                    None => None,
                };
                let grant = CachedGrant(inp.tool.clone(), eff, dir);
                if grant.matches(inp, eff, wd) {
                    grants.push(grant);
                }
                BeforeHookOutcome::Continue
            }
            out => out,
        }
    }
    pub(super) async fn after(&self, inp: &Arc<NativeToolAfterInput>) -> Option<NativeToolResult> {
        if self.0.mode == HookMode::Observe {
            if !self.0.callback.enqueue_after(inp) {
                self.observe(Observation::After(Arc::clone(inp)));
            }
            return None;
        }
        self.0
            .callback
            .after(Arc::clone(inp))
            .await
            .unwrap_or_else(|e| {
                warn_id(self.0.callback.id(), HookPoint::ToolExecuteAfter.name(), &e);
                None
            })
    }
    fn observe(&self, job: Observation) {
        let ControlFlow::Continue(tok) = self.0.callback.track_observation() else {
            return;
        };
        let tx = self.0.observations.get_or_init(|| {
            let (tx, mut rx) = mpsc::unbounded_channel();
            let (cb, pt) = (Arc::clone(&self.0.callback), self.0.point);
            tokio::spawn(async move {
                let mut batch = Vec::with_capacity(32);
                while rx.recv_many(&mut batch, 32).await != 0 {
                    for (j, _t) in batch.drain(..) {
                        let r = match j {
                            Observation::Before(i) => cb.before(i).await.map(|_| ()),
                            Observation::After(i) => cb.after(i).await.map(|_| ()),
                        };
                        if let Err(e) = r {
                            warn_id(cb.id(), pt.name(), &e);
                        }
                    }
                }
            });
            tx
        });
        let _ = tx.send((job, tok));
    }
}
