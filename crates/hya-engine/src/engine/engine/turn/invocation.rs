//! Execution and file capture shared by top-level and nested tool calls.
//! The turn driver supplies child scheduling. Neither call path owns the driver.
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use hya_domain::domain::{ActorClaim, Event, FinishReason, MessageId, SessionId, ToolCallId};
use serde_json::Value;
use tokio::sync::{Mutex, OwnedSemaphorePermit};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use super::super::locks::lock;
use super::super::roots::SessionWorkspace;
use super::super::tool_completion::ToolHookContext;
use super::super::turn_gate::TurnLease;
use super::super::{AgentSpec, SessionEngine, permissions::ToolPermission};
use crate::core_kernel::CoreError;
use crate::core_kernel::kernel::file_snapshot::FileCapture;
use crate::engine::store_bridge::SessionStoreExt as _;
use crate::engine::{TurnBinding, hooks::HookChain, runtime_registry::CompiledResourceView};
use crate::tool::blocking_mutation::track;
use crate::tool::effects::{
    EffectClass, Exclusivity, ReportedEffects, ResourceKey, ToolCallEffects, WriteTracking,
};
use crate::tool::execution::with_shell_job_context;
use crate::tool::{
    Action, AgentDef, Notices, ProjectScope, ResolvedTool, Resource, ToolCtx, ToolError,
    path as tpath, project_scope, tool_host as th,
};

type SpawnChild = fn(
    &TurnContext,
    TurnLease,
    AgentSpec,
    CancellationToken,
) -> JoinHandle<Result<FinishReason, CoreError>>;

#[derive(Clone)]
pub(super) struct TurnContext {
    pub(super) engine: SessionEngine,
    pub(super) spawn_child: SpawnChild,
    pub(super) session: SessionId,
    pub(super) message: MessageId,
    pub(super) binding: TurnBinding,
    pub(super) resources: Arc<CompiledResourceView>,
    pub(super) agents: Arc<[AgentDef]>,
    pub(super) agent: AgentSpec,
    pub(super) external_dirs: Arc<[PathBuf]>,
    pub(super) workspace: SessionWorkspace,
    pub(super) actor_claim: Option<ActorClaim>,
    pub(super) guidance: Option<Arc<str>>,
    pub(super) cancel: CancellationToken,
    pub(super) depth: u32,
    pub(super) steering: Option<Arc<super::super::steering::Steering>>,
}

impl TurnContext {
    pub(super) fn wd(&self) -> &Path {
        self.binding.workdir()
    }

    pub(super) fn claim(&self) -> Option<&ActorClaim> {
        self.actor_claim.as_ref()
    }

    pub(super) async fn validate(&self) -> Result<(), CoreError> {
        self.engine.validate_actor_claim(self.claim()).await
    }

    /// The provider of the tool `name` that can take a call now, with its place
    /// among [`CompiledResourceView::tool_layers`].
    pub(super) async fn serving_tool(
        &self,
        name: &str,
        cancel: &CancellationToken,
    ) -> Result<Option<(usize, ResolvedTool)>, ToolError> {
        for (place, layer) in self.resources.tool_layers(name).iter().enumerate() {
            if self.can_serve(name, place, cancel).await? {
                return Ok(Some((place, layer.tool.clone())));
            }
        }
        Ok(self.resources.resolve_tool(name).map(|tool| (0, tool)))
    }

    /// Whether the call goes to the provider at `place`. This is false only
    /// while a lower one is left and nothing has been handed to this one.
    pub(super) async fn can_serve(
        &self,
        name: &str,
        place: usize,
        cancel: &CancellationToken,
    ) -> Result<bool, ToolError> {
        let layers = self.resources.tool_layers(name);
        match layers.get(place) {
            Some(layer) if place + 1 < layers.len() => {
                self.provider_ready(&layer.provider, &layer.tool, cancel)
                    .await
            }
            _ => Ok(true),
        }
    }

