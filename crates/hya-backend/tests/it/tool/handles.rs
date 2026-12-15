//! Resource handles (`artifact://`, `skill://`, `local://`), query projections,
//! `read`/`write` handle integration, and external scheme extension dispatch.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::{Arc, Mutex};

use futures::future::BoxFuture;
use hya_backend::tool::handle::{
    ArtifactId, HandleError, HandleRef, HandleRouter, HandleScheme, Projection, SchemeBinding,
    SchemeDispatch, SchemeHandler, SchemeReadTool, SchemeRegistry, SchemeRegistryError,
    SchemeWriteTool,
};
use hya_backend::tool::{
    SkillCatalogEntry, SkillCatalogOrigin, SkillPlane, Tool, ToolCtx, ToolError, ToolResultPolicy,
};
use hya_native_v3_wire::domain::ToolSchema;
use serde_json::{Value, json};

use crate::tool::common::{TempDirGuard, ctx_with, tempdir};
use hya_backend::tool::PermissionPolicy;

#[test]
fn handle_ref_parses_schemes_projections_and_rejects_paths_and_malformed() {
    for (text, scheme) in [
        ("artifact://198", HandleScheme::Artifact),
        ("skill://code-review", HandleScheme::Skill),
        ("local://notes/2026-09/plan.md", HandleScheme::Local),
    ] {
        let parsed: HandleRef = text.parse().unwrap();
        assert_eq!(parsed.scheme(), scheme);
        assert_eq!(parsed.projection(), &Projection::Whole);
        assert_eq!(parsed.to_string(), text);
    }

    for (text, expected) in [
        (
            "artifact://198?lines=10-20",
            Projection::Lines {
                start: 10,
                end: Some(20),
            },
        ),
        (
            "artifact://1?lines=5",
            Projection::Lines {
                start: 5,
                end: None,
            },
        ),
        ("artifact://1?head=40", Projection::Head { lines: 40 }),
        ("artifact://1?tail=40", Projection::Tail { lines: 40 }),
        (
            "artifact://1?grep=error",
            Projection::Grep {
                pattern: "error".into(),
            },
        ),
        (
            "artifact://1?q=.usage.input",
            Projection::Query {
                path: ".usage.input".into(),
            },
        ),
    ] {
        let parsed: HandleRef = text.parse().unwrap();
        assert_eq!(parsed.projection(), &expected, "{text}");
        assert_eq!(parsed.to_string(), text, "{text}");
    }

    assert!(HandleRef::looks_like_handle("artifact://198"));
    assert!(HandleRef::looks_like_handle("skill://x"));
    assert!(!HandleRef::looks_like_handle("src/main.rs"));
    assert!(!HandleRef::looks_like_handle("https://example.com"));

    // Plain paths, foreign schemes, malformed syntax, and traversal are rejected.
    for bad in [
        "src/main.rs",
        "/abs/path/file.txt",
        "./relative.txt",
        "../up.txt",
        "C:\\windows\\path.txt",
        "",
        "https://example.com/x",
        "file:///etc/passwd",
        "xd://resolve",
        "artifact://",
        "artifact:/198",
        "artifact://198?",
        "artifact://198?unknown=1",
        "artifact://198?lines=abc",
        "artifact://198?head=0",
        "artifact://198?lines=20-10",
        "local://../outside.txt",
        "local://notes/../../outside.txt",
        "artifact://..",
        "local:///absolute",
    ] {
        assert!(bad.parse::<HandleRef>().is_err(), "{bad} must fail");
    }
    assert!(matches!(
        "src/main.rs".parse::<HandleRef>(),
        Err(HandleError::NotAHandle(_))
    ));
}

#[cfg(unix)]
#[tokio::test]
async fn artifact_resolution_refuses_symlinks_and_oversized_metadata() {
    use std::fs;
    use std::os::unix::fs::symlink;

    let dir = tempfile::tempdir().unwrap();
    let router = HandleRouter::new(dir.path());
    let root = router.artifacts().root();
    fs::create_dir_all(root).unwrap();
    fs::write(dir.path().join("outside"), "outside").unwrap();
    symlink(dir.path().join("outside"), root.join("linked")).unwrap();
    fs::write(root.join("body"), "text").unwrap();
    let meta = root.join("body.meta.json");
    symlink(dir.path().join("outside"), &meta).unwrap();

    for uri in ["artifact://linked", "artifact://body"] {
        assert!(
            router
                .resolve_uri(None, uri)
                .await
                .unwrap_err()
                .to_string()
                .contains("not a regular file")
        );
    }
    fs::remove_file(&meta).unwrap();
    fs::File::create(&meta)
        .unwrap()
        .set_len((16 << 20) + 1)
        .unwrap();
    assert!(
        router
            .resolve_uri(None, "artifact://body")
            .await
            .unwrap_err()
            .to_string()
            .contains("16777216 byte artifact metadata limit")
    );

    let moved = dir.path().join("moved");
    fs::rename(root, &moved).unwrap();
    symlink(&moved, root).unwrap();
    assert!(matches!(
        router.resolve_uri(None, "artifact://body").await,
        Err(HandleError::MalformedPath(_))
    ));
    fs::remove_file(root).unwrap();
    fs::rename(&moved, root).unwrap();
    let state = dir.path().join(".hya");
    let moved_state = dir.path().join("moved-state");
    fs::rename(&state, &moved_state).unwrap();
    symlink(&moved_state, &state).unwrap();
    assert!(matches!(
        router.resolve_uri(None, "artifact://body").await,
        Err(HandleError::MalformedPath(_))
    ));
}

