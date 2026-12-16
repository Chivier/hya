//! Shared tool descriptor parsing and native tool registration.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock};

use crate::bundle::{Bundle, PreparedResource};
use crate::tool::effects::{
    EffectClass, EffectQuery, EffectSelector, Exclusivity, ToolCallEffects, apply_patch_effects,
};
use crate::tool::{
    AliasVisibility, ResolvedTool, Tool, ToolPermission, ToolRegistry, ToolViewFlags,
};
use serde::Deserialize;
use serde_json::Value;

#[derive(Deserialize)]
#[serde(untagged)]
enum DescriptorAlias {
    Name(String),
    Detailed {
        name: String,
        #[serde(default)]
        visibility: Option<AliasVisibility>,
    },
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum DescriptorPermission {
    ReadOnly,
    Tool,
    Command,
    Task,
    Interactive,
}

#[derive(Deserialize)]
struct ToolDescriptor {
    name: String,
    #[serde(default)]
    permission: Option<DescriptorPermission>,
    #[serde(default)]
    effects: Option<EffectSelector>,
    #[serde(default)]
    aliases: Vec<DescriptorAlias>,
    #[serde(default)]
    prompt_hint: Option<String>,
    #[serde(default)]
    protected: bool,
    #[serde(default)]
    view: ToolViewFlags,
    #[serde(default)]
    file_operations_rule: Option<String>,
}

pub(crate) fn descriptor_value(resource: &PreparedResource) -> Result<Value, String> {
    let path = &resource.source_path;
    let mut value: Value = if path.ends_with(".json") {
        serde_json::from_slice(resource.content.as_bytes()).map_err(|e| format!("{path}: {e}"))?
    } else {
        serde_norway::from_str(&resource.content).map_err(|e| format!("{path}: {e}"))?
    };
    if let Some(tools) = value.get_mut("tools") {
        return tools
            .as_array_mut()
            .and_then(|t| {
                t.iter_mut()
                    .find(|v| v.get("name").and_then(Value::as_str) == Some(&resource.local_id))
            })
            .map(Value::take)
            .ok_or_else(|| format!("{path}: no entry for `{}`", resource.local_id));
    }
    Ok(value)
}

/// Read the effects declared by a tool descriptor in a prepared JS bundle.
pub fn tool_effect_selector(resource: &PreparedResource) -> Result<Option<EffectSelector>, String> {
    let path = resource.source_path.as_str();
    if !(path.ends_with(".json") || path.ends_with(".yaml") || path.ends_with(".yml")) {
        return Ok(None);
    }
    match descriptor_value(resource)?.get_mut("effects") {
        Some(value) => serde_json::from_value(value.take()).map_err(|e| format!("{path}: {e}")),
        None => Ok(None),
    }
}

#[derive(Clone)]
pub(crate) struct DeclaredTool {
    name: String,
    permission: ToolPermission,
    effects: Option<EffectSelector>,
    aliases: Vec<(String, AliasVisibility)>,
    prompt: Option<String>,
    protected: bool,
    view: ToolViewFlags,
    overrides: Option<String>,
    file_operations_rule: Option<String>,
}

pub(crate) fn declared_tools(bundle: &Bundle) -> Result<Vec<DeclaredTool>, String> {
    let id = bundle.identity().id.as_str();
    bundle
        .tools()
        .iter()
        .map(|res| {
            let path = &res.source_path;
            let val = descriptor_value(res).map_err(|e| format!("{id}: {e}"))?;
            let d: ToolDescriptor =
                serde_json::from_value(val).map_err(|e| format!("{id}: {path}: {e}"))?;
            if d.name != res.local_id {
                return Err(format!(
                    "{id}: {path} declares `{}` but its resource id is `{}`",
                    d.name, res.local_id
                ));
            }
            let mut seen = BTreeSet::new();
            let aliases = d
                .aliases
                .into_iter()
                .map(|a| match a {
                    DescriptorAlias::Name(n) => (n, AliasVisibility::Hidden),
                    DescriptorAlias::Detailed { name, visibility } => {
                        (name, visibility.unwrap_or(AliasVisibility::Hidden))
                    }
                })
                .chain(
                    res.aliases
                        .iter()
                        .map(|a| (a.clone(), AliasVisibility::Hidden)),
                )
                .filter(|(n, _)| seen.insert(n.clone()))
                .collect();
            let permission = match d.permission {
                Some(DescriptorPermission::ReadOnly) => ToolPermission::ReadOnly,
                Some(DescriptorPermission::Command) => ToolPermission::Command,
                Some(DescriptorPermission::Task) => ToolPermission::Task,
                Some(DescriptorPermission::Tool | DescriptorPermission::Interactive) | None => {
                    ToolPermission::Tool
                }
            };
            Ok(DeclaredTool {
                name: d.name,
                permission,
                effects: d.effects,
                aliases,
                prompt: d.prompt_hint,
                protected: d.protected,
                view: d.view,
                overrides: res
                    .overrides
                    .clone()
                    .or_else(|| bundle.overrides().map(str::to_owned)),
                file_operations_rule: d.file_operations_rule,
            })
        })
        .collect()
}

fn origin(identity: &str) -> &'static str {
    static ORIGINS: OnceLock<Mutex<HashSet<&'static str>>> = OnceLock::new();
    let mut set = ORIGINS
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(&existing) = set.get(identity) {
        return existing;
    }
    let leaked: &'static str = Box::leak(identity.to_string().into_boxed_str());
    set.insert(leaked);
    leaked
}