    /// Ask a provider whether it can take a call. One that cannot is left out
    /// from the next binding on, so later turns show the tool that serves.
    pub(super) async fn provider_ready(
        &self,
        provider: &str,
        tool: &ResolvedTool,
        cancel: &CancellationToken,
    ) -> Result<bool, ToolError> {
        let runtime = &self.engine.runtime;
        if !runtime.is_provider_available(&self.binding, provider) {
            return Ok(false);
        }
        let ready = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(ToolError::Cancelled),
            r = tool.tool.ready() => r,
        };
        if let Err(error) = &ready {
            let name = tool.tool.name();
            tracing::warn!(provider, tool = name, %error, "tool provider is unavailable");
            runtime.mark_provider_unavailable(&self.binding, provider);
            self.engine.scope_invalidations.advance();
        }
        Ok(ready.is_ok())
    }

    pub(super) async fn emit_batch(&self, evs: Vec<Event>) -> Result<(), CoreError> {
        self.engine
            .emit_batch_for_actor(self.claim(), self.session, evs)
            .await
    }

    pub(super) async fn commit_durable(&self, evs: Vec<Event>) -> Result<(), CoreError> {
        let envs = self
            .engine
            .store
            .commit_durable(self.claim(), self.session, evs)
            .await?;
        self.engine.emit_committed(envs).await;
        Ok(())
    }

    pub(super) async fn perm(
        &self,
        act: Option<&Arc<HookChain>>,
    ) -> Result<ToolPermission, CoreError> {
        self.engine
            .tool_call_permission(
                &self.binding,
                self.session,
                &self.agent.name,
                &self.external_dirs,
                &self.workspace,
                act,
            )
            .await
    }

    pub(super) fn hook_ctx<'b>(
        &'b self,
        call: ToolCallId,
        tool: &'b str,
        effect: Option<EffectClass>,
    ) -> ToolHookContext<'b> {
        ToolHookContext {
            session: self.session,
            message: self.message,
            call,
            tool,
            effect,
            job_hub: self.engine.job_hub(),
        }
    }

    pub(super) fn effects(
        &self,
        r: &ResolvedTool,
        input: &Value,
        rep: Option<&ReportedEffects>,
    ) -> ToolCallEffects {
        call_effects(&self.binding, r, input, rep)
    }
}

pub(super) async fn prepare_capture(
    binding: &TurnBinding,
    resolved: &ResolvedTool,
    input: &Value,
    ctx: &ToolCtx,
    reported: Option<&ReportedEffects>,
) -> Result<
    (
        Option<OwnedSemaphorePermit>,
        FileCapture,
        Option<ToolCallEffects>,
    ),
    ToolError,
> {
    let slot = th::acquire_bundle_slot(resolved.bundle_slots.as_ref(), &ctx.cancel).await?;
    // A link may have moved while the call waited for approval or a bundle slot.
    // Use the same current targets for the snapshot and the tool's reservations.
    let queried = reported.map(|rep| call_effects(binding, resolved, input, Some(rep)));
    let mut cap = FileCapture::before_with_effects(
        resolved.tool.name(),
        input,
        &ctx.workdir,
        queried.as_ref(),
    )
    .await;
    if let Some(effects) = &queried {
        capture_reported_writes(&mut cap, ctx, effects).await;
    }
    Ok((slot, cap, queried))
}

fn call_effects(
    b: &TurnBinding,
    r: &ResolvedTool,
    input: &Value,
    reported: Option<&ReportedEffects>,
) -> ToolCallEffects {
    let dec = r.call_effects(input, b.workdir());
    let mut ef = match reported {
        None => dec,
        Some(rep) => {
            let mut eff = rep.resolve(b.workdir());
            if r.has_declared_effects() {
                eff.read_set.extend(dec.read_set);
                eff.write_set.extend(dec.write_set);
                eff.barrier |= dec.barrier;
                if dec.exclusivity == Exclusivity::Exclusive {
                    eff.exclusivity = Exclusivity::Exclusive;
                }
            }
            if r.permission == crate::tool::ToolPermission::Task {
                (eff.barrier, eff.exclusivity) = (true, Exclusivity::Exclusive);
            }
            eff.write_tracking = r.tool.write_tracking(&eff);
            eff
        }
    };
    if r.tool.ends_turn() {
        (ef.barrier, ef.exclusivity) = (true, Exclusivity::Exclusive);
    }
    // A normalizer can restore the original bytes before a concurrent process
    // writes. Reading the file afterward cannot identify which call changed it.
    if ef.write_tracking == WriteTracking::Changed
        && r.tool.name() == "edit"
        && !b.post_write().is_empty()
    {
        ef.write_tracking = WriteTracking::Opened;
    }
    ef
}