#[test]
fn handle_router_resolves_spills_projections_local_skills_and_write_targets() {
    let dir = tempdir("handle-router");
    let _guard = TempDirGuard::new(&dir);
    let skill_dir = dir.join("skills/code-review");
    let skills = SkillPlane::from_snapshot(Arc::new(vec![SkillCatalogEntry {
        name: "code-review".into(),
        description: "Review a diff".into(),
        content: "Look for unhandled errors.\n".into(),
        allowed_tools: Vec::new(),
        model: None,
        path: skill_dir.join("SKILL.md"),
        dir: skill_dir,
        origin: SkillCatalogOrigin::Filesystem,
        disable_model_invocation: false,
    }]));
    let router = HandleRouter::new(&dir).with_skills(skills);

    // Spill & retrieve + line/grep projections.
    let body = (1..=10)
        .map(|n| format!("line {n}"))
        .collect::<Vec<_>>()
        .join("\n");
    let meta = router
        .artifacts()
        .store("bash", "text/plain", body.as_bytes())
        .unwrap();
    let h = meta.handle();
    assert_eq!(router.resolve(&h.parse().unwrap()).unwrap().body, body);
    assert_eq!(
        router
            .resolve(&format!("{h}?head=2").parse().unwrap())
            .unwrap()
            .body,
        "line 1\nline 2\n"
    );
    assert_eq!(
        router
            .resolve(&format!("{h}?tail=2").parse().unwrap())
            .unwrap()
            .body,
        "line 9\nline 10\n"
    );
    assert_eq!(
        router
            .resolve(&format!("{h}?lines=3-4").parse().unwrap())
            .unwrap()
            .body,
        "line 3\nline 4\n"
    );
    assert_eq!(
        router
            .resolve(&format!("{h}?lines=9").parse().unwrap())
            .unwrap()
            .body,
        "line 9\nline 10\n"
    );
    assert_eq!(
        router
            .resolve(&format!("{h}?grep=line 1$").parse().unwrap())
            .unwrap()
            .body,
        "line 1\n"
    );

    // JSON query projection.
    let jbody =
        json!({ "usage": { "input": 1234 }, "items": ["alpha", "beta"], "stdout": "raw\ntext" })
            .to_string();
    let jh = router
        .artifacts()
        .store("bash", "application/json", jbody.as_bytes())
        .unwrap()
        .handle();
    assert_eq!(
        router
            .resolve(&format!("{jh}?q=.usage.input").parse().unwrap())
            .unwrap()
            .body,
        "1234"
    );
    assert_eq!(
        router
            .resolve(&format!("{jh}?q=.items.1").parse().unwrap())
            .unwrap()
            .body,
        "beta"
    );
    assert_eq!(
        router
            .resolve(&format!("{jh}?q=.stdout").parse().unwrap())
            .unwrap()
            .body,
        "raw\ntext"
    );

    // Skill resolution and missing resources.
    assert!(
        router
            .resolve(&"skill://code-review".parse().unwrap())
            .unwrap()
            .body
            .contains("unhandled errors")
    );
    for missing in ["artifact://0-0-0", "local://nope.md", "skill://nope"] {
        assert!(
            router
                .resolve(&missing.parse().unwrap())
                .unwrap_err()
                .to_string()
                .contains("not found")
        );
    }

    // ArtifactId allowlist.
    for bad in ["", "a/b", "a\\b", "..", "a.b", "a b"] {
        assert!(ArtifactId::parse(bad).is_err());
    }
    assert!(ArtifactId::parse("1758196800000-42-7").is_ok());

    // Local write target round-trip & refusals (read-only schemes, projections, symlink escape).
    let target = router
        .write_target(&"local://notes/plan.md".parse().unwrap())
        .unwrap();
    assert!(target.starts_with(dir.join(".hya/local")) && target.ends_with("notes/plan.md"));
    std::fs::create_dir_all(target.parent().unwrap()).unwrap();
    std::fs::write(&target, "# plan\n").unwrap();
    assert_eq!(
        router
            .resolve(&"local://notes/plan.md".parse().unwrap())
            .unwrap()
            .body,
        "# plan\n"
    );

    for ro in ["artifact://abc123", "skill://code-review"] {
        assert!(matches!(
            router.write_target(&ro.parse().unwrap()),
            Err(HandleError::NotWritable(_))
        ));
    }
    assert!(matches!(
        router.write_target(&"local://notes.md?head=3".parse().unwrap()),
        Err(HandleError::MalformedQuery(_))
    ));
    #[cfg(unix)]
    {
        let outside = dir.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, dir.join(".hya/local/escape")).unwrap();
        assert!(matches!(
            router.write_target(&"local://escape/owned.txt".parse().unwrap()),
            Err(HandleError::MalformedPath(_))
        ));
    }
}

