//! Adapts plugin process handles to the runtime engine's hook, API, and ownership interfaces.

pub fn host_info() -> crate::plugin::HostInfo {
    crate::plugin::HostInfo {
        name: "hya".into(),
        version: crate::version::BACKEND_VERSION.into(),
    }
}

use std::borrow::Cow;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;

use crate::app::runtime_source::{PreparedResult, ReconcileError, SourceId, update_bytes};
use crate::engine::hooks::{self as eh, ChatParamsHook, GUARD_FAILED_SAFE, HostHook, HostToolHook};
use crate::engine::runtime_registry::RuntimeSourceSkill;
use crate::engine::{
    BundleApiProvider, BundleApiReply, BundleApiRequest, HookPoint, HostSessionReads, NativeHook,
    RuntimeSource, RuntimeSourceExport, RuntimeSourceOwner, UsageScope,
};
use crate::plugin::config::PluginSpec;
use crate::plugin::messages::{self as pm, HookId, HookName, SkillContribution};
use crate::plugin::{PluginHost, PreparedPlugin, SessionUsageReader, SessionUsageScope};
use crate::provider::ReasoningEffort;
use crate::tool::host_runtime::{self as hr, HostError};
use crate::tool::{
    Action, Decision, NamedTool, Resource, SkillCatalogEntry, Tool, ToolCtx, ToolError,
    ToolPermission, ToolResultPolicy,
};
use futures::future::BoxFuture;
use hya_domain::domain::{Envelope, ModelRef, SessionId, ToolCallId, ToolSchema};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

macro_rules! boxed_hooks {
    ($($fn_name:ident(&$self:ident $(, $a:ident : $t:ty)*) -> $ret:ty { $($body:tt)* })*) => {
        $(fn $fn_name<'a>(&'a $self $(, $a: $t)*) -> BoxFuture<'a, Result<$ret, HostError>> {
            Box::pin(async move { $($body)* })
        })*
    };
}

#[derive(Clone)]
pub struct PluginHostAdapter {
    host: Arc<PluginHost>,
    points: Vec<HookPoint>,
    declared: Vec<String>,
    pub(crate) tool_hooks: Arc<[HostToolHook]>,
}

impl PluginHostAdapter {
    pub(crate) fn plugins(&self) -> &[PreparedPlugin] {
        self.host.plugins()
    }

    #[must_use]
    pub fn new(host: Arc<PluginHost>) -> Self {
        let (mut points, mut declared) = (Vec::new(), Vec::new());
        for id in host.plugins().iter().flat_map(|p| p.hook_ids()) {
            match id {
                HookId::Core(n) => {
                    if let Some(pt) = HookPoint::from_name(n.as_str())
                        && !points.contains(&pt)
                    {
                        points.push(pt);
                    }
                }
                HookId::Declared(n) if !declared.contains(n) => declared.push(n.clone()),
                HookId::Declared(_) => {}
            }
        }
        let tool_hooks = host
            .plugins()
            .iter()
            .flat_map(|p| {
                p.contributions().hooks.iter().filter_map(|reg| {
                    let matcher = reg.tool_matcher().ok()??;
                    let point = HookPoint::from_name(reg.name.as_str())?;
                    let hook = Arc::new(PluginToolHook {
                        conn: p.clone(),
                        matcher: reg.matcher.clone(),
                        registration_id: reg.registration_id.clone(),
                        observe: reg.mode == Some(eh::HookMode::Observe),
                        report_notices: matcher.uses_notices(),
                    });
                    let mut h =
                        HostToolHook::new(point, matcher, reg.mode.unwrap_or_default(), hook);
                    if point == HookPoint::ToolExecuteAfter && reg.parallel != Some(true) {
                        h = h.ordered_completion();
                    }
                    if reg.cache_grants == Some(true) {
                        h = h.caching_grants();
                    }
                    Some(h)
                })
            })
            .collect();
        Self {
            host,
            points,
            declared,
            tool_hooks,
        }
    }

