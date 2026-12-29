use super::{AppHostRuntime, bad, denied, map_core, unavail};
use crate::bundle::{Bundle, PreparedAgent};
use crate::engine::{
    AgentSpec, SessionEngine, TurnBinding, apply_agent_model_preference,
    resolve_configured_agent_model,
};
use crate::provider::ReasoningEffort;
use crate::tool::AgentDef;
use crate::tool::host_runtime::{
    AgentCallOptions, HostError, HostRuntimeContext, ResolvedModelRoute, ScopeCatalogSnapshot,
    ports,
};
use hya_domain::domain::{AgentName, ModelRef, SessionId};
use serde_json::Value;
use sha2::Digest as _;
use sha2::Sha256;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};

impl AppHostRuntime {
    pub(super) async fn session_workdir_strict(
        &self,
        session: SessionId,
    ) -> Result<PathBuf, HostError> {
        let p = ports::SessionRead::read_projection(self, session).await?;
        match (p.session.id, p.session.workdir.as_deref()) {
            (Some(_), Some(wd)) => Ok(PathBuf::from(wd)),
            _ => Err(HostError::NotFound(format!(
                "Session `{session}` was not found"
            ))),
        }
    }

    pub(super) fn resolve_member(
        &self,
        e: &SessionEngine,
        b: &TurnBinding,
        wd: &Path,
        caller: Option<&AgentName>,
        agent: &AgentName,
        route: Option<&ResolvedModelRoute>,
    ) -> Result<
        (
            AgentSpec,
            Arc<[AgentDef]>,
            crate::engine::AgentResourcePolicy,
        ),
        HostError,
    > {
        let def = match caller {
            Some(c) => b
                .resolve_agent_run(c.as_str(), agent.as_str())
                .map_err(denied)?,
            None => b
                .resolve_agent(agent.as_str())
                .ok_or_else(|| denied(format!("unknown agent `{}`", agent.as_str())))?,
        };
        let mut base = self.default_agent.clone();
        base.workdir = wd.to_path_buf();
        let mut spec = e
            .agent_spec_for_binding(b, &base, def.stable_id)
            .map_err(map_core)?;
        let prov = e.provider_snapshot();
        let servable = |m: &ModelRef| prov.router().resolve(m).is_some();
        spec = apply_agent_model_preference(
            spec,
            &def,
            b.agent_model_preference(def.stable_id),
            &servable,
        );
        if let Some(m) =
            resolve_configured_agent_model(&def.model_policy, &self.categories, &servable)
        {
            if m != spec.model && def.model_policy.reasoning.is_none() {
                spec.reasoning = None;
            }
            spec.model = m;
        }
        if let Some(sel) = route.and_then(ResolvedModelRoute::selected) {
            spec.model = sel.model.clone();
            spec.reasoning = ReasoningEffort::parse(&sel.reasoning);
        }
        let roster = e
            .agent_roster_for_binding(b, def.stable_id)
            .map_err(map_core)?;
        let res = e
            .agent_resource_policy_for_binding(b, def.stable_id)
            .map_err(map_core)?;
        if let Some(env) = self.sidecar_environment.get() {
            env.factory_for(b, def.stable_id).map_err(map_core)?;
        }
        Ok((spec, roster, res))
    }
}

