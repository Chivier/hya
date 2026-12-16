//! Registry invariants: canonical names, hidden aliases, bundle ownership,
//! protected names, and namespacing.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::Arc;

use futures::future::BoxFuture;
use hya_backend::tool::{
    AliasVisibility, DuplicateName, ResolvedTool, Tool, ToolCtx, ToolError, ToolPermission,
    ToolRegistry, namespace_of, namespaced_name,
};
use hya_native_v3_wire::domain::ToolSchema;
use serde_json::{Value, json};

struct NamedTestTool(&'static str);

impl Tool for NamedTestTool {
    fn name(&self) -> &str {
        self.0
    }

    fn schema(&self) -> ToolSchema {
        crate::fixtures::object_tool(self.0, "test")
    }

    fn execute<'a>(
        &'a self,
        _ctx: &'a ToolCtx,
        _input: Value,
    ) -> BoxFuture<'a, Result<Value, ToolError>> {
        Box::pin(async move { Ok(json!({ "ok": true })) })
    }
}

/// A registry with three builtins: `peek` (read-only, hidden alias `glance`),
/// `fetch_url` (hidden alias `fetch`), and `run` (command), all from `acme/tools`.
fn builtin_registry() -> ToolRegistry {
    let registry = ToolRegistry::default();
    for (name, permission, aliases) in [
        ("peek", ToolPermission::ReadOnly, ["glance"].as_slice()),
        ("fetch_url", ToolPermission::Tool, ["fetch"].as_slice()),
        ("run", ToolPermission::Command, [].as_slice()),
    ] {
        registry.register_builtin(
            Arc::new(NamedTestTool(name)),
            permission,
            aliases
                .iter()
                .map(|alias| (*alias, AliasVisibility::Hidden)),
            "acme/tools",
            None,
        );
    }
    registry
}

#[test]
fn registry_rejects_duplicates_hides_aliases_and_freezes_snapshots() {
    let registry = builtin_registry();
    assert!(registry.register(Arc::new(NamedTestTool("peek"))).is_err());
    assert!(
        registry
            .register(Arc::new(NamedTestTool("glance")))
            .is_err()
    );
    for reserved in hya_backend::tool::RESERVED_KERNEL_TOOLS {
        assert!(
            registry
                .register(Arc::new(NamedTestTool(reserved)))
                .is_err()
        );
    }

    let visible: Vec<_> = registry
        .schemas()
        .into_iter()
        .map(|s| s.name.as_str().to_string())
        .collect();
    for (canonical, alias) in [("peek", "glance"), ("fetch_url", "fetch")] {
        assert_eq!(registry.get(alias).unwrap().name(), canonical);
        assert!(visible.iter().any(|n| n == canonical), "{canonical} hidden");
        assert!(visible.iter().all(|n| n != alias), "{alias} leaked");
    }

    let frozen = registry.snapshot();
    registry.remove("fetch_url");
    assert!(registry.get("fetch_url").is_none());
    assert!(registry.get("fetch").is_none());
    assert!(frozen.resolve("fetch").is_some());
    assert_eq!(frozen.aliases_for_canonical("fetch_url"), ["fetch"]);

    registry
        .register_with_permission(Arc::new(NamedTestTool("late_tool")), ToolPermission::Mcp)
        .unwrap();
    assert!(frozen.resolve("late_tool").is_none());
    assert_eq!(
        registry.resolve("late_tool").unwrap().permission,
        ToolPermission::Mcp
    );
}

#[test]
fn dispatch_identity_and_permission_metadata_resolution() {
    let first = builtin_registry().snapshot();
    let second = builtin_registry().snapshot();
    let canonical_names: Vec<_> = first
        .canonical_tools()
        .into_iter()
        .map(|(n, _)| n)
        .collect();
    assert_eq!(canonical_names.len(), 3);
    for name in &canonical_names {
        let a = first.dispatch_identity_v1(name).expect("builtin identity");
        assert_eq!(Some(a), second.dispatch_identity_v1(name));
        assert_ne!(a, [0_u8; 32]);
    }
    assert_ne!(
        first.dispatch_identity_v1("peek"),
        first.dispatch_identity_v1("run")
    );

    let registry = builtin_registry();
    registry
        .register_with_permission(
            Arc::new(NamedTestTool("unidentified")),
            ToolPermission::Tool,
        )
        .unwrap();
    registry
        .register_resolved(
            ResolvedTool::new(Arc::new(NamedTestTool("identified")), ToolPermission::Mcp),
            &["identified_alias".to_string()],
            Some([0x42_u8; 32]),
        )
        .unwrap();
    let snap = registry.snapshot();
    assert_eq!(snap.dispatch_identity_v1("unidentified"), None);
    assert_eq!(snap.dispatch_identity_v1("identified"), Some([0x42_u8; 32]));
    assert_eq!(snap.dispatch_identity_v1("identified_alias"), None);
    registry.remove("identified");
    assert_eq!(registry.snapshot().dispatch_identity_v1("identified"), None);
    assert_eq!(snap.dispatch_identity_v1("identified"), Some([0x42_u8; 32]));

    for (name, permission) in [
        ("peek", ToolPermission::ReadOnly),
        ("glance", ToolPermission::ReadOnly),
        ("fetch", ToolPermission::Tool),
        ("run", ToolPermission::Command),
    ] {
        assert_eq!(
            registry.resolve(name).unwrap().permission,
            permission,
            "{name}"
        );
    }
    assert_eq!(registry.resolve("fetch").unwrap().tool.name(), "fetch_url");
    assert!(
        registry
            .resolve("run")
            .unwrap()
            .invocation(&json!({}))
            .is_err(),
        "a command tool needs a string command"
    );

    registry
        .register(Arc::new(NamedTestTool("mcp__looks_like_mcp")))
        .unwrap();
    assert_eq!(
        registry.resolve("mcp__looks_like_mcp").unwrap().permission,
        ToolPermission::Tool
    );
}