    pub(crate) fn named_tool(self: &Arc<Self>, name: String, tool: Arc<dyn Tool>) -> Arc<dyn Tool> {
        Arc::new(PluginSourceTool {
            _owner: self.clone(),
            inner: NamedTool::new(name, tool),
        })
    }
    fn with_hook(&self, hook: HookName) -> impl Iterator<Item = &PreparedPlugin> {
        self.host.plugins().iter().filter(move |c| c.has_hook(hook))
    }
    fn chain(&self) -> eh::HookChain {
        eh::HookChain::new(vec![
            eh::HookEntry::new(Arc::new(self.clone())).with_tool_hooks(self.tool_hooks.clone()),
        ])
    }
    async fn text_hook(
        &self,
        hook: HookName,
        mut text: String,
        p: impl Fn(&str) -> Value,
    ) -> String {
        for c in self.with_hook(hook) {
            if let Some(v) = enrich::<_, Value>(c, hook, &p(&text)).await
                && let Some(n) = v.get("text").and_then(Value::as_str)
            {
                text = n.to_owned();
            }
        }
        text
    }
    async fn notify_all(&self, hook: HookName, p: impl Serialize + Sync) {
        for c in self.with_hook(hook) {
            c.notify_hook(hook, &p).await;
        }
    }
}

impl BundleApiProvider for PluginHostAdapter {
    fn request<'a>(&'a self, r: BundleApiRequest) -> BoxFuture<'a, Result<BundleApiReply, String>> {
        Box::pin(async move {
            let res = self
                .host
                .request_api(pm::ApiRequestParams {
                    api: r.api,
                    method: r.method.as_str().into(),
                    path: r.path,
                    path_params: r.path_params,
                    query: r.query,
                    body: r.body,
                    session: r.session,
                    call: ToolCallId::new(),
                    host_capability: String::new(),
                })
                .await?;
            Ok(BundleApiReply {
                status: res.status,
                body: res.body,
            })
        })
    }
}

impl RuntimeSourceOwner for PluginHostAdapter {
    fn tool_hooks(&self) -> Option<Arc<[HostToolHook]>> {
        Some(self.tool_hooks.clone())
    }
    fn chat_params_hook(&self) -> Option<&dyn ChatParamsHook> {
        Some(self)
    }
    fn shutdown(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(async move {
            if let Err(e) = self.host.shutdown().await {
                tracing::warn!(%e, "stop plugin connection");
            }
        })
    }
}

struct PluginSourceTool {
    _owner: Arc<PluginHostAdapter>,
    inner: NamedTool,
}
impl Tool for PluginSourceTool {
    fn name(&self) -> &str {
        self.inner.name()
    }
    fn schema(&self) -> ToolSchema {
        self.inner.schema()
    }
    fn result_policy(&self) -> ToolResultPolicy {
        self.inner.result_policy()
    }
    fn ready(&self) -> BoxFuture<'_, Result<(), ToolError>> {
        self.inner.ready()
    }
    fn execute<'a>(
        &'a self,
        ctx: &'a ToolCtx,
        input: Value,
    ) -> BoxFuture<'a, Result<Value, ToolError>> {
        Box::pin(async move { self.inner.execute(ctx, input).await })
    }
}

#[must_use]
pub fn session_usage_reader(reads: Arc<dyn HostSessionReads>) -> SessionUsageReader {
    Arc::new(move |session, scope| {
        let reads = reads.clone();
        Box::pin(async move {
            let s = match scope {
                SessionUsageScope::Session => UsageScope::Session,
                SessionUsageScope::Tree => UsageScope::Tree,
                SessionUsageScope::Root => UsageScope::Root,
            };
            serde_json::to_value(
                reads
                    .session_usage(session, s)
                    .await
                    .map_err(|e| e.to_string())?,
            )
            .map_err(|e| e.to_string())
        })
    })
}

struct PluginToolHook {
    conn: PreparedPlugin,
    matcher: Option<String>,
    registration_id: Option<String>,
    observe: bool,
    report_notices: bool,
}

impl PluginToolHook {
    fn attach(&self, mut val: Value) -> Value {
        if let Some(o) = val.as_object_mut() {
            if let Some(m) = &self.matcher {
                o.insert("matcher".into(), json!(m));
            }
            if let Some(r) = &self.registration_id {
                o.insert("registration_id".into(), json!(r));
            }
        }
        val
    }
}