#[derive(Default)]
pub(super) struct ExecutionContext {
    raw_input: Option<Arc<str>>,
    pub(super) notices: Arc<OnceLock<Notices>>,
    secondary: Arc<Mutex<FileCapture>>,
    written: Arc<std::sync::Mutex<th::WrittenFiles>>,
}

impl ExecutionContext {
    pub(super) fn new(raw_input: Option<Arc<str>>) -> Self {
        Self {
            raw_input,
            ..Self::default()
        }
    }

    pub(super) async fn finish_capture(
        &self,
        cap: &mut FileCapture,
        effects: Option<&ToolCallEffects>,
    ) {
        cap.merge_writes(std::mem::take(&mut *self.secondary.lock().await));
        if effects.is_some_and(|ef| ef.write_tracking != WriteTracking::Untracked) {
            cap.retain_writes(std::mem::take(&mut *lock(&self.written)));
        }
    }
}

fn resolved_writes<'a>(wd: &'a Path, targets: &'a [String]) -> impl Iterator<Item = PathBuf> + 'a {
    targets
        .iter()
        .filter(|t| !t.contains("://"))
        .filter_map(|t| project_scope::resolve_path(&tpath::resolve_file(wd, t)).ok())
}

async fn capture_reported_writes(cap: &mut FileCapture, ctx: &ToolCtx, effects: &ToolCallEffects) {
    if effects.write_set.is_empty() {
        return;
    }
    let ws = ProjectScope::for_ctx(ctx);
    for target in &effects.write_set {
        let ResourceKey::Path(resource) = target else {
            continue;
        };
        let path = resource.path();
        let res = Resource::Path(path.to_string_lossy().into_owned());
        if ws.contains(path)
            && ctx
                .permission
                .check_non_interactive(Action::Edit, &res, None)
                .await
                .is_ok()
        {
            cap.add_paths([path.to_path_buf()]).await;
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn execute_body(
    tc: &TurnContext,
    perm: &ToolPermission,
    resolved: &ResolvedTool,
    ctx: &ToolCtx,
    input: Value,
    effects: Option<&ToolCallEffects>,
    jobs: &TaskTracker,
    exec: &ExecutionContext,
    slot: Option<OwnedSemaphorePermit>,
) -> Result<Value, ToolError> {
    let body = perm.execute_tool(resolved.tool.as_ref(), ctx, input);
    if resolved.tool.name() == "bash" {
        return with_shell_job_context(jobs.clone(), body).await;
    }
    let mutations = TaskTracker::new();
    let stager = ctx
        .session
        .and_then(|s| tc.engine.capture_event_stager(s))
        .map(|st| Arc::new(move |ev, c| st(ev, c).map_err(|e| e.to_string())) as Arc<th::Stage>);
    let (wd, writes) = (ctx.workdir.clone(), effects.map(|e| e.write_set.clone()));
    let extend: Arc<th::Extend> = {
        let (wd, secondary) = (wd.clone(), exec.secondary.clone());
        Arc::new(move |targets, write| {
            let (wd, secondary) = (wd.clone(), secondary.clone());
            Box::pin(async move {
                if write {
                    secondary
                        .lock()
                        .await
                        .add_paths(resolved_writes(&wd, &targets))
                        .await;
                }
                Ok(())
            })
        })
    };
    let meta = th::Metadata {
        raw_input: exec.raw_input.clone(),
        notices: exec.notices.clone(),
        written: exec.written.clone(),
        bundle_slot: std::sync::Mutex::new(slot),
        extend,
        message: tc.message,
        depth: tc.depth,
        stager,
        tasks: mutations.clone(),
        reserve: Arc::new(move |p| {
            let target = ResourceKey::for_path(&wd, p.to_str()?)?;
            writes
                .as_ref()?
                .iter()
                .any(|key| key.covers_file(&target))
                .then(|| Arc::new(()) as Arc<dyn Send + Sync>)
        }),
    };
    let run = th::CONTEXT.scope(meta, track(mutations.clone(), body));
    let r = tokio::select! { biased; () = ctx.cancel.cancelled() => Err(ToolError::Cancelled), r = run => r };
    mutations.close();
    mutations.wait().await;
    r
}