#[cfg(unix)]
pub(crate) fn register_native_tools(
    registry: &ToolRegistry,
    identity: &str,
    declared: Vec<DeclaredTool>,
    mut tools: Vec<Arc<dyn Tool>>,
    mut queries: HashMap<String, Arc<dyn EffectQuery>>,
    bundle_slots: Option<Arc<tokio::sync::Semaphore>>,
) -> Result<(), String> {
    let exported: BTreeSet<_> = tools.iter().map(|t| t.name()).collect();
    let names: BTreeSet<_> = declared.iter().map(|t| t.name.as_str()).collect();
    if exported != names || exported.len() != tools.len() {
        let list: Vec<_> = tools.iter().map(|t| t.name()).collect();
        return Err(format!(
            "{identity} library exports {list:?} but its resources.tools declare {names:?}"
        ));
    }
    let (mut replaced, mut kept) = (BTreeSet::new(), Vec::with_capacity(declared.len()));
    for tool in declared {
        let Some(existing) = registry.resolve(&tool.name) else {
            kept.push(tool);
            continue;
        };
        let owner = registry
            .builtin_bundle_origin(&tool.name)
            .filter(|_| existing.tool.name() == tool.name)
            .ok_or_else(|| {
                format!(
                    "{identity}: `{}` is already registered as `{}`",
                    tool.name,
                    existing.tool.name()
                )
            })?;
        match (
            tool.overrides.as_deref() == Some(owner),
            registry.declared_override(&tool.name).as_deref() == Some(identity),
        ) {
            (true, false) => {
                replaced.insert(tool.name.clone());
                kept.push(tool);
            }
            (false, true) => {}
            _ => {
                return Err(format!(
                    "`{}` is exported by both {owner} and {identity}; exactly one must declare `overrides: <the other>`",
                    tool.name
                ));
            }
        }
    }
    let mut rules: Vec<(String, Vec<String>)> = Vec::new();
    for tool in &kept {
        if let Some(text) = &tool.file_operations_rule {
            match rules.iter_mut().find(|(k, _)| k == text) {
                Some((_, list)) => list.push(tool.name.clone()),
                None => rules.push((text.clone(), vec![tool.name.clone()])),
            }
        }
    }
    let mut claimed: BTreeSet<_> = kept.iter().map(|t| t.name.clone()).collect();
    for (alias, _) in kept.iter().flat_map(|t| &t.aliases) {
        let taken = registry
            .resolve(alias)
            .is_some_and(|r| !replaced.contains(r.tool.name()));
        if crate::tool::is_reserved_kernel_tool(alias) || taken || !claimed.insert(alias.clone()) {
            return Err(format!(
                "{identity}: alias `{alias}` is reserved or already registered"
            ));
        }
    }
    let origin = origin(identity);
    for name in &replaced {
        registry.remove(name);
    }
    for tool in kept {
        let pos = tools
            .iter()
            .position(|t| t.name() == tool.name)
            .ok_or_else(|| format!("{identity} exports no `{}`", tool.name))?;
        let resolved = ResolvedTool::new(tools.swap_remove(pos), tool.permission);
        let hashline = identity == "hya/hashline"
            && matches!(tool.name.as_str(), "read" | "grep")
            && tool.overrides.as_deref() == Some("hya/bare")
            && !queries.contains_key(&tool.name);
        let mut resolved = if identity == "hya/coding-extras" && tool.name == "apply_patch" {
            resolved.with_effects(Arc::new(apply_patch_effects))
        } else if identity == "hya/multi-agent" && tool.name == "wait" {
            resolved.with_effects(Arc::new(|_, _| {
                ToolCallEffects::new(EffectClass::SessionControl, Exclusivity::Exclusive)
            }))
        } else if hashline {
            let (is_read, selector) = (tool.name == "read", tool.effects);
            resolved
                .with_effects(Arc::new(move |input, workdir| {
                    let mut eff = if is_read {
                        let p = input
                            .get("path")
                            .and_then(Value::as_str)
                            .filter(|p| !p.is_empty())
                            .or_else(|| input.get("filePath").and_then(Value::as_str));
                        ToolCallEffects::read_only().with_path(workdir, p, true, false)
                    } else {
                        crate::tool::effects::grep_effects(input, workdir)
                    };
                    if eff.exclusivity != Exclusivity::Exclusive
                        && let Some(sel) = &selector
                    {
                        let d = ToolCallEffects::from_selector(sel, input, workdir);
                        eff.read_set.extend(d.read_set);
                        eff.write_set = d.write_set;
                        eff.effect_class = d.effect_class;
                        eff.exclusivity = d.exclusivity;
                        eff.barrier = d.barrier;
                    }
                    eff
                }))
                .with_hashline_reader()
        } else {
            resolved.with_effect_selector(tool.effects)
        };
        resolved.effect_query = queries.remove(&tool.name);
        resolved.bundle_slots = bundle_slots.clone();
        registry.register_resolved_builtin(
            resolved,
            tool.aliases.iter().map(|(a, v)| (a.as_str(), *v)),
            origin,
            tool.prompt.as_deref(),
        );
        registry.set_view_flags(&tool.name, tool.view);
        if tool.protected {
            registry.set_protected(&tool.name);
        }
        if let Some(target) = &tool.overrides {
            registry.set_overrides(&tool.name, target);
        }
    }
    for (text, list) in rules {
        registry.add_file_operations_rule(list, &text);
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use crate::tool::effects::ResourceKey;
    use crate::tool::{ToolCtx, ToolError};
    use futures::future::BoxFuture;
    use hya_native_v3_wire::domain::ToolSchema;
    use serde_json::json;

    struct Named(&'static str);
    impl Tool for Named {
        fn name(&self) -> &str {
            self.0
        }
        fn schema(&self) -> ToolSchema {
            crate::fixtures::object_tool(self.0, String::new())
        }
        fn execute<'a>(
            &'a self,
            _: &'a ToolCtx,
            _: Value,
        ) -> BoxFuture<'a, Result<Value, ToolError>> {
            Box::pin(async { Ok(Value::Null) })
        }
    }

    fn declared(json: &str, overrides: Option<&str>) -> DeclaredTool {
        let d: ToolDescriptor = serde_json::from_str(json).unwrap();
        DeclaredTool {
            name: d.name,
            permission: ToolPermission::ReadOnly,
            effects: d.effects,
            aliases: vec![],
            prompt: d.prompt_hint,
            protected: d.protected,
            view: d.view,
            overrides: overrides.map(str::to_owned),
            file_operations_rule: d.file_operations_rule,
        }
    }

    fn register(
        reg: &ToolRegistry,
        id: &str,
        decls: Vec<DeclaredTool>,
        tools: Vec<Arc<dyn Tool>>,
    ) -> Result<(), String> {
        register_native_tools(reg, id, decls, tools, HashMap::new(), None)
    }

    fn load_wait(reg: &ToolRegistry, id: &str, overrides: Option<&str>) -> Result<(), String> {
        register(
            reg,
            id,
            vec![declared(r#"{"name":"wait"}"#, overrides)],
            vec![Arc::new(Named("wait"))],
        )
    }

    #[test]
    fn descriptor_effects_and_metadata_reach_registry() {
        let reg = ToolRegistry::default();
        let mut read = declared(
            r#"{"name":"read","effects":{"effect_class":"read_only","read_set":["/filePath"]}}"#,
            Some("hya/bare"),
        );
        read.aliases
            .push(("inspect".into(), AliasVisibility::Hidden));
        register(
            &reg,
            "hya/hashline",
            vec![
                read,
                declared(
                    r#"{"name":"grep","effects":{"effect_class":"read_only"}}"#,
                    Some("hya/bare"),
                ),
            ],
            vec![Arc::new(Named("read")), Arc::new(Named("grep"))],
        )
        .unwrap();
        register(
            &reg,
            "hya/multi-agent",
            vec![declared(
                r#"{"name":"wait","effects":{"effect_class":"read_only"}}"#,
                None,
            )],
            vec![Arc::new(Named("wait"))],
        )
        .unwrap();
        register(
            &reg,
            "hya/coding-extras",
            vec![declared(r#"{"name":"apply_patch"}"#, None)],
            vec![Arc::new(Named("apply_patch"))],
        )
        .unwrap();
        register(
            &reg,
            "acme/files",
            vec![
                declared(r#"{"name":"peek","prompt_hint":"peek at a file","protected":true,"view":{"inject":"always"}}"#, Some("hya/bare")),
                declared(r#"{"name":"ls","file_operations_rule":"Use ls, not the shell"}"#, None),
            ],
            vec![Arc::new(Named("peek")), Arc::new(Named("ls"))],
        ).unwrap();
        let snap = reg.snapshot();
        let cwd = std::env::current_dir().unwrap();
        for n in ["read", "inspect", "grep"] {
            assert!(snap.resolve(n).unwrap().is_hashline_reader());
        }
        assert!(!snap.resolve("peek").unwrap().is_hashline_reader());
        let read_eff = snap
            .resolve("inspect")
            .unwrap()
            .call_effects(&json!({"filePath":"Cargo.toml"}), &cwd);
        assert_eq!(read_eff.effect_class, EffectClass::ReadOnly);
        assert_eq!(
            read_eff.read_set,
            [ResourceKey::for_path(&cwd, "Cargo.toml").unwrap()].into()
        );
        let grep = snap.resolve("grep").unwrap();
        for inp in [json!({}), json!({"path":"."})] {
            assert_eq!(
                grep.call_effects(&inp, std::path::Path::new("."))
                    .exclusivity,
                Exclusivity::Concurrent
            );
        }
        for bad in [Value::Null, json!(0), json!(false), json!([]), json!({})] {
            assert_eq!(
                grep.call_effects(&json!({"path":bad}), std::path::Path::new("."))
                    .exclusivity,
                Exclusivity::Exclusive
            );
        }
        let wait_eff = snap
            .resolve("wait")
            .unwrap()
            .call_effects(&json!({}), std::path::Path::new("."));
        assert_eq!(
            (
                wait_eff.effect_class,
                wait_eff.exclusivity,
                wait_eff.barrier
            ),
            (EffectClass::SessionControl, Exclusivity::Exclusive, true)
        );
        let patch = snap.resolve("apply_patch").unwrap();
        let text = "*** Begin Patch\n*** Add File: first.txt\n+new\n*** Update File: Cargo.toml\n*** Move to: moved.toml\n@@\n-old\n+new\n*** Delete File: remove.txt\n*** End Patch";
        let peff = patch.call_effects(&json!({"patchText":text}), std::path::Path::new("."));
        assert_eq!(
            (peff.exclusivity, peff.read_set.len(), peff.write_set.len()),
            (Exclusivity::Concurrent, 2, 4)
        );
        for p in [
            "first.txt",
            "Cargo.toml",
            "moved.toml",
            "remove.txt",
            "unrelated.txt",
        ] {
            let other = ToolCallEffects::new(EffectClass::WorkspaceWrite, Exclusivity::Concurrent)
                .with_path(std::path::Path::new("."), Some(p), true, true);
            assert_eq!(
                ToolCallEffects::waits_for_earlier(Some(&peff), Some(&other)),
                p != "unrelated.txt"
            );
        }
        for bad in [
            json!({}),
            json!({"patchText":"bad"}),
            json!({"patchText":"*** Begin Patch\n*** Add File: ../bad\n+x\n*** End Patch"}),
        ] {
            assert_eq!(
                patch
                    .call_effects(&bad, std::path::Path::new("."))
                    .exclusivity,
                Exclusivity::Exclusive
            );
        }
        assert_eq!(snap.prompt_line("peek"), Some("peek at a file"));
        assert!(snap.is_protected("peek") && !snap.is_protected("ls"));
        assert!(snap.view_flags("peek").inject.is_some());
        assert_eq!(reg.declared_override("peek").as_deref(), Some("hya/bare"));
        assert_eq!(
            snap.file_operations_rule(|t| t == "ls"),
            Some("Use ls, not the shell")
        );
        assert_eq!(snap.file_operations_rule(|t| t == "peek"), None);
        assert!(
            register(
                &ToolRegistry::default(),
                "acme/files",
                vec![declared(r#"{"name":"peek"}"#, None)],
                vec![Arc::new(Named("peek")), Arc::new(Named("extra"))]
            )
            .unwrap_err()
            .contains("declare")
        );
    }

    #[test]
    fn overrides_aliases_and_rules_are_order_independent() {
        for order in [["acme/base", "acme/better"], ["acme/better", "acme/base"]] {
            let reg = ToolRegistry::default();
            for id in order {
                load_wait(&reg, id, (id == "acme/better").then_some("acme/base")).unwrap();
            }
            assert_eq!(reg.builtin_bundle_origin("wait"), Some("acme/better"));
            let wrong = ToolRegistry::default();
            let ov = |id| (id == "acme/better").then_some("acme/third");
            load_wait(&wrong, order[0], ov(order[0])).unwrap();
            assert!(
                load_wait(&wrong, order[1], ov(order[1]))
                    .unwrap_err()
                    .contains("exactly one must declare")
            );
        }
        let both = ToolRegistry::default();
        load_wait(&both, "acme/base", Some("acme/better")).unwrap();
        assert!(
            load_wait(&both, "acme/better", Some("acme/base"))
                .unwrap_err()
                .contains("exactly one must declare")
        );
        assert_eq!(both.builtin_bundle_origin("wait"), Some("acme/base"));

        let load_alias = |reg: &ToolRegistry, id: &str, ov: Option<&str>| {
            if id == "acme/base" {
                return load_wait(reg, id, ov);
            }
            let mut a = declared(r#"{"name":"waiting"}"#, ov);
            a.aliases.push(("wait".into(), AliasVisibility::Hidden));
            register(reg, id, vec![a], vec![Arc::new(Named("waiting"))])
        };
        for order in [["acme/base", "acme/aliased"], ["acme/aliased", "acme/base"]] {
            for ov in [None, Some(order[0])] {
                let reg = ToolRegistry::default();
                load_alias(&reg, order[0], None).unwrap();
                assert!(
                    load_alias(&reg, order[1], ov)
                        .unwrap_err()
                        .contains("`wait`")
                );
                assert_eq!(reg.schemas().len(), 1);
            }
        }
        let with_rule = || {
            (
                vec![declared(
                    r#"{"name":"wait","file_operations_rule":"Use wait"}"#,
                    None,
                )],
                vec![Arc::new(Named("wait")) as Arc<dyn Tool>],
            )
        };
        let (replaced, skipped) = (ToolRegistry::default(), ToolRegistry::default());
        let (d, t) = with_rule();
        register(&replaced, "acme/base", d, t).unwrap();
        load_wait(&replaced, "acme/better", Some("acme/base")).unwrap();
        load_wait(&skipped, "acme/better", Some("acme/base")).unwrap();
        let (d, t) = with_rule();
        register(&skipped, "acme/base", d, t).unwrap();
        for reg in [replaced, skipped] {
            assert_eq!(reg.snapshot().file_operations_rule(|t| t == "wait"), None);
        }
    }
}