impl HostHook for PluginToolHook {
    fn id(&self) -> &str {
        self.conn.id()
    }
    fn track_observation(
        &self,
    ) -> std::ops::ControlFlow<(), Option<tokio_util::task::task_tracker::TaskTrackerToken>> {
        self.conn
            .track_observation()
            .map_or(std::ops::ControlFlow::Break(()), |t| {
                std::ops::ControlFlow::Continue(Some(t))
            })
    }
    boxed_hooks! {
        before(&self, input: Arc<hr::NativeToolBeforeInput>) -> eh::BeforeHookOutcome {
            let p = self.attach(serde_json::to_value(input.as_ref()).map_err(|e| HostError::Internal(e.to_string()))?);
            if self.observe {
                self.conn.observe_hook(HookName::ToolExecuteBefore, p).await.map_err(HostError::Unavailable)?;
                return Ok(eh::BeforeHookOutcome::Continue);
            }
            Ok(match self.conn.call_hook::<_, pm::ToolBeforeOutcomeWire>(HookName::ToolExecuteBefore, p).await {
                Ok(pm::ToolBeforeOutcomeWire::Continue { input: n }) if n == input.input => eh::BeforeHookOutcome::Continue,
                Ok(pm::ToolBeforeOutcomeWire::Continue { input }) => eh::BeforeHookOutcome::Rewrite(input),
                Ok(pm::ToolBeforeOutcomeWire::Veto { reason }) => eh::BeforeHookOutcome::Veto(reason),
                Ok(pm::ToolBeforeOutcomeWire::Grant { directory }) => eh::BeforeHookOutcome::Grant { directory: directory.map(Into::into) },
                Err(f) => eh::BeforeHookOutcome::Veto(if self.conn.is_activation() {
                    format!("{GUARD_FAILED_SAFE}: {f}")
                } else {
                    format!("{GUARD_FAILED_SAFE}: {} ({f})", self.conn.id())
                }),
            })
        }
        after(&self, input: Arc<hr::NativeToolAfterInput>) -> Option<hr::NativeToolResult> {
            let result = match &input.result {
                hr::NativeToolResult::Ok { output, time_ms } => json!({"status": "ok", "output": output, "time_ms": time_ms}),
                hr::NativeToolResult::Err { message } => json!({"status": "err", "message": message}),
            };
            let mut val = json!({"session": input.session, "message": input.message, "call": input.call, "tool": input.tool, "input": input.input, "result": result});
            if self.report_notices && let Some(o) = val.as_object_mut() { o.insert("notices".into(), json!(input.notices)); }
            if let Some(jobs) = &input.running_jobs
                && let Some(o) = val.as_object_mut()
            {
                o.insert("running_jobs".into(), json!(jobs));
            }
            let p = self.attach(val);
            if self.observe {
                self.conn.observe_hook(HookName::ToolExecuteAfter, p).await.map_err(HostError::Unavailable)?;
                return Ok(None);
            }
            Ok(enrich::<_, pm::ToolAfterOutcomeWire>(&self.conn, HookName::ToolExecuteAfter, &p).await.map(|pm::ToolAfterOutcomeWire::Continue { result }| match result {
                pm::WireToolResult::Ok { output, time_ms } => hr::NativeToolResult::Ok { output, time_ms },
                pm::WireToolResult::Err { message } => hr::NativeToolResult::Err { message },
            }))
        }
    }
}

impl NativeHook for PluginHostAdapter {
    fn id(&self) -> &str {
        "plugin-host"
    }
    fn hook_points(&self) -> &[HookPoint] {
        &self.points
    }
    fn declared_points(&self) -> &[String] {
        &self.declared
    }
    fn is_healthy(&self) -> bool {
        self.host.is_healthy()
    }
    fn on_event(&self, env: &Envelope) {
        self.host.fan_out_event(env);
    }
    fn permission_identity(&self) -> Option<[u8; 32]> {
        self.host.permission_semantic_identity_v1()
    }