#[test]
fn context_handles_resolve_artifacts_and_local_payloads() {
    let dir = tempdir("handle-rw");
    let _guard = TempDirGuard::new(&dir);
    let ctx = ctx_with(PermissionPolicy::default(), dir.clone());
    let handle = format!(
        "artifact://{}",
        ctx.artifacts
            .store(&dir)
            .store("bash", "text/plain", b"one\ntwo\nthree\nfour\n")
            .unwrap()
            .id
    );
    let router = ctx.handles();
    let resolve = |text: &str| router.resolve(&text.parse::<HandleRef>().unwrap());

    let whole = resolve(&handle).unwrap();
    assert_eq!(whole.body, "one\ntwo\nthree\nfour\n");
    assert_eq!(whole.media_type, "text/plain");
    let head = resolve(&format!("{handle}?head=2")).unwrap().body;
    assert!(head.contains("two") && !head.contains("four"), "{head}");
    assert!(matches!(
        resolve("artifact://does-not-exist"),
        Err(HandleError::NotFound(_))
    ));
    assert!("https://example.com/x".parse::<HandleRef>().is_err());

    let local: HandleRef = "local://notes/plan.md".parse().unwrap();
    let target = router.write_target(&local).unwrap();
    assert!(target.starts_with(dir.join(".hya/local")));
    std::fs::create_dir_all(target.parent().unwrap()).unwrap();
    std::fs::write(&target, "step one\nstep two\n").unwrap();
    assert!(router.resolve(&local).unwrap().body.contains("step two"));

    // Artifacts are immutable captures.
    assert!(matches!(
        router.write_target(&handle.parse().unwrap()),
        Err(HandleError::NotWritable(HandleScheme::Artifact))
    ));
    assert_eq!(resolve(&handle).unwrap().body, whole.body);
}

struct RecordingTool {
    name: String,
    body: String,
    seen: Mutex<Vec<String>>,
}

impl Tool for RecordingTool {
    fn name(&self) -> &str {
        &self.name
    }
    fn schema(&self) -> ToolSchema {
        crate::fixtures::object_tool(self.name.clone(), "recording")
    }
    fn result_policy(&self) -> ToolResultPolicy {
        ToolResultPolicy::Coding
    }
    fn execute<'a>(
        &'a self,
        _ctx: &'a ToolCtx,
        input: Value,
    ) -> BoxFuture<'a, Result<Value, ToolError>> {
        Box::pin(async move {
            if let Some(r) = input.get("reference").and_then(Value::as_str) {
                self.seen.lock().unwrap().push(r.to_string());
            }
            Ok(json!({ "output": self.body }))
        })
    }
}