impl ports::OfflineCatalogRead for AppHostRuntime {
    host_on! { self;
        runtime_context() -> Option<HostRuntimeContext> {
            if self.engine().ok().is_some_and(|e| e.is_pure_context()) { return Ok(None); }
            crate::app::runtime::current_host_runtime_context(self.runtime_context.as_ref())
        }
        bundle_config(bundle_id: &'a str) -> Value {
            let project = if let Some(engine) = self.engine.get().and_then(Weak::upgrade) {
                let wd = &self.default_agent.workdir;
                let scope = engine.catalog_scope_for_directory(Some(wd)).await.map_err(map_core)?;
                engine.validate_scope_trust(wd, scope.roots()).map_err(map_core)?;
                engine.runtime_registry().scope_overlay(&scope.key()).map_or_else(Default::default, |o| o.project_bundle_dirs.clone())
            } else { Default::default() };
            crate::app::bundle_config::BundleConfigResolver::new(self.config_file.clone(), project).read(bundle_id).map_err(|e| bad(format!("{e:#}")))
        }
        resolve_scope_catalog(session: Option<SessionId>, directory: Option<&'a Path>) -> ScopeCatalogSnapshot {
            let engine = self.engine()?;
            let (workdir, binding) = match (session, directory) {
                (Some(s), _) => { let wd = self.session_workdir_strict(s).await?; let b = engine.bind_session_runtime(s, &wd).await.map_err(map_core)?; (wd, b) }
                (None, Some(d)) => (d.to_path_buf(), engine.bind_root_runtime(d).await.map_err(map_core)?),
                (None, None) => (PathBuf::new(), engine.bind_global_runtime().await.map_err(map_core)?),
            };
            let roots = binding.trusted_skill_roots().unwrap_or_default();
            let trusted = crate::engine::catalog_scope::trusted_workdir(&workdir, binding.scope().roots(), roots).then_some(workdir.as_path());
            let project_roots = crate::engine::catalog_scope::inert_catalog_dirs(trusted, roots).into_iter().map(Path::to_path_buf).collect();
            let bundles = binding.bundle_catalog().bundles().iter()
                .filter(|b| !b.agents().is_empty() || !b.extensions().is_empty())
                .map(|b| crate::bundle::without_binary_payloads(b)).collect();
            let base_fp = engine.runtime_semantic_fingerprint_v1(&binding).ok_or_else(|| unavail("runtime semantic fingerprint is unavailable"))?;
            let prov = engine.provider_snapshot();
            let mut h = Sha256::new();
            h.update(base_fp);
            let mut ids: BTreeSet<String> = binding.agent_catalog().spawnable(binding.agent_catalog().default_agent_id()).unwrap_or_default().into_iter().map(|d| d.stable_id.to_string()).collect();
            ids.extend(binding.bundle_catalog().bundles().iter().flat_map(|b| b.agents()).map(|a| a.id.as_str().to_string()));
            for id in &ids {
                if let Some(d) = binding.resolve_agent(id) && d.model_policy.model.is_none() && d.model_policy.category.is_none()
                    && let Some(m) = binding.agent_model_preference(d.stable_id).filter(|m| prov.router().resolve(m).is_some())
                {
                    h.update(d.stable_id.as_bytes()); h.update(b"="); h.update(m.as_str().as_bytes()); h.update(b"\0");
                }
            }
            let runtime_fingerprint = h.finalize().iter().fold(String::with_capacity(64), |mut s, b| { use std::fmt::Write as _; let _ = write!(s, "{b:02x}"); s });
            let diagnostics = engine.catalog_diagnostics(binding.scope()).await;
            Ok(ScopeCatalogSnapshot { workdir, project_roots, bundles, runtime_fingerprint, diagnostics })
        }
    }
    host_async! { self;
        get_bundle(id: &'a str) -> Option<Bundle> {
            let Ok(b) = self.on_host(async move { self.engine()?.bind_root_runtime(&self.default_agent.workdir).await.map_err(map_core) }).await else { return Ok(None); };
            Ok(b.bundle_catalog().bundles().iter().find(|x| x.identity().id == id).map(|b| crate::bundle::without_binary_payloads(b)))
        }
    }
}

impl ports::AgentCatalog for AppHostRuntime {
    host_on! { self;
        get_agent(name: &'a AgentName, session: Option<SessionId>) -> Option<PreparedAgent> {
            let b = match session {
                Some(s) => self.engine()?.bind_session_runtime(s, &self.session_workdir_strict(s).await?).await.map_err(map_core)?,
                None => self.engine()?.bind_root_runtime(&self.default_agent.workdir).await.map_err(map_core)?,
            };
            Ok(b.bundle_catalog().resolve_agent(name.as_str()).cloned())
        }
        agent_call_options(session: SessionId, agent: &'a AgentName) -> Option<AgentCallOptions> {
            let opt = self.engine()?.agent_call_options(session, agent.as_str()).await.map_err(map_core)?;
            Ok(opt.map(|o| AgentCallOptions { system: o.system, model: o.model, reasoning: o.reasoning.map(|e| e.as_str().into()) }))
        }
    }
    host_async! { self;
        global_config() -> Value {
            if self.engine().ok().is_some_and(|e| e.is_pure_context()) { return Ok(Value::Null); }
            self.on_host(async move {
                let Ok(raw) = tokio::fs::read_to_string(&self.config_file).await else { return Ok(Value::Null); };
                if raw.trim().is_empty() { return Ok(Value::Null); }
                Ok(toml::from_str::<toml::Table>(&raw).ok().and_then(|v| serde_json::to_value(v).ok()).unwrap_or(Value::Null))
            }).await
        }
    }
}

impl ports::Authorization for AppHostRuntime {
    host_on! { self;
        authorize_agent_run(session: SessionId, caller: &'a AgentName, agent: &'a AgentName) -> () {
            let engine = self.engine()?;
            if let Some(m) = ports::SessionRead::session_metadata(self, session).await? && let Some(bound) = m.agent && bound != *caller {
                return Err(denied(format!("caller `{caller}` does not match session `{session}` agent `{bound}`")));
            }
            let wd = self.session_workdir_strict(session).await?;
            let b = match engine.active_turn_binding(session) { Some(p) => p, None => engine.bind_session_runtime(session, &wd).await.map_err(map_core)? };
            self.resolve_member(&engine, &b, &wd, Some(caller), agent, None)?;
            Ok(())
        }
        authorize_permission(action: crate::tool::Action, resource: crate::tool::Resource, tool: Option<&'a str>, read_only: bool) -> () {
            let engine = self.engine()?;
            let fb = if read_only { crate::tool::Mode::Allow } else { crate::tool::Mode::Ask };
            let inv = tool.map(|n| crate::tool::Invocation::tool(n, fb));
            let binding = match &resource { crate::tool::Resource::Path(p) => Some(engine.bind_root_runtime(Path::new(p)).await.map_err(denied)?), _ => None };
            let plane = binding.as_ref().and_then(|b| b.scoped_permission()).unwrap_or_else(|| engine.permission_plane());
            let plane = match &binding { Some(b) => plane.with_permission_workdir(b.workdir().to_path_buf()), None => plane.clone() };
            plane.check_non_interactive(action, &resource, inv.as_ref()).await.map_err(denied)
        }
    }
}
