use super::*;

const BUNDLE_FIELDS: &[&str] = &[
    "id",
    "version",
    "enabled",
    "publisher",
    "digest",
    "agents",
    "manifest",
];
const BUNDLE_DEFAULT: &[&str] = &["id", "version", "enabled", "publisher", "digest"];

helpers! {
    agent_desc(v: &p::bundle::PreparedAgent, fields: &HashSet<&str>) -> h::AgentDescriptor => {
        let inc = |f| fields.is_empty() || fields.contains(f);
        h::AgentDescriptor {
            name: v.id.0.clone(),
            description: inc("description").then(|| v.description.clone()).flatten(),
            model_policy: inc("model_policy").then(|| h::AgentModelPolicy { model: v.model_policy.model.clone(), category: v.model_policy.category.clone(), reasoning: v.model_policy.reasoning.clone() }),
            system: inc("system").then(|| v.prompt.clone()).flatten(),
            resources: inc("resources").then(|| h::ResourceView { allow: v.resource_view.allow.clone(), deny: v.resource_view.deny.clone(), aliases: v.resource_view.aliases.clone().into_iter().collect(), namespace: v.resource_view.namespace.clone() }),
            role: if inc("role") { (match v.role { p::bundle::AgentRole::Main => h::AgentRole::Main, p::bundle::AgentRole::Child => h::AgentRole::Child }) as i32 } else { 0 },
            color: inc("color").then(|| v.color.clone()).flatten(),
            prompt_source: inc("prompt_source").then(|| v.prompt_source.clone().map(String::into_bytes)).flatten(),
            prompt_digest: inc("prompt_digest").then(|| v.prompt_digest.clone()).flatten(),
            workdir: inc("workdir").then(|| v.workdir.clone().map(String::into_bytes)).flatten(),
            can_spawn: if inc("can_spawn") { v.can_spawn.iter().map(|a| a.0.clone()).collect() } else { vec![] },
            private: inc("private") && v.private,
            advertise: if inc("advertise") { v.advertise.clone() } else { vec![] },
            handoff: if inc("handoff") { (match v.handoff { p::bundle::HandoffPolicy::Model => h::HandoffPolicy::Model, p::bundle::HandoffPolicy::Deterministic => h::HandoffPolicy::Deterministic }) as i32 } else { 0 },
            hook_refs: if inc("hook_refs") { v.hook_refs.clone() } else { vec![] },
        }
    };
}

/// Encode a prepared manifest for another bundle to read. SDKs before 4.0.0
/// reject unknown fields, so one bundle with `mounts` would break every older
/// bundle that reads the catalog. Mounts are host wiring; peers do not use them.
fn peer_manifest<M>(r: &mut Request<M>, v: &p::bundle::Bundle) -> Result<w::AttachmentRef> {
    if v.mounts().is_none() {
        return json(r, v);
    }
    let mut value = serde_json::to_value(v).map_err(|e| invalid(e.to_string()))?;
    if let Some(fields) = value.as_object_mut() {
        fields.remove("mounts");
    }
    json(r, &value)
}

wire_conv! {
    bundle_desc<M>(r: &mut Request<M>, v: &p::bundle::Bundle, f: &HashSet<&str>) -> Result<h::BundleDescriptor> => {
        let id = v.identity();
        Ok(h::BundleDescriptor {
            id: id.id.clone(),
            version: if f.contains("version") { id.version.clone() } else { String::new() },
            publisher: if f.contains("publisher") { id.publisher.clone() } else { String::new() },
            digest: if f.contains("digest") { v.digest().into() } else { String::new() },
            enabled: f.contains("enabled"),
            manifest: f.contains("manifest").then(|| peer_manifest(r, v)).transpose()?,
            agents: if f.contains("agents") { v.agents().iter().map(|a| agent_desc(a, &HashSet::new())).collect() } else { vec![] },
            ..Default::default()
        })
    };
}