#[tokio::test]
async fn scheme_registry_and_read_write_dispatch() {
    let mut reg = SchemeRegistry::new();
    reg.register(
        "db",
        SchemeBinding::new("plugin:vecdb", "vecdb__query", false),
    )
    .unwrap();
    assert_eq!(
        reg.resolve("db").map(SchemeBinding::canonical_tool),
        Some("vecdb__query")
    );
    assert!(reg.resolve("nosuch").is_none());

    for protected in ["artifact", "skill", "local"] {
        assert_eq!(
            SchemeRegistry::new()
                .register(protected, SchemeBinding::new("plugin:x", "x__y", false))
                .unwrap_err(),
            SchemeRegistryError::ProtectedScheme(protected.into())
        );
    }
    let conflict = reg
        .register("db", SchemeBinding::new("plugin:second", "second__q", true))
        .unwrap_err();
    assert!(
        conflict.to_string().contains("plugin:first")
            || conflict.to_string().contains("plugin:vecdb")
    );

    assert!(SchemeRegistry::is_valid_scheme_token("vec-db_2"));
    for bad in ["d", "", "has__sep", "no space", "no.dot"] {
        assert!(!SchemeRegistry::is_valid_scheme_token(bad));
    }

    let db_owner = Arc::new(RecordingTool {
        name: "vecdb__query".into(),
        body: "rows".into(),
        seen: Mutex::default(),
    });
    let kv_owner = Arc::new(RecordingTool {
        name: "kv__put".into(),
        body: "stored".into(),
        seen: Mutex::default(),
    });
    let dispatch = SchemeDispatch::new(
        [
            (
                "db".into(),
                SchemeHandler::new(
                    SchemeBinding::new("plugin:vecdb", "vecdb__query", false),
                    db_owner.clone(),
                ),
            ),
            (
                "kv".into(),
                SchemeHandler::new(
                    SchemeBinding::new("plugin:kv", "kv__put", true),
                    kv_owner.clone(),
                ),
            ),
        ]
        .into_iter()
        .collect(),
    );
    let inner = |name: &str| {
        Arc::new(RecordingTool {
            name: name.into(),
            body: format!("inner {name}"),
            seen: Mutex::default(),
        })
    };
    let (inner_read, inner_write) = (inner("read"), inner("write"));
    let read = SchemeReadTool::new(inner_read.clone(), dispatch.clone());
    let write = SchemeWriteTool::new(inner_write.clone(), dispatch);

    let dir = tempdir("scheme-dispatch");
    let _guard = TempDirGuard::new(&dir);
    let ctx = ctx_with(PermissionPolicy::default(), dir);

    assert_eq!(
        read.execute(&ctx, json!({ "path": "db://x/y?head=2" }))
            .await
            .unwrap()["output"],
        "rows"
    );
    assert_eq!(
        db_owner.seen.lock().unwrap().as_slice(),
        &["db://x/y?head=2"]
    );

    let err = write
        .execute(&ctx, json!({ "path": "db://x/y", "content": "row" }))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("db:// is read-only"));

    assert_eq!(
        write
            .execute(&ctx, json!({ "path": "kv://bucket/key", "content": "row" }))
            .await
            .unwrap()["output"],
        "stored"
    );
    assert_eq!(
        kv_owner.seen.lock().unwrap().as_slice(),
        &["kv://bucket/key"]
    );

    // Unregistered schemes and plain paths pass through to the inner tools.
    for path in ["unknown://x/y", "plain.txt"] {
        assert_eq!(
            read.execute(&ctx, json!({ "path": path })).await.unwrap()["output"],
            "inner read"
        );
    }
    assert_eq!(
        write
            .execute(&ctx, json!({ "path": "plain.txt", "content": "x" }))
            .await
            .unwrap()["output"],
        "inner write"
    );
}

#[cfg(unix)]
#[test]
fn local_handles_refuse_symlinks_out_of_the_local_root() {
    let outside = tempdir("handle-symlink-outside");
    let _outside = TempDirGuard::new(&outside);
    std::fs::create_dir_all(outside.join("local")).unwrap();
    std::fs::write(outside.join("dummy.txt"), "outside\n").unwrap();
    std::fs::write(outside.join("local/dummy.txt"), "outside\n").unwrap();
    let dummy: HandleRef = "local://dummy.txt".parse().unwrap();

    // Leaf symlink inside a real `.hya/local`.
    let dir = tempdir("handle-symlink-leaf");
    let _guard = TempDirGuard::new(&dir);
    std::fs::create_dir_all(dir.join(".hya/local")).unwrap();
    std::os::unix::fs::symlink(outside.join("dummy.txt"), dir.join(".hya/local/link")).unwrap();
    assert!(matches!(
        HandleRouter::new(&dir).write_target(&"local://link".parse().unwrap()),
        Err(HandleError::MalformedPath(_))
    ));

    // `.hya/local` or `.hya` itself symlinked to an outside directory.
    for link in [".hya/local", ".hya"] {
        let dir = tempdir("handle-symlink-root");
        let _guard = TempDirGuard::new(&dir);
        std::fs::create_dir_all(dir.join(link).parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&outside, dir.join(link)).unwrap();
        let router = HandleRouter::new(&dir);
        assert!(
            matches!(router.resolve(&dummy), Err(HandleError::MalformedPath(_))),
            "resolve through {link}"
        );
        assert!(
            matches!(
                router.write_target(&dummy),
                Err(HandleError::MalformedPath(_))
            ),
            "write_target through {link}"
        );
    }
}