    boxed_hooks! {
        permission_ask(&self, session: Option<SessionId>, action: Action, resource: &'a Resource) -> Option<Decision> {
            Ok(self.host.permission_ask(session, action, resource).await)
        }
        permission_approve(&self, i: hr::NativePermissionApproveInput) -> Option<Decision> {
            Ok(self.host.permission_approve(pm::PermissionApproveParams {
                session: i.session, root_session: i.root_session, agent: i.agent,
                mode: i.mode, action: i.action, resource: (&i.resource).into(),
            }).await)
        }
        command_execute_before(&self, i: hr::NativeCommandBeforeInput) -> hr::NativeCommandBeforeOutcome {
            let text = self.text_hook(HookName::CommandExecuteBefore, i.text, |t| json!({"session": i.session, "command": i.command, "arguments": i.arguments, "text": t})).await;
            Ok(hr::NativeCommandBeforeOutcome::Continue { text })
        }
        text_complete(&self, i: hr::NativeTextCompleteInput) -> String {
            Ok(self.text_hook(HookName::TextComplete, i.text, |t| json!({"session": i.session, "message": i.message, "part": i.part, "text": t})).await)
        }
        message_user_before(&self, i: hr::NativeMessageUserBeforeInput) -> String {
            Ok(self.text_hook(HookName::MessageUserBefore, i.text, |t| json!({"session": i.session, "text": t})).await)
        }
        tool_execute_before(&self, i: hr::NativeToolBeforeInput) -> hr::NativeToolBeforeOutcome {
            Ok(self.chain().tool_execute_before(i).await)
        }
        tool_execute_after(&self, i: hr::NativeToolAfterInput) -> hr::NativeToolAfterOutcome {
            Ok(hr::NativeToolAfterOutcome::Continue { result: self.chain().tool_execute_after(i).await })
        }
        model_fallback(&self, i: hr::NativeModelFallbackInput) -> Option<ModelRef> {
            let class = serde_json::from_value(Value::String(i.error_class)).unwrap_or(pm::ModelFailureClassWire::Other);
            let p = pm::ModelFallbackParams {
                session: i.session, root_session: i.root_session, agent: i.agent, message: i.message,
                model: i.model, error: pm::ModelFallbackErrorWire { class, message: i.error_message },
                attempt: i.attempt, tried: i.tried,
            };
            for c in self.with_hook(HookName::ModelFallback) {
                if let Ok(pm::ModelFallbackOutcomeWire::Retry { model }) = c.call_hook(HookName::ModelFallback, &p).await
                    && !model.as_str().trim().is_empty()
                {
                    return Ok(Some(model));
                }
            }
            Ok(None)
        }
        compaction_before(&self, i: hr::NativeCompactionBeforeInput) -> hr::NativeCompactionDecision {
            let trigger = match i.trigger {
                hr::NativeCompactionTrigger::Overflow => pm::CompactionTriggerWire::Overflow,
                hr::NativeCompactionTrigger::Proactive => pm::CompactionTriggerWire::Proactive,
            };
            let p = pm::CompactionBeforeParams {
                session: i.session, trigger, messages_token_estimate: u64::try_from(i.messages_token_estimate).unwrap_or(u64::MAX),
            };
            for c in self.with_hook(HookName::CompactionBefore) {
                match c.call_hook::<_, pm::CompactionBeforeOutcomeWire>(HookName::CompactionBefore, &p).await {
                    Ok(pm::CompactionBeforeOutcomeWire::Skip { reason }) => return Ok(hr::NativeCompactionDecision::Skip { reason }),
                    Ok(pm::CompactionBeforeOutcomeWire::Replace { instructions }) => return Ok(hr::NativeCompactionDecision::Replace { instructions }),
                    _ => {}
                }
            }
            Ok(hr::NativeCompactionDecision::Proceed)
        }
        compaction_after(&self, i: hr::NativeCompactionAfterInput) -> () {
            self.notify_all(HookName::CompactionAfter, pm::CompactionAfterParams {
                session: i.session, summary_tokens: u64::try_from(i.summary_tokens).unwrap_or(u64::MAX),
            }).await;
            Ok(())
        }
        session_start(&self, i: hr::NativeSessionLifecycleInput) -> () {
            self.notify_all(HookName::SessionStart, pm::SessionLifecycleParams { session: i.session }).await;
            Ok(())
        }
        session_end(&self, i: hr::NativeSessionLifecycleInput) -> () {
            self.notify_all(HookName::SessionEnd, pm::SessionLifecycleParams { session: i.session }).await;
            Ok(())
        }
        invoke_declared(&self, point: &'a str, input: Value) -> Option<Value> {
            for c in self.host.plugins().iter().filter(|c| c.declares(point)) {
                if let Ok(reply) = c.call_declared(point, input.clone()).await && !reply.is_null() {
                    return Ok(Some(reply));
                }
            }
            Ok(None)
        }
    }
}