rpc_impl! { catalog_reader for CatalogReader {
    get_agent(self, _c, r: h::GetAgentRequest) -> h::GetAgentResponse => {
        let fields = ["name","description","system","model_policy","resources","role","color","prompt_source","prompt_digest","workdir","can_spawn","private","advertise","handoff","hook_refs"];
        let sel = mask(r.message.field_mask.as_ref(), &fields, &fields)?;
        let res = self.agents.get_agent(&r.message.name.into(), r.message.session.as_deref().map(parse).transpose()?).await.he()?;
        ok(h::GetAgentResponse { agent: res.as_ref().map(|v| agent_desc(v, &sel)) })
    },
    get_bundle(self, c, r: h::GetBundleRequest) -> h::GetBundleResponse => {
        let fields = mask(r.message.field_mask.as_ref(), BUNDLE_FIELDS, BUNDLE_DEFAULT)?;
        let served = self.served.lock().unwrap_or_else(std::sync::PoisonError::into_inner).find(c.options.context_token, &r.message.id);
        let res = match served { Some(b) => Some(b), None => self.catalog.get_bundle(&r.message.id).await.he()? };
        ok_with(|out| { out.message.bundle = res.as_ref().map(|v| bundle_desc(out, v, &fields)).transpose()?; Ok(()) })
    },
    bundle_config(self, _c, r: h::BundleConfigRequest) -> h::BundleConfigResponse => {
        let target = if r.message.bundle.is_empty() { &self.bundle } else { &r.message.bundle };
        if target != &self.bundle { return Err(err(STATUS_PERMISSION_DENIED, "bundle configuration is private to its owner")); }
        let val = self.catalog.bundle_config(target).await.he()?;
        ok_with(|out| { out.message.config = Some(json(out, &select_json(val, r.message.field_mask.as_ref())?)?); Ok(()) })
    },
    global_config(self, _c, r: h::GlobalConfigRequest) -> h::GlobalConfigResponse => {
        let val = self.agents.global_config().await.he()?;
        ok_with(|out| { out.message.config = Some(json(out, &select_json(val, r.message.field_mask.as_ref())?)?); Ok(()) })
    },
    get_runtime_context(self, _c, _r: w::Empty) -> w::RuntimeContext => {
        let Some(context) = self.catalog.runtime_context().await.he()? else {
            return ok(w::RuntimeContext::default());
        };
        let process_kind = match context.process_kind {
            abi::HostProcessKind::Server => w::HostProcessKind::Server,
            abi::HostProcessKind::Cli => w::HostProcessKind::Cli,
        };
        ok(w::RuntimeContext {
            profile: context.profile,
            config_file: path_bytes(&context.config_file),
            permissions_file: path_bytes(&context.permissions_file),
            models_file: path_bytes(&context.models_file),
            additional_config_files: context.additional_config_files.iter().map(|p| path_bytes(p)).collect(),
            config_dir: path_bytes(&context.config_dir),
            state_dir: path_bytes(&context.state_dir),
            profile_state_dir: path_bytes(&context.profile_state_dir),
            process_kind: process_kind as i32,
        })
    },
    resolve_scope_catalog(self, c, r: h::ResolveScopeCatalogRequest) -> h::ResolveScopeCatalogResponse => {
        let h::ResolveScopeCatalogRequest { session, directory, page, field_mask } = r.message;
        let fields = ["workdir", "project_roots", "bundles", "runtime_fingerprint", "diagnostics"];
        let sel = mask(field_mask.as_ref(), &fields, &fields)?;
        let snap = self.catalog.resolve_scope_catalog(session.as_deref().map(parse).transpose()?, directory.clone().map(path).as_deref()).await.he()?;
        if sel.contains("bundles") {
            self.served.lock().unwrap_or_else(std::sync::PoisonError::into_inner).record(c.options.context_token, snap.bundles.clone().into());
        }
        let (off, max, key) = cursor(page.as_ref(), &(&self.bundle, session, directory, &field_mask, &snap.runtime_fingerprint))?;
        ok_with(|out| {
            out.message = h::ResolveScopeCatalogResponse {
                workdir: if sel.contains("workdir") { path_bytes(&snap.workdir) } else { vec![] },
                project_roots: if sel.contains("project_roots") { snap.project_roots.iter().map(|p| path_bytes(p)).collect() } else { vec![] },
                runtime_fingerprint: if sel.contains("runtime_fingerprint") { snap.runtime_fingerprint } else { String::new() },
                diagnostics: if sel.contains("diagnostics") { snap.diagnostics } else { vec![] },
                bundles: vec![], next_cursor: vec![],
            };
            if sel.contains("bundles") {
                let df = BUNDLE_DEFAULT.iter().copied().collect();
                out.message.next_cursor = next_cursor(key, off.saturating_add(max), snap.bundles.len());
                out.message.bundles = snap.bundles.iter().skip(off).take(max).map(|v| bundle_desc(out, v, &df)).collect::<Result<_>>()?;
            }
            Ok(())
        })
    },
    agent_call_options(self, _c, r: h::AgentCallOptionsRequest) -> h::AgentCallOptionsResponse => {
        let res = self.agents.agent_call_options(parse(&r.message.session)?, &r.message.agent.into()).await.he()?;
        ok(res.map_or_else(Default::default, |v| h::AgentCallOptionsResponse { system: v.system, model: v.model.as_ref().map(model), reasoning: v.reasoning }))
    },
    authorize_agent_run(self, _c, r: h::AuthorizeAgentRunRequest) -> w::Empty => {
        self.authorization.authorize_agent_run(parse(&r.message.session)?, &r.message.caller.into(), &r.message.agent.into()).await.he()?;
        Ok(Packet::default())
    },
    authorize_permission(self, _c, r: h::AuthorizePermissionRequest) -> w::Empty => {
        let act = required(r.message.action, "permission action")?;
        if act.name.trim().is_empty() { return Err(invalid("empty permission action")); }
        self.authorization.authorize_permission(Action::custom(act.name), decode_perm_res(r.message.resource)?, r.message.tool.as_deref(), r.message.read_only).await.he()?;
        Ok(Packet::default())
    },
}}