#[test]
fn namespaced_names_compose_validate_and_register() {
    let full = namespaced_name("alpha", "update_status").unwrap();
    assert_eq!(full, "alpha__update_status");
    assert_eq!(namespace_of(&full), Some("alpha"));
    assert_eq!(namespace_of("read"), None);
    assert_eq!(namespace_of("mcp__github__read"), Some("mcp"));
    assert_eq!(namespace_of("__read"), None);
    assert_eq!(namespace_of("alpha__"), None);
    assert_eq!(
        namespaced_name("my_tools", "update-status").unwrap(),
        "my_tools__update-status"
    );

    for (ns, local) in [
        ("", "read"),
        ("alpha", ""),
        ("to do", "read"),
        ("alpha:", "read"),
        ("alpha", "re/ad"),
        ("alpha__x", "read"),
        ("alpha", "read__status"),
    ] {
        assert!(
            namespaced_name(ns, local).is_err(),
            "ns={ns:?} local={local:?}"
        );
    }

    let registry = builtin_registry();
    registry
        .register_with_permission(Arc::new(NamedTestTool("alpha__read")), ToolPermission::Tool)
        .unwrap();
    registry
        .register_with_permission(Arc::new(NamedTestTool("beta__read")), ToolPermission::Tool)
        .unwrap();
    let err = registry
        .register_with_permission(Arc::new(NamedTestTool("alpha__read")), ToolPermission::Tool)
        .unwrap_err();
    assert!(matches!(err, DuplicateName { ref name } if name == "alpha__read"));
}

#[test]
fn origin_protected_and_override_records_follow_the_entry() {
    let registry = builtin_registry();
    registry.set_protected("peek");
    registry.set_overrides("peek", "hya/bare");
    let frozen = registry.snapshot();
    assert_eq!(registry.builtin_bundle_origin("peek"), Some("acme/tools"));
    assert_eq!(
        registry.declared_override("peek").as_deref(),
        Some("hya/bare")
    );
    assert!(frozen.is_protected("peek"));
    assert!(!frozen.is_protected("run"));
    // Kernel-reserved names and the standard `read` are protected unregistered.
    for always in ["read", "todo", "rewrite"] {
        assert!(frozen.is_protected(always), "{always}");
    }

    let copy = ToolRegistry::from_snapshot(&frozen);
    assert!(copy.logically_matches(&frozen));
    copy.set_overrides("run", "acme/other");
    assert!(!copy.logically_matches(&frozen));

    registry.remove("peek");
    assert_eq!(registry.builtin_bundle_origin("peek"), None);
    assert_eq!(registry.declared_override("peek"), None);
    assert!(!registry.snapshot().is_protected("peek"));
    assert!(frozen.is_protected("peek"));
}

#[test]
fn prompt_lines_and_file_operations_rules_are_recorded_with_registration() {
    let alpha: Arc<dyn Tool> = Arc::new(NamedTestTool("alpha"));
    let beta: Arc<dyn Tool> = Arc::new(NamedTestTool("beta"));
    let build = |line: &str, rule: &str| {
        let registry = ToolRegistry::default();
        registry.register_builtin(
            Arc::clone(&alpha),
            ToolPermission::Tool,
            [],
            "acme/alpha",
            Some(line),
        );
        registry.register_builtin(
            Arc::clone(&beta),
            ToolPermission::Tool,
            [],
            "acme/alpha",
            None,
        );
        registry.add_file_operations_rule(vec!["alpha".to_string()], rule);
        registry
    };
    let frozen = build("do alpha", "Use alpha").snapshot();
    assert_eq!(frozen.prompt_line("alpha"), Some("do alpha"));
    assert_eq!(frozen.prompt_line("beta"), None);
    assert_eq!(
        frozen.file_operations_rule(|t| t == "alpha"),
        Some("Use alpha")
    );
    assert_eq!(frozen.file_operations_rule(|t| t == "beta"), None);

    let copy = ToolRegistry::from_snapshot(&frozen);
    assert!(copy.logically_matches(&frozen));
    copy.remove("alpha");
    assert_eq!(copy.snapshot().prompt_line("alpha"), None);

    assert!(build("do alpha", "Use alpha").logically_matches(&frozen));
    assert!(!build("do alpha differently", "Use alpha").logically_matches(&frozen));
    assert!(!build("do alpha", "Use beta").logically_matches(&frozen));
}