impl ChatParamsHook for PluginHostAdapter {
    fn patch_chat_params<'a, 'b>(
        &'a self,
        ctx: &'a eh::ChatParamsContext,
        state: &'a mut eh::ChatParamsState<'b>,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            for c in self.with_hook(HookName::ChatParams) {
                let ws = c.chat_params_scope();
                let scope = match ws {
                    pm::ChatParamsScope::ParamsOnly => eh::ChatParamsScope::ParamsOnly,
                    pm::ChatParamsScope::LastMessage => eh::ChatParamsScope::LastMessage,
                    pm::ChatParamsScope::FullHistory => eh::ChatParamsScope::FullHistory,
                };
                let req = state.request();
                let params = pm::ChatParamsParams {
                    session: ctx.session,
                    root_session: Some(ctx.root_session),
                    agent: ctx.agent.clone(),
                    message: ctx.message,
                    scope: ws,
                    request: pm::WireCompletionRequest {
                        model: req.model.clone(),
                        system: req.system.as_deref().map(Cow::Borrowed),
                        messages: scope.messages(&req.messages).map(Cow::Borrowed),
                        tools: scope.tools(&req.tools).map(Cow::Borrowed),
                        temperature: req.temperature,
                        max_output_tokens: req.max_output_tokens,
                        reasoning_effort: req.reasoning.map(|e| Cow::Borrowed(e.as_str())),
                        extra: Cow::Borrowed(&req.headers),
                    },
                };
                let Some(pm::ChatParamsOutcomeWire::Continue { patch }) =
                    enrich(c, HookName::ChatParams, &params).await
                else {
                    continue;
                };
                if scope == eh::ChatParamsScope::LastMessage
                    && patch.messages.as_ref().is_some_and(|m| m.len() > 1)
                {
                    continue;
                }
                let reasoning = match patch.reasoning_effort {
                    Some(Some(lbl)) => match ReasoningEffort::parse(&lbl) {
                        Some(e) => Some(Some(e)),
                        None => continue,
                    },
                    Some(None) => Some(None),
                    None => None,
                };
                state.patch_scalars(eh::ChatParamsScalarPatch {
                    model: patch.model,
                    system: patch.system,
                    temperature: patch.temperature,
                    max_output_tokens: patch.max_output_tokens,
                    reasoning,
                    headers: patch.extra,
                });
                if let Some(m) = patch.messages {
                    state.replace_messages(scope, m);
                }
                if scope == eh::ChatParamsScope::FullHistory
                    && let Some(t) = patch.tools
                {
                    state.replace_tools(t);
                }
            }
        })
    }
}

async fn enrich<P: Serialize + Sync, O: DeserializeOwned>(
    c: &PreparedPlugin,
    h: HookName,
    p: &P,
) -> Option<O> {
    c.call_hook(h, p)
        .await
        .map_err(|e| tracing::warn!(plugin = %c.id(), hook = h.as_str(), "hook failed: {e}"))
        .ok()
}

pub(crate) async fn prepare_plugin_source(id: SourceId, spec: PluginSpec) -> PreparedResult {
    let (host, fails) = PluginHost::connect_all_observed(vec![spec], host_info()).await;
    if let Some(e) = fails.into_values().next() {
        return Err((id, format!("PLUGIN_START_FAILED: {e}")));
    }
    prepared_plugin_host(host).map_err(|e| (id, e.to_string()))
}

pub(crate) fn parse_skill_contribution(
    c: &SkillContribution,
    path: PathBuf,
) -> Result<SkillCatalogEntry, ReconcileError> {
    let p = crate::engine::skill_catalog::parse_skill(&c.content).ok_or_else(|| {
        ReconcileError::InvalidPrepared(format!(
            "Skill contribution `{}` has invalid SKILL.md frontmatter",
            c.id
        ))
    })?;
    if p.name != c.id {
        return Err(ReconcileError::InvalidPrepared(format!(
            "parsed Skill name `{}` does not match contribution id `{}`",
            p.name, c.id
        )));
    }
    let dir = path.parent().map_or_else(PathBuf::new, Path::to_path_buf);
    Ok(SkillCatalogEntry {
        name: p.name,
        description: p.description,
        content: p.content,
        allowed_tools: p.allowed_tools,
        model: p.model,
        path,
        dir,
        origin: crate::tool::SkillCatalogOrigin::Virtual,
        disable_model_invocation: p.disable_model_invocation,
    })
}

pub(crate) fn prepared_plugin_host(host: PluginHost) -> Result<RuntimeSource, ReconcileError> {
    let plugin = host.prepared_plugins().into_iter().next().ok_or_else(|| {
        ReconcileError::InvalidPrepared("plugin host has no prepared plugin".into())
    })?;
    let contribs = plugin.contributions();
    contribs.validate(plugin.id()).map_err(|e| {
        ReconcileError::InvalidPrepared(format!("plugin contribution validation failed: {e}"))
    })?;
    let owner = Arc::new(PluginHostAdapter::new(Arc::new(host)));
    let skills = contribs
        .skills
        .iter()
        .map(|c| {
            let entry = parse_skill_contribution(
                c,
                PathBuf::from(format!("plugin:{}/skills/{}/SKILL.md", plugin.id(), c.id)),
            )?;
            Ok(RuntimeSourceSkill::new(
                format!("plugin:{}/skill/{}", plugin.id(), c.id),
                c.id.clone(),
                Vec::new(),
                c.digest.clone(),
                c.content.clone(),
                entry,
            ))
        })
        .collect::<Result<Vec<_>, ReconcileError>>()?;
    let mut digest = Sha256::new();
    digest.update(b"hya:plugin-declaration:v1\0");
    update_bytes(&mut digest, plugin.canonical_declaration());
    let exports = plugin
        .tools()
        .into_iter()
        .zip(&contribs.tools)
        .map(|(tool, decl)| {
            let local = tool.name().to_string();
            let exposed = owner.named_tool(format!("{}__{local}", plugin.id()), tool);
            RuntimeSourceExport::tool(
                local,
                exposed.name().to_owned(),
                Vec::new(),
                exposed,
                ToolPermission::Tool,
            )
            .with_effect_selector(decl.effects.clone())
        })
        .collect();
    let d: [u8; 32] = digest.finalize().into();
    let mount_nodes: Vec<crate::engine::mount_table::MountNode> = contribs
        .mounts
        .iter()
        .map(|offer| {
            let topology = offer
                .topology
                .unwrap_or_else(|| offer.point.default_topology());
            let mode = offer.mode.unwrap_or_else(|| offer.point.default_mode());
            let mut node = crate::engine::mount_table::MountNode::new(
                offer.point.canonical(),
                format!("plugin:{}", plugin.id()),
                topology,
                mode,
                crate::engine::mount_table::ScopeTier::Global,
            );
            node.replaces = offer.replaces.clone();
            node.before = offer.before.clone();
            node.after = offer.after.clone();
            node.mutable = topology == crate::engine::mount_table::MountTopology::OrderedPipeline;
            node.supports_stream = offer.supports_stream;
            node
        })
        .collect();
    let src = RuntimeSource::new(SourceId::plugin(plugin.id()), d, owner.clone(), exports)
        .with_skills(skills)
        .with_mount_nodes(mount_nodes);
    Ok(if contribs.hooks.is_empty() {
        src
    } else {
        src.with_hooks(owner)
    })
}
