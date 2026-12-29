//! Permission plane rule order, the five built-in modes, semantic identity,
//! `ExternalDirectory` grant scoping, and multi-root Project boundary
//! enforcement (ADR-0026).

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::future::BoxFuture;
use hya_backend::tool::{
    Action, AskRequest, Decision, GrantScope, Invocation, Mode, PermissionError,
    PermissionInterceptor, PermissionModel, PermissionPlane, PermissionPolicy, PermissionRuleSpec,
    PermissionToolCall, ProjectScope, RememberScope, Resource, Tool, ToolCtx, ToolError,
};
use hya_native_v3_wire::domain::SessionId;
use serde_json::{Value, json};
use tokio::sync::mpsc::UnboundedReceiver;

use crate::common::policy;
use crate::tool::common::{TempDirGuard, ctx_with, tempdir};

const DIR_A: &str = "/outside/a/*";
const DIR_B: &str = "/outside/b/*";

fn path(pattern: &str) -> Resource {
    Resource::Path(pattern.to_string())
}

fn project(id: &str) -> GrantScope {
    GrantScope::Project(id.to_string())
}

fn spec_policy(spec: PermissionRuleSpec) -> PermissionPolicy {
    PermissionPolicy::compile(spec).unwrap()
}

/// A session plane compiled the way the engine compiles one, so saved and
/// scoped grants on `base` take part in decisions.
fn session_snapshots_follow_the_plane_model_override() {
    for (policy, model, expected) in [
        (
            PermissionPolicy::default(),
            PermissionModel::Bypass,
            Mode::Allow,
        ),
        (
            PermissionPolicy::with_mode(PermissionModel::Bypass),
            PermissionModel::Default,
            Mode::Ask,
        ),
    ] {
        let (base, _asks) = PermissionPlane::new(policy);
        let plane = session_plane(
            &base.with_invocation_model(model),
            GrantScope::Session(SessionId::new()),
        );
        let inv = Invocation::command("bash", "printf x");
        assert_eq!(plane.evaluate_invocation(&inv).mode, expected, "{model:?}");
    }
}

fn session_plane(base: &PermissionPlane, scope: GrantScope) -> PermissionPlane {
    let view = base
        .for_session(SessionId::new())
        .with_grant_scope(scope)
        .with_permission_workdir(PathBuf::from("/work"))
        .compile_for_session(
            &[PathBuf::from("/work")],
            &[],
            |m| (0, m, None),
            |p| Some(p.to_path_buf()),
        );
    view().1
}

async fn assert_external(
    plane: &PermissionPlane,
    rx: &mut UnboundedReceiver<AskRequest>,
    pattern: &str,
    reply: Decision,
) -> Option<RememberScope> {
    let mut task = {
        let plane = plane.clone();
        let resource = path(pattern);
        tokio::spawn(async move { plane.assert(Action::ExternalDirectory, resource).await })
    };
    tokio::select! {
        res = &mut task => {
            res.expect("join").expect("allowed without ask");
            None
        }
        req = rx.recv() => {
            let req = req.expect("ask channel open");
            assert_eq!(req.action, Action::ExternalDirectory);
            let remember = req.remember.clone();
            req.reply.send(reply).expect("send reply");
            let _ = task.await.expect("join");
            Some(remember)
        }
    }
}

async fn deny_wins_over_allow_and_ask_lifecycle() {
    let rules = policy(&["Read(/**)"], &["Read(/etc/*)"]);
    assert_eq!(
        rules.evaluate_resource(&Action::Read, &path("/etc/passwd"), None),
        Mode::Deny
    );
    assert_eq!(
        rules.evaluate_resource(&Action::Read, &path("/tmp/a"), None),
        Mode::Allow
    );

    let (deny_plane, _rx) = PermissionPlane::new(policy(&[], &["Bash"]));
    assert!(
        deny_plane
            .assert(Action::Bash, Resource::Command("rm -rf /".into()))
            .await
            .is_err()
    );

    let (plane, mut rx) = PermissionPlane::new(PermissionPolicy::default());
    for (decision, expect_ok) in [
        (Some(Decision::AllowOnce), true),
        (Some(Decision::Reject { feedback: None }), false),
        (None, false),
    ] {
        let p = plane.clone();
        let h =
            tokio::spawn(
                async move { p.assert(Action::Bash, Resource::Command("ls".into())).await },
            );
        let req = rx.recv().await.unwrap();
        let is_unavailable = decision.is_none();
        match decision {
            Some(d) => req.reply.send(d).unwrap(),
            None => drop(req),
        }
        let outcome = h.await.unwrap();
        if expect_ok {
            assert!(outcome.is_ok());
        } else if is_unavailable {
            assert!(matches!(outcome, Err(PermissionError::Unavailable)));
        } else {
            assert!(outcome.is_err());
        }
    }
}

async fn each_builtin_mode_resolves_unmatched_actions() {
    for (model, bash) in [
        (PermissionModel::Default, Mode::Ask),
        (PermissionModel::AcceptEdits, Mode::Ask),
        (PermissionModel::Plan, Mode::Ask),
        (PermissionModel::DontAsk, Mode::Deny),
        (PermissionModel::Bypass, Mode::Allow),
    ] {
        let (plane, _rx) = PermissionPlane::new(PermissionPolicy::with_mode(model));
        assert_eq!(plane.invocation_model(), model);
        assert_eq!(
            plane
                .evaluate_invocation(&Invocation::command("bash", "make"))
                .mode,
            bash,
            "{model:?}"
        );
        assert_eq!(
            plane
                .evaluate_invocation(&Invocation::tool("read", Mode::Allow))
                .mode,
            Mode::Allow,
            "{model:?}"
        );
        let edit = plane
            .evaluate_invocation(&Invocation::tool("write", Mode::Ask))
            .mode;
        let expected_edit = match model {
            PermissionModel::AcceptEdits => Mode::Allow,
            _ => bash,
        };
        assert_eq!(edit, expected_edit, "{model:?}");
    }
}

/// Starting a subagent runs unasked in every mode; only a rule holds it back. `Tool(task)` and
/// `task` are what older rules and saved grants say.
async fn subagents_start_unasked_unless_a_rule_says_otherwise() {
    let agent = |id: &str| Resource::Agent(id.into());
    for model in [
        PermissionModel::Default,
        PermissionModel::AcceptEdits,
        PermissionModel::Plan,
        PermissionModel::DontAsk,
        PermissionModel::Bypass,
    ] {
        let policy = PermissionPolicy::with_mode(model);
        let mode = policy.evaluate_resource(&Action::Task, &agent("hya-task"), None);
        assert_eq!(mode, Mode::Allow, "{model:?}");
        let (plane, mut asks) = PermissionPlane::new(policy);
        let started = plane.assert(Action::Task, agent("hya-task")).await;
        assert!(started.is_ok(), "{model:?}: {started:?}");
        assert!(asks.try_recv().is_err(), "{model:?}");
    }

    let call = Invocation::tool("task", Mode::Allow);
    // The rule, then what it does to hya-task, to hya-scout and to the call of the tool.
    for (rule, task, scout, tool) in [
        ("Task", true, true, true),
        ("task", true, true, true),
        ("Tool(task)", true, true, true),
        ("Task(hya-task)", true, false, false),
        ("Task(hya-*)", true, true, false),
        ("Tool(other)", false, false, false),
    ] {
        for (tier, held) in [("deny", Mode::Deny), ("ask", Mode::Ask)] {
            let mut spec = PermissionRuleSpec::default();
            match tier {
                "deny" => spec.deny.push(rule.into()),
                _ => spec.ask.push(rule.into()),
            }
            let policy = spec_policy(spec);
            let want = |hit: bool| if hit { held } else { Mode::Allow };
            for (id, hit) in [("hya-task", task), ("hya-scout", scout)] {
                let mode = policy.evaluate_resource(&Action::Task, &agent(id), None);
                assert_eq!(mode, want(hit), "{tier} {rule}: {id}");
            }
            let mode = policy.evaluate_invocation(&call, None).mode;
            assert_eq!(mode, want(tool), "{tier} {rule}: the tool");
        }
    }

    // What "Always allow" saves for a subagent is a rule that matches it again.
    let saved = hya_backend::tool::format_rule_for_grant(Action::Task, "hya-scout");
    assert_eq!(saved, "Task(hya-scout)");
    let policy = spec_policy(PermissionRuleSpec {
        deny: vec![saved],
        ..Default::default()
    });
    let (plane, _asks) = PermissionPlane::new(policy);
    assert!(
        plane
            .assert(Action::Task, agent("hya-scout"))
            .await
            .is_err()
    );
    assert!(plane.assert(Action::Task, agent("hya-task")).await.is_ok());
}

async fn bypass_skips_prompts_and_honors_deny_unless_ignored() {
    for (ignore_deny, etc) in [(false, false), (true, true)] {
        let (plane, mut rx) = PermissionPlane::new(spec_policy(PermissionRuleSpec {
            default_mode: PermissionModel::Bypass,
            bypass_ignores_deny: ignore_deny,
            deny: vec!["Edit(/etc/*)".into()],
            ..Default::default()
        }));

        let auth_write = plane
            .authorize(&Invocation::tool("write", Mode::Ask))
            .await
            .unwrap();
        auth_write
            .assert(Action::Edit, path("foo.rs"))
            .await
            .unwrap();
        let etc_write = auth_write.assert(Action::Edit, path("/etc/passwd")).await;
        assert_eq!(etc_write.is_ok(), etc, "ignore_deny={ignore_deny}");

        let auth_bash = plane
            .authorize(&Invocation::command("bash", "echo hi"))
            .await
            .unwrap();
        auth_bash
            .assert(Action::Bash, Resource::Command("echo hi".into()))
            .await
            .unwrap();
        auth_bash
            .assert(Action::ExternalDirectory, path("/tmp/*"))
            .await
            .unwrap();

        let auth_mcp = plane
            .authorize(&Invocation::mcp("mcp__codegraph__explore"))
            .await
            .unwrap();
        auth_mcp
            .assert(
                Action::Mcp,
                Resource::Command("mcp__codegraph__explore".into()),
            )
            .await
            .unwrap();

        plane.assert(Action::Edit, path("x.rs")).await.unwrap();
        plane
            .assert(Action::Bash, Resource::Command("echo".into()))
            .await
            .unwrap();
        assert!(rx.try_recv().is_err(), "bypass must never prompt");
    }
}

struct StubInterceptor(Option<[u8; 32]>);

impl PermissionInterceptor for StubInterceptor {
    fn intercept<'a>(
        &'a self,
        _: Option<SessionId>,
        _: Option<&'a Arc<PermissionToolCall>>,
        _: Action,
        _: &'a Resource,
    ) -> BoxFuture<'a, Option<Decision>> {
        Box::pin(async move { None })
    }

    fn semantic_identity_v1(&self) -> Option<[u8; 32]> {
        self.0
    }
}

fn permission_semantic_identity_tracks_policy_and_interceptors() {
    let build = |model, read_pat: &str| {
        PermissionPlane::new(spec_policy(PermissionRuleSpec {
            allow: vec![format!("Read({read_pat})")],
            ask: vec!["Bash(git status)".into()],
            ..Default::default()
        }))
        .0
        .with_invocation_model(model)
    };

    let base = build(PermissionModel::Default, "/workspace/**");
    let id = base.semantic_identity_v1().expect("representable");
    assert_ne!(id, [0; 32]);
    assert_eq!(
        build(PermissionModel::Default, "/workspace/**").semantic_identity_v1(),
        Some(id)
    );
    assert_ne!(
        build(PermissionModel::Default, "/other/**").semantic_identity_v1(),
        Some(id)
    );
    assert_ne!(
        build(PermissionModel::Bypass, "/workspace/**").semantic_identity_v1(),
        Some(id)
    );

    assert_eq!(
        base.clone()
            .with_interceptor(Arc::new(StubInterceptor(None)))
            .semantic_identity_v1(),
        None
    );
    let id1 = base
        .clone()
        .with_interceptor(Arc::new(StubInterceptor(Some([1; 32]))))
        .semantic_identity_v1()
        .expect("identified");
    let id1_same = base
        .clone()
        .with_interceptor(Arc::new(StubInterceptor(Some([1; 32]))))
        .semantic_identity_v1();
    let id2 = base
        .with_interceptor(Arc::new(StubInterceptor(Some([2; 32]))))
        .semantic_identity_v1();
    assert_eq!(Some(id1), id1_same);
    assert_ne!(Some(id1), id2);
}

struct RecordingApprover {
    seen: Mutex<Vec<(Action, Resource)>>,
    decision: Decision,
}

impl PermissionInterceptor for RecordingApprover {
    fn intercept<'a>(
        &'a self,
        _session: Option<SessionId>,
        _: Option<&'a Arc<PermissionToolCall>>,
        action: Action,
        resource: &'a Resource,
    ) -> BoxFuture<'a, Option<Decision>> {
        Box::pin(async move {
            self.seen.lock().unwrap().push((action, resource.clone()));
            Some(self.decision.clone())
        })
    }
}

async fn asks_report_project_session_or_unscoped_remember_scope() {
    let (plane, mut rx) = PermissionPlane::new(PermissionPolicy::default());
    let a = plane
        .for_session(SessionId::new())
        .with_grant_scope(project("prj_a"));
    assert_eq!(
        assert_external(&a, &mut rx, DIR_A, Decision::AllowAlways).await,
        Some(RememberScope {
            pattern: DIR_A.to_string(),
            scope: Some(project("prj_a")),
            session_root: false,
        })
    );
    // The interaction plane persists `AllowAlways`; the plane itself asks again.
    assert!(
        assert_external(&a, &mut rx, DIR_A, Decision::AllowOnce)
            .await
            .is_some()
    );

    let temp_id = SessionId::new();
    let temp = plane.for_session(temp_id);
    assert_eq!(temp.grant_scope(), Some(GrantScope::Session(temp_id)));
    assert_eq!(
        assert_external(&temp, &mut rx, DIR_A, Decision::AllowAlways).await,
        Some(RememberScope {
            pattern: DIR_A.to_string(),
            scope: Some(GrantScope::Session(temp_id)),
            session_root: false,
        })
    );
    assert_eq!(
        assert_external(&plane, &mut rx, DIR_A, Decision::AllowAlways).await,
        Some(RememberScope {
            pattern: DIR_A.to_string(),
            scope: None,
            session_root: false,
        })
    );

    let task = {
        let a = a.clone();
        tokio::spawn(async move {
            a.assert(Action::WebFetch, Resource::Url("https://x".into()))
                .await
        })
    };
    let req = rx.recv().await.unwrap();
    assert_eq!(
        req.remember,
        RememberScope {
            pattern: "https://x".into(),
            scope: Some(project("prj_a")),
            session_root: false,
        }
    );
    req.reply.send(Decision::AllowOnce).unwrap();
    task.await.unwrap().unwrap();
}

async fn saved_and_scoped_external_directory_grants_match_exact_directories() {
    let (plane, mut rx) = PermissionPlane::new(PermissionPolicy::default());

    // A global saved `*` applies to every project until revoked.
    plane.grant_saved(Action::ExternalDirectory, "*").await;
    for (scope, dir) in [("prj_a", DIR_A), ("prj_b", DIR_B)] {
        let s = session_plane(&plane, project(scope));
        assert_eq!(
            assert_external(&s, &mut rx, dir, Decision::AllowOnce).await,
            None
        );
    }
    plane.revoke_saved(Action::ExternalDirectory, "*").await;
    let a = session_plane(&plane, project("prj_a"));
    assert!(
        assert_external(&a, &mut rx, DIR_A, Decision::AllowOnce)
            .await
            .is_some()
    );

    // Scoped grants apply to their project only.
    plane
        .grant_scoped(project("prj_a"), Action::ExternalDirectory, DIR_A)
        .await;
    let (a, b) = (
        session_plane(&plane, project("prj_a")),
        session_plane(&plane, project("prj_b")),
    );
    assert_eq!(
        assert_external(&a, &mut rx, DIR_A, Decision::AllowOnce).await,
        None
    );
    assert!(
        assert_external(&b, &mut rx, DIR_A, Decision::AllowOnce)
            .await
            .is_some()
    );
    // A directory grant never covers subdirectories or a literal `*` sibling.
    for other in ["/outside/a/nested/*", "/outside/*", "/outside/a*/*", DIR_B] {
        assert!(
            assert_external(&a, &mut rx, other, Decision::AllowOnce)
                .await
                .is_some(),
            "{other}"
        );
    }
    plane
        .revoke_scoped(&project("prj_a"), Action::ExternalDirectory, DIR_A)
        .await;
    let a = session_plane(&plane, project("prj_a"));
    assert!(
        assert_external(&a, &mut rx, DIR_A, Decision::AllowOnce)
            .await
            .is_some()
    );

    // Bare `<dir>` and `<dir>/*` rows grant only that directory.
    plane
        .grant_scoped(project("prj_a"), Action::ExternalDirectory, "/outside/bare")
        .await;
    plane
        .grant_saved(Action::ExternalDirectory, "/outside/legacy/*")
        .await;
    let a = session_plane(&plane, project("prj_a"));
    for (dir, asks) in [
        ("/outside/bare/*", false),
        ("/outside/legacy/*", false),
        ("/outside/bare/sub/*", true),
        ("/outside/legacy/sub/*", true),
    ] {
        assert_eq!(
            assert_external(&a, &mut rx, dir, Decision::AllowOnce)
                .await
                .is_some(),
            asks,
            "{dir}"
        );
    }
}

async fn external_directory_bypass_call_grant_and_approver() {
    let (plane, mut rx) = PermissionPlane::new(PermissionPolicy::default());

    let bypass = plane
        .with_invocation_model(PermissionModel::Bypass)
        .for_session(SessionId::new())
        .with_grant_scope(project("prj_a"));
    assert_eq!(
        assert_external(&bypass, &mut rx, DIR_A, Decision::AllowOnce).await,
        None
    );

    // A call grant for `read` does not satisfy ExternalDirectory.
    let auth = plane
        .for_session(SessionId::new())
        .with_grant_scope(project("prj_a"))
        .authorize(&Invocation::tool("read", Mode::Allow))
        .await
        .unwrap();
    assert!(
        assert_external(&auth, &mut rx, DIR_A, Decision::AllowOnce)
            .await
            .is_some()
    );

    // An approver interceptor answers instead of the user.
    let approver = Arc::new(RecordingApprover {
        seen: Mutex::default(),
        decision: Decision::AllowOnce,
    });
    plane
        .clone()
        .append_interceptor(approver.clone())
        .for_session(SessionId::new())
        .assert(Action::ExternalDirectory, path(DIR_A))
        .await
        .unwrap();
    assert_eq!(
        approver.seen.lock().unwrap().as_slice(),
        &[(Action::ExternalDirectory, path(DIR_A))]
    );
    assert!(rx.try_recv().is_err());
}

struct RootsLayout {
    one: PathBuf,
    two: PathBuf,
    outside: PathBuf,
    _guards: [TempDirGuard; 3],
}

fn roots_layout() -> RootsLayout {
    let (one, two, outside) = (tempdir("root1"), tempdir("root2"), tempdir("outside"));
    for dir in [&one, &two, &outside] {
        std::fs::write(dir.join("file.txt"), "alpha\nneedle\n").unwrap();
    }
    #[cfg(unix)]
    std::os::unix::fs::symlink(&outside, one.join("escape")).unwrap();
    RootsLayout {
        _guards: [
            TempDirGuard::new(&one),
            TempDirGuard::new(&two),
            TempDirGuard::new(&outside),
        ],
        one,
        two,
        outside,
    }
}

/// How an in-test file tool names the `ExternalDirectory` it asks for.
#[derive(Clone, Copy, Debug)]
enum Target {
    /// A file: the directory it lives in (`read`, `write`, `edit`).
    File,
    /// A directory searched kind-blind: its parent (`glob`, `grep`).
    Search,
    /// A directory listed: the directory itself (`ls`, `find`).
    Directory,
}

/// Authorizes its `path` through [`ProjectScope`], as the file tools do.
struct ScopedTool(Target);

impl Tool for ScopedTool {
    crate::doubles::object_tool!("scoped", "scoped");
    fn execute<'a>(
        &'a self,
        ctx: &'a ToolCtx,
        input: Value,
    ) -> BoxFuture<'a, Result<Value, ToolError>> {
        Box::pin(async move {
            let path = PathBuf::from(input["path"].as_str().unwrap());
            let target = self.0;
            ProjectScope::for_ctx(ctx)
                .authorize(&ctx.permission, &path, |scope| match target {
                    Target::File | Target::Search => scope.outside_dir_pattern(&path),
                    Target::Directory => scope.outside_directory_pattern(&path),
                })
                .await?;
            Ok(json!({ "ok": true }))
        })
    }
}

async fn run_in_roots(
    layout: &RootsLayout,
    target: Target,
    path: &Path,
    model: Option<PermissionModel>,
) -> (Result<Value, ToolError>, Vec<(Action, String)>) {
    let (permission, mut rx) = PermissionPlane::new(PermissionPolicy::default());
    let permission = match model {
        Some(m) => permission.with_invocation_model(m),
        None => permission,
    };
    let asks: Arc<Mutex<Vec<(Action, String)>>> = Arc::default();
    let recorder = Arc::clone(&asks);
    let drain = tokio::spawn(async move {
        while let Some(ask) = rx.recv().await {
            let resource = match &ask.resource {
                Resource::Path(p) => p.clone(),
                other => format!("{other:?}"),
            };
            recorder.lock().unwrap().push((ask.action, resource));
            let _ = ask.reply.send(Decision::Reject { feedback: None });
        }
    });
    let mut ctx = ctx_with(PermissionPolicy::default(), layout.one.clone());
    ctx.permission = permission;
    ctx.roots = vec![layout.one.clone(), layout.two.clone()];
    let input = json!({ "path": path.to_string_lossy() });
    let result = tokio::time::timeout(
        Duration::from_secs(10),
        ScopedTool(target).execute(&ctx, input),
    )
    .await
    .expect("tool call timed out");
    drop(ctx);
    drain.abort();
    let recorded = asks.lock().unwrap().clone();
    (result, recorded)
}

#[tokio::test]
async fn project_roots_enforce_second_root_outside_symlink_and_bypass() {
    let layout = roots_layout();
    let outside_dir = format!("{}/*", layout.outside.to_string_lossy());
    let outside_parent = format!("{}/*", layout.outside.parent().unwrap().to_string_lossy());
    for (target, path_in, expected) in [
        (Target::File, Path::new("file.txt"), &outside_dir),
        (Target::Search, Path::new(""), &outside_parent),
        (Target::Directory, Path::new(""), &outside_dir),
    ] {
        let at = |root: &Path| root.join(path_in);
        let external = |asks: &[(Action, String)]| -> Vec<String> {
            asks.iter()
                .filter(|(a, _)| *a == Action::ExternalDirectory)
                .map(|(_, r)| r.clone())
                .collect()
        };

        // A second root runs without an ExternalDirectory ask.
        let (ok, asks) = run_in_roots(&layout, target, &at(&layout.two), None).await;
        assert!(ok.is_ok(), "{target:?}: {ok:?}");
        assert!(asks.is_empty(), "{target:?}");

        // Outside every root asks for the canonical ExternalDirectory.
        let (denied, asks) = run_in_roots(&layout, target, &at(&layout.outside), None).await;
        assert_eq!(external(&asks), vec![expected.clone()], "{target:?}");
        assert!(
            matches!(denied, Err(ToolError::Permission(_))),
            "{target:?}"
        );

        // A symlink escape asks for the canonical outside directory.
        #[cfg(unix)]
        {
            let (escaped, asks) =
                run_in_roots(&layout, target, &at(&layout.one.join("escape")), None).await;
            assert_eq!(external(&asks), vec![expected.clone()], "{target:?}");
            assert!(
                matches!(escaped, Err(ToolError::Permission(_))),
                "{target:?}"
            );
        }

        // Bypass runs outside without asking.
        let (bypass, asks) = run_in_roots(
            &layout,
            target,
            &at(&layout.outside),
            Some(PermissionModel::Bypass),
        )
        .await;
        assert!(bypass.is_ok(), "{target:?} bypass: {bypass:?}");
        assert!(asks.is_empty(), "{target:?} bypass");
    }
}

fn job_input_is_gated_like_a_shell_command() {
    use hya_builtins::tools as kt;
    let registry = hya_backend::tool::ToolRegistry::default();
    kt::register_standard_tool(&registry, kt::job_tool());
    let job = registry.resolve("job").unwrap();
    let (plane, _rx) = PermissionPlane::new(PermissionPolicy::with_mode(PermissionModel::Default));
    let input = job
        .invocation(&json!({"op": "input", "ids": ["j1"], "text": "rm -rf x\n"}))
        .unwrap();
    assert_eq!(plane.evaluate_invocation(&input).mode, Mode::Ask);
    let (bypass, _rx) = PermissionPlane::new(PermissionPolicy::with_mode(PermissionModel::Bypass));
    assert_eq!(bypass.evaluate_invocation(&input).mode, Mode::Allow);
    for op in ["list", "wait", "stop"] {
        let inv = job.invocation(&json!({"op": op})).unwrap();
        assert_eq!(plane.evaluate_invocation(&inv).mode, Mode::Allow, "{op}");
    }
    assert!(
        job.invocation(&json!({"op": "input", "ids": ["j1"]}))
            .is_err()
    );
    let eff = job.call_effects(&json!({"op": "input"}), Path::new("/work"));
    assert_eq!(
        eff,
        hya_backend::tool::effects::ToolCallEffects::new(
            hya_backend::tool::effects::EffectClass::ProcessExec,
            hya_backend::tool::effects::Exclusivity::Exclusive
        )
    );
}

/// Bash reads `${...}` as one word, so a `#` in it starts no comment and the
/// commands after it still run (`bash -c 'echo ${x:- #}; echo hidden'`).
#[test]
fn hash_inside_parameter_expansion_is_not_a_comment() {
    let rules = policy(&["Bash(git diff *)"], &["Bash(echo hidden*)"]);
    let allow_only = policy(&["Bash(git diff *)"], &[]);
    let eval = |p: &PermissionPolicy, c: &str| {
        p.evaluate_resource(&Action::Bash, &Resource::Command(c.into()), None)
    };
    for cmd in [
        "git diff; echo hidden",
        "git diff ${x:- #}; echo hidden",
        "git diff ${x:-a #}\necho hidden",
        "git diff ${x:-${y:- #}}; echo hidden",
        "git diff $(echo ${x:- #}); echo hidden",
    ] {
        assert_eq!(eval(&rules, cmd), Mode::Deny, "{cmd}");
        assert_ne!(eval(&allow_only, cmd), Mode::Allow, "{cmd}");
    }
    // A command substitution inside `${...}` still runs.
    assert_ne!(
        eval(&allow_only, "git diff ${x:-$(echo hidden)}"),
        Mode::Allow
    );
    // An unquoted comment fails closed: only an exact or regex rule allows it.
    assert_ne!(eval(&allow_only, "git diff # note"), Mode::Allow);

    use hya_builtins::tools as kt;
    let registry = hya_backend::tool::ToolRegistry::default();
    kt::register_standard_tool(&registry, kt::job_tool());
    let input = registry
        .resolve("job")
        .unwrap()
        .invocation(
            &json!({"op": "input", "ids": ["j1"], "text": "git diff ${x:- #}; echo hidden\n"}),
        )
        .unwrap();
    let (plane, _rx) = PermissionPlane::new(rules);
    assert_eq!(plane.evaluate_invocation(&input).mode, Mode::Deny);
}

#[test]
fn brace_command_substitution_requires_explicit_allow_and_keeps_deny() {
    let rules = policy(&["Bash(git diff *)"], &["Bash(echo hidden*)"]);
    let allow_only = policy(&["Bash(git diff *)"], &[]);
    for cmd in [
        "git diff ${ echo hidden; }",
        "git diff ${| echo hidden; }",
        "git diff ${\techo hidden; }",
        "git diff ${\necho hidden\n}",
        r#"git diff "${ echo hidden; }""#,
        "git diff ${x:-${| echo hidden; }}",
        "git diff $(echo ${| printf '}'; echo hidden; })",
        r#"git diff "${ printf }; echo hidden; }""#,
        "git diff ${ printf {; }; echo hidden",
        "git diff ${| echo visible; }; echo hidden",
    ] {
        let resource = Resource::Command(cmd.into());
        assert_eq!(
            rules.evaluate_resource(&Action::Bash, &resource, None),
            Mode::Deny,
            "{cmd:?}"
        );
        assert_eq!(
            allow_only.evaluate_resource(&Action::Bash, &resource, None),
            Mode::Ask,
            "{cmd:?}"
        );
    }
    // Quoted literal text is a plain word.
    assert_eq!(
        rules.evaluate_resource(
            &Action::Bash,
            &Resource::Command("git diff '${ echo hidden; }'".into()),
            None
        ),
        Mode::Allow
    );
    let bypass = spec_policy(PermissionRuleSpec {
        default_mode: PermissionModel::Bypass,
        deny: vec!["Bash(rm -rf *)".into()],
        ..Default::default()
    });
    for cmd in ["git diff ${x:-'a|b'}", r#"git diff "${x:-a}""#] {
        let resource = Resource::Command(cmd.into());
        assert_eq!(
            rules.evaluate_resource(&Action::Bash, &resource, None),
            Mode::Ask,
            "{cmd:?}"
        );
        assert_eq!(
            bypass.evaluate_resource(&Action::Bash, &resource, None),
            Mode::Allow,
            "{cmd:?}"
        );
    }
}

/// Bash expands a parameter word as text, so a separator in it runs nothing,
/// but a substitution in it runs.
#[test]
fn parameter_words_are_text_but_their_substitutions_run() {
    let rules = policy(&["Bash(git diff *)"], &["Bash(echo hidden*)"]);
    for (cmd, expected) in [
        ("git diff ${x:-a|b}", Mode::Ask),
        ("git diff ${x:- #; echo hidden; }", Mode::Ask),
        ("X=${x:-a echo hidden }", Mode::Ask),
        (r#"git diff "${x:-$(echo hidden)}""#, Mode::Deny),
        ("git diff ${x:-`echo hidden`}", Mode::Deny),
    ] {
        assert_eq!(
            rules.evaluate_resource(&Action::Bash, &Resource::Command(cmd.into()), None),
            expected,
            "{cmd:?}"
        );
    }
}

#[test]
fn env_prefix_with_parameter_expansion_keeps_deny() {
    let rules = policy(&["Bash(git diff *)"], &["Bash(echo hidden*)"]);
    for cmd in [
        "X=1 echo hidden",
        "X=${x:-a} echo hidden",
        "X=${x:- #} echo hidden",
        "git diff; X=${x:- #} echo hidden",
        "X=${x:-${y:- #}} Y+=${z:- b} echo hidden",
    ] {
        let resource = Resource::Command(cmd.into());
        assert_eq!(
            rules.evaluate_resource(&Action::Bash, &resource, None),
            Mode::Deny,
            "{cmd:?}"
        );
    }
}

/// Parameter words nest up to 16 parses; deeper input is unanalyzable.
#[test]
fn deeply_nested_parameter_expansion_keeps_deny() {
    let rules = policy(&["Bash(git diff *)"], &["Bash(echo hidden*)"]);
    let bypass = PermissionPolicy::with_mode(PermissionModel::Bypass);
    for (depth, analyzable) in [(8, true), (16, true), (17, false), (64, false)] {
        let expansion = format!("{}x{}", "${x:-".repeat(depth), "}".repeat(depth));
        let eval = |p: &PermissionPolicy, suffix: &str| {
            let resource = Resource::Command(format!("git diff {expansion}{suffix}"));
            p.evaluate_resource(&Action::Bash, &resource, None)
        };
        assert_eq!(eval(&rules, "; echo hidden"), Mode::Deny, "{depth}");
        let plain = if analyzable { Mode::Ask } else { Mode::Deny };
        assert_eq!(eval(&rules, ""), plain, "{depth}");
        assert_eq!(eval(&bypass, ""), Mode::Allow, "{depth}");
    }
}

#[test]
fn shell_expansion_ambiguity_keeps_deny() {
    let mut failures = Vec::new();
    let alternating = |n| format!("{}x{}", "${x:-$(echo ".repeat(n), ")}".repeat(n));
    let cases = [
        ("F1", "git diff $${x; hidden; echo }".into()),
        ("F1", "git diff || git diff $[ ${x ]; hidden; echo }".into()),
        ("F1", "X=$${a hidden }".into()),
        ("F2", r##"git diff "${x:-'"'}"; hidden #'"##.into()),
        ("F2", r##"git diff "${x:-" #"}"; hidden"##.into()),
        ("F3", "git diff ${HOME:-${ #}}; hidden".into()),
        ("F3", "git diff || git diff ${ #}; hidden".into()),
        ("F3", r#"git diff "${HOME:-${ a}}"; hidden; : "x""#.into()),
        ("F4", r#"git diff "${ { echo a; } }"; hidden; : "x""#.into()),
        (
            "F4",
            r#"git diff "${ if true; then echo a; fi }"; hidden; : "x""#.into(),
        ),
        (
            "F4",
            r#"git diff "${ case x in a) ;; }) : ;; esac; hidden; }""#.into(),
        ),
        ("F5", format!("git diff {}; hidden", alternating(31))),
        ("F5", format!("git diff {}; hidden", alternating(32))),
        ("F5", format!("X={} hidden", alternating(16))),
        ("F5", format!("X={} hidden", alternating(17))),
    ];
    for default_mode in [PermissionModel::Default, PermissionModel::Bypass] {
        let rules = PermissionPolicy::compile(PermissionRuleSpec {
            default_mode,
            allow: if default_mode == PermissionModel::Default {
                vec!["Bash(git diff *)".into()]
            } else {
                vec![]
            },
            deny: vec!["Bash(hidden*)".into()],
            ..Default::default()
        })
        .unwrap();
        for (index, (finding, cmd)) in cases.iter().enumerate() {
            let mode = rules.evaluate_resource(&Action::Bash, &Resource::Command(cmd.into()), None);
            println!("{finding} case {} {default_mode:?}: {mode:?}", index + 1);
            if mode != Mode::Deny {
                failures.push(format!(
                    "{finding} case {} {default_mode:?}: {mode:?}",
                    index + 1
                ));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn unanalyzable_shell_resolves_approval_by_mode() {
    let alternating = |n| format!("git diff {}x{}", "${x:-$(echo ".repeat(n), ")}".repeat(n));
    for (default_mode, unresolved) in [
        (PermissionModel::Default, Mode::Ask),
        (PermissionModel::AcceptEdits, Mode::Ask),
        (PermissionModel::Plan, Mode::Ask),
        (PermissionModel::DontAsk, Mode::Deny),
        (PermissionModel::Bypass, Mode::Allow),
    ] {
        for (cmd, unanalyzable) in [
            ("git diff ${ echo a; }".to_owned(), true),
            (r#"git diff "${x:-unclosed""#.to_owned(), true),
            (alternating(8), false),
            (alternating(9), true),
        ] {
            let resource = Resource::Command(cmd.clone());
            for (denies, asks, expected) in [
                (
                    vec!["Read(*)"],
                    vec![],
                    if unanalyzable {
                        unresolved
                    } else {
                        Mode::Allow
                    },
                ),
                (
                    vec!["Read(*)"],
                    vec!["Bash(other*)"],
                    if unanalyzable {
                        unresolved
                    } else {
                        Mode::Allow
                    },
                ),
                (
                    vec!["Bash(other*)"],
                    vec!["Bash(other*)"],
                    if unanalyzable {
                        Mode::Deny
                    } else {
                        Mode::Allow
                    },
                ),
            ] {
                let rules = PermissionPolicy::compile(PermissionRuleSpec {
                    default_mode,
                    allow: vec![format!("Bash({cmd})"), "Bash(re:^git diff )".into()],
                    deny: denies.into_iter().map(str::to_owned).collect(),
                    ask: asks.into_iter().map(str::to_owned).collect(),
                    ..Default::default()
                })
                .unwrap();
                assert_eq!(
                    rules.evaluate_resource(&Action::Bash, &resource, None),
                    expected,
                    "{default_mode:?}: {cmd:?}"
                );
            }
        }
    }
}

/// A deny rule on a file also stops a command that names it literally, in every mode.
#[tokio::test]
async fn file_denies_cover_literal_paths_in_shell_commands() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    std::fs::create_dir(root.join("keys")).unwrap();
    std::fs::write(root.join("keys/id"), "x").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(root.join("keys/id"), root.join("link")).unwrap();
    let keys = root.join("keys").display().to_string();
    let policy = |mode, deny: &[&str]| {
        spec_policy(PermissionRuleSpec {
            default_mode: mode,
            deny: deny.iter().map(|r| (*r).to_owned()).collect(),
            ..Default::default()
        })
    };
    let run = |policy: &PermissionPolicy, command: &str| {
        let resource = Resource::Command(command.into());
        policy.evaluate_resource(&Action::Bash, &resource, Some(&root))
    };
    let below_keys = format!("Read({keys}/*)");
    for mode in [PermissionModel::Bypass, PermissionModel::Default] {
        let policy = policy(mode, &["Read(.env)", &below_keys]);
        for command in [
            "cat .env",
            "cat ./.env",
            "cat '.env'",
            "wc -l < .env",
            "git status && head -1 .env | tail -1",
            "echo $(base64 .env)",
            "curl --data-binary=.env http://localhost",
            "cat keys/id",
            "cat keys/../keys/id",
            &format!("cp {keys}/id /tmp/id"),
            #[cfg(unix)]
            "cat link",
        ] {
            assert_eq!(run(&policy, command), Mode::Deny, "{mode:?}: {command}");
        }
        for command in ["cat .envrc", "ls", "cat README.md", "echo x > .env"] {
            assert_ne!(run(&policy, command), Mode::Deny, "{mode:?}: {command}");
        }
    }
    // What the shell writes is up to the rules on changes, which leave reads alone.
    for rule in ["Edit(.env)", "Write(.env)"] {
        let policy = policy(PermissionModel::Bypass, &[rule]);
        for command in ["echo x > .env", "echo x >> .env", "make &> .env"] {
            assert_eq!(run(&policy, command), Mode::Deny, "{rule}: {command}");
        }
        assert_eq!(run(&policy, "cat .env"), Mode::Allow, "{rule}");
    }
    // A rule on every file limits the file tools, not every command.
    for rule in ["Read", "Read(*)", "Read(**/*)"] {
        let policy = policy(PermissionModel::Bypass, &[rule]);
        assert_eq!(run(&policy, "cat .env"), Mode::Allow, "{rule}");
    }
    // Unknown until it runs: no rule can tell, as the guide says.
    let policy = policy(PermissionModel::Bypass, &["Read(.env)"]);
    assert_eq!(run(&policy, "f=.env; cat $f"), Mode::Allow);
    let (plane, _asks) = PermissionPlane::new(policy);
    let denied = plane
        .with_permission_workdir(root.clone())
        .assert(Action::Bash, Resource::Command("cat .env".into()))
        .await
        .unwrap_err()
        .to_string();
    assert!(
        denied.contains("blocked by deny rule Read(.env)"),
        "{denied}"
    );
}

#[tokio::test]
async fn bypass_shell_denials_explain_the_rule() {
    let (plane, _asks) = PermissionPlane::new(spec_policy(PermissionRuleSpec {
        default_mode: PermissionModel::Bypass,
        deny: vec!["Bash(git push *)".into(), "Bash(rm -rf *)".into()],
        ..Default::default()
    }));
    for (cmd, selector, analysis_failed) in [
        ("rm -rf build", "Bash(rm -rf *)", false),
        ("rm -rf /tmp/x | time cat", "Bash(rm -rf *)", false),
        ("time --help", "Bash(git push *)", true),
        ("echo a | time cat", "Bash(git push *)", true),
        ("case x in a) echo hi; fi", "Bash(git push *)", true),
        ("echo 'it's'", "Bash(git push *)", true),
    ] {
        let error = plane
            .assert(Action::Bash, Resource::Command(cmd.into()))
            .await
            .unwrap_err();
        let message = error.to_string();
        assert!(
            message.contains(&format!("blocked by deny rule {selector}")),
            "{message}"
        );
        assert_eq!(
            message.contains("static shell analysis failed"),
            analysis_failed,
            "{message}"
        );
    }
}

#[test]
fn bypass_allows_unanalyzable_bash_without_an_active_bash_deny() {
    for (deny, bypass_ignores_deny) in [
        (vec![], false),
        (vec!["Read(.env)".into()], false),
        (vec!["Bash(rm -rf *)".into()], true),
    ] {
        let policy = spec_policy(PermissionRuleSpec {
            default_mode: PermissionModel::Bypass,
            deny,
            bypass_ignores_deny,
            ..Default::default()
        });
        for cmd in [
            "time --help",
            "echo a | time cat",
            "case x in a) echo hi; fi",
            "echo 'it's'",
        ] {
            let invocation = Invocation::command("bash", cmd);
            assert_eq!(
                policy.evaluate_invocation(&invocation, None).mode,
                Mode::Allow,
                "{cmd}"
            );
        }
    }
}

#[test]
fn bash_scanner_rejects_hidden_commands() {
    let cases: &[(&str, &[&str])] = &[
        (
            "F1",
            &[
                r#"git diff "${x:-'$(hidden)'}""#,
                "git diff \"${x:-'`hidden`'}\"",
                r#"git diff ${x:-"${y:-'$(hidden)'}"}"#,
                r#"git diff "${0:'$(hidden)'}""#,
                "git diff ${a['$(hidden)']}",
                "git diff ${0:'$(hidden)'}",
            ],
        ),
        (
            "F2",
            &[
                r#"git diff "${x:-"$"$$(hidden)}""#,
                "git diff ${x:-$\\\n$$(hidden)}",
                "git diff \"$\\\n$$(hidden)\"",
                "git diff `echo \"\\\\$$(hidden)\"`",
            ],
        ),
        (
            "F3",
            &[
                "git diff ${x:-$\\\n(hidden)}",
                "git diff \"${x:-$\\\n(hidden)}\"",
                "git diff ${x:-<\\\n(hidden)}",
                "git diff $\\\n{x:- #}; hidden",
                "git diff ${\\\n (hidden)}",
                "git diff ${\\\n hidden; }",
            ],
        ),
        (
            "F4",
            &[
                "git diff ${a[$'$(hidden)']}",
                r#"git diff "${x-$'\44(hidden)'}""#,
                r#"git diff "${x:-"$"(hidden)}""#,
            ],
        ),
        (
            "F6",
            &[
                "git diff ${x-(#$(hidden))}",
                "git diff ${x-(#$(hidden)\n)}",
                "git diff \"${x-(#$(hidden)\n)}\"",
                "A=${x-(#`hidden`\n)} git diff",
            ],
        ),
        (
            "F7",
            &[
                "git diff `: ${x-\\$(hidden)}`",
                "git diff \"`: ${x-\\$(hidden)}`\"",
                "git diff `: \\\\$${x:- #}; hidden`",
                "git diff `if (: \\$${x ) then (hidden }) fi`",
            ],
        ),
        (
            "F8",
            &[
                "git diff ${x:-$(case a in a) (hidden) esac)}",
                "X=${x:-$(case a in a) (hidden) esac)}",
            ],
        ),
        (
            "F9",
            &[
                "{#; hidden\n}",
                "((#)); hidden\n))",
                "(:)#'\nhidden",
                "git diff $((1 #$(hidden)\n))",
            ],
        ),
        (
            "apostrophes in parameter words",
            &[
                "git diff ${x:-'${'}; hidden; : '}}'}",
                r#"git diff "${x#'${'}"; hidden; : "'}}""#,
                r#"git diff "${x/'${'}"; hidden; : "'}}""#,
                r#"git diff "${x#'"'}"; hidden; : "'}""#,
                r#"git diff "${x/'"'}"; hidden; : "'}""#,
                r#"git diff "${x%'"'}"; hidden; : "'}""#,
                r#"git diff "${x:-'"'}"; hidden; : "'}""#,
                r#"git diff "${x:-'}'}"; hidden; : "'""#,
                r#"git diff "${x:-$'}'}"; hidden; : "'""#,
            ],
        ),
        (
            "substitutions past an apostrophe",
            &[
                "git diff ${x:-'$('}; hidden; : ')'}",
                "git diff ${x:-'`'}; hidden; : '`'}",
                "git diff ${x:-'<('}; hidden; : ')'}",
                "git diff ${a['$(hidden ')' )']}",
            ],
        ),
        (
            "compound commands",
            &[
                "f() { hidden; }; f",
                "function f { hidden; }; f",
                "function f() { hidden; }; f",
                "git diff \"$(f() { hidden; }; f)\"",
                "time case a in a) hidden;; esac",
                "time -p case a in a) hidden;; esac",
                "git diff; [[ a =~ (#) ]]; hidden\n)",
                "[[ $(hidden) == a ]]",
                "[[ a == a # ]]; true\n]]; hidden",
                "[[ (a == a)# ]]; true\n]]; hidden",
            ],
        ),
        (
            "reserved words",
            &[
                "if hidden; then :; fi",
                "if true; then hidden; fi",
                "while true; do hidden; done",
                "! hidden",
                "time hidden",
            ],
        ),
        (
            "comments that look like function headers",
            &[
                "#f() '\nhidden\n#'",
                "git diff; #f() \\\nhidden",
                "#f() <<E\nhidden\nE",
                "function #c\nhidden",
            ],
        ),
        (
            "conditional regex and extglob groups",
            &[
                "[[ a =~ ( #) ]]; hidden\n[[ x ]]",
                "[[ a == @( #) ]]; hidden\n[[ x ]]",
                "[[ a =~ (]] #) ]]; hidden",
                "[[ a =~ (]] <<:) ]]\nhidden\n:",
                "git diff\n[[ a =~ ( #) ]]\nhidden\n[[ x ]]",
                "[[ a == !(]] #) ]]; hidden",
                "[[ a =~ [(] ]]; hidden",
                "[[ a == !(a|@( #)) ]]; hidden",
                "[[ a =~ (a)# ]]; hidden",
            ],
        ),
        (
            "conditional operator positions",
            &[
                "[[ !(a == a # ) ]] '\n) ]]; hidden\n#'",
                "[[ !(a == a # ) ]] <<E\n) ]]; hidden\nE",
                "[[ (!(b == b # ) ]] '\n)) ]]; hidden\n#'",
                "[[ ! !(a == a # ) ]] '\n) ]]; hidden\n#'",
                "[[ a =~ (a)&&!(b == b # ) ]] '\n) ]]; hidden\n#'",
                "[[ a == !(x)||!(b == b # ) ]] '\n) ]]; hidden\n#'",
                "[[ a < b && !(c == c # ) ]] '\n) ]]; hidden\n#'",
                "[[ =~ =~ ( #) ]]; hidden\n[[ x ]]",
                "[[ ( =~ =~ ( #) ) ]]; hidden\n[[ x ]]",
                "[[ x =~ a || =~ =~ ( #) ]]; hidden\n[[ x ]]",
                "[[ -z =~ && a =~ ( #) ]]; hidden",
                "[[ \"-z\" =~ ( #) ]]; hidden",
                "shopt -s extglob\n[[ -n @( #) ]]; hidden\n[[ x ]]",
                "shopt -s extglob\n[[ @( #) == a ]]; hidden\n[[ x ]]",
            ],
        ),
        (
            "heredoc parameter words",
            &[
                "cat <<E\n${x:-'${ hidden; }'}\nE",
                "git diff <<E\n${x:-'${| hidden; }'}\nE",
                "git diff <<E\n${x:-<(}'$(hidden)')}\nE",
            ],
        ),
        (
            "process substitution text in nested quotes",
            &[
                r#"git diff ${x:-"<("}; hidden; echo ")""#,
                r#"git diff ${x:-">("}; hidden; echo ")""#,
                r#"git diff ${x#"<("}; hidden; echo ")""#,
                r#"git diff ${x#">("}; hidden; echo ")""#,
                "git diff ${x:-\"<(\"}\nhidden\necho \")\"",
                r#"git diff "${x:-<(hidden)}""#,
            ],
        ),
        (
            "command prefixes",
            &[
                "f() if hidden; then :; fi; f",
                "f() while hidden; do break; done; f",
                "time -- hidden",
                "time -p -- hidden",
                "time -- case a in a) hidden;; esac",
                "coproc { hidden; }; wait",
                "coproc myjob { hidden; }; wait",
                "coproc hidden; wait",
            ],
        ),
        (
            "process substitution in quoted ANSI-C strings",
            &[
                "git diff \"${x:?$'<(hidden)'}\"",
                "git diff \"${x:?$'>(hidden)'}\"",
                "git diff \"${HOME#${y:-$'<(hidden)'}}\"",
                "cat <<E\n${HOME#${y:-$'<(hidden)'}}\nE",
            ],
        ),
        (
            "substitutions in conditional groups",
            &[
                "[[ a =~ (<(hidden)) ]]",
                "[[ a == @(<(hidden)) ]]",
                "[[ a =~ (x|>(hidden)) ]]",
                "git diff; [[ a == !(>(hidden)) ]]",
                "[[ a =~ (<\\\n(hidden)) ]]",
                "[[ a =~ (${x:-)} ]]; hidden #) ]]",
                "[[ a == @(${x:-)} ]]; hidden #) ]]",
                "[[ a =~ ($(: #)\n) ]]; hidden #) ]]",
                "[[ a != *($(a[) ]]\nhidden\n) ]]",
                "[[ a =~ (${x:-(}) ]] <<E\n) ]]; hidden\nE",
            ],
        ),
        (
            "backticks in quoted parameter words",
            &[
                "cat <<E\n${x:-`\\\"|hidden`}\nE",
                "git diff <<E\n${x:-`\\\"; hidden`}\nE",
                "echo \"${x:-`\\\"|hidden`}\"",
                "echo \"${x:-\"`: \\;hidden`\"}\"",
                "echo \"${x:-\"`echo a\\|hidden`\"}\"",
                "cat <<E\n${x:-\"`: \\;hidden`\"}\nE",
            ],
        ),
        (
            "here-document bodies read inside conditionals",
            &[
                "cat <<E; [[ a == a\nE\n]]\nhidden\nE",
                "git diff <<E; [[ -n a\nE\n]]\nhidden\nE",
                "echo $(cat <<E; [[ a == a\nE\n]]\nhidden\nE\n)",
            ],
        ),
        (
            "comments after function headers",
            &[
                "f()#<<:\n(:)\nhidden\n:",
                "f()#'\n(:)\nhidden #'",
                "function f()#<<:\n(:)\nhidden\n:",
                "echo $(f()#<<:\n(:)\nhidden\n:\n)",
            ],
        ),
        (
            "quoted or expanded coproc names",
            &[
                "coproc \"N\" { hidden; }",
                "coproc 'n' if hidden; then :; fi; wait",
                "coproc n${x} { hidden; }; wait",
                "coproc \\n { hidden; }; wait",
                "coproc n$(hidden) { :; }; wait",
            ],
        ),
        (
            "array subscripts in assignment positions",
            &[
                "a[ #]; hidden",
                "git diff \"$(a[)]; hidden)\"",
                "a[b[ #]]; hidden",
                "FOO=1 a[ #]; hidden",
                "a[0]=1 b[ #]; hidden",
                "A=(x) b[ #]; hidden",
                "time a[ #]; hidden",
            ],
        ),
        (
            "subscript and extglob words that look like function headers",
            &[
                "a[()#]; hidden",
                "git diff;a[()#]|hidden",
                "(a[()#]; hidden\n)",
                "coproc a[ ()#]; hidden",
                "shopt -s extglob\n@()#x; hidden",
            ],
        ),
        (
            "here-document pattern words",
            &[
                "git diff <<E\n${HOME#$\"\\\"<(hidden)\"}\nE",
                "git diff <<E\n${HOME#${y:-\"\"$$'(hidden)'}}\nE",
                "git diff <<E\n${HOME#\"\\\"<(hidden)\"}\nE",
                "git diff <<E\n${HOME#${y:-$$'(hidden)'}}\nE",
                "git diff <<E\n${HOME%%\"\\\"<(hidden)\"}\nE",
            ],
        ),
        (
            "line breaks in groups while a here-document is pending",
            &[
                "cat <<E; { :\nE\n}\nhidden\nE",
                "cat <<E; ( :\nE\n)\nhidden\nE",
                "git diff <<E; f() { :\nE\n}\nhidden\nE",
                "cat <<E; { [[ -n x\nE\n]]; }\nhidden\nE",
                "cat <<E; { ( :\nE\n) }\nhidden\nE",
            ],
        ),
        (
            "`#` after a compound assignment or extglob group",
            &[
                "A=(x)#; hidden",
                "a+=(:)#; hidden",
                "a=1 B=(x)#; hidden",
                "shopt -s extglob\ngit diff @(a)#x; hidden",
            ],
        ),
        (
            "`time` after a pipe or coproc",
            &[
                ": | time [[ x | hidden ]]",
                "git diff | time [[ x & hidden ]]",
                ": |& time [[ x ;hidden ]]",
                ": |\ntime [[ x | hidden ]]",
                "coproc time -p [[ x | hidden ]]",
                "echo $(: | time [[ x | hidden ]])",
                "! time hidden",
                "time -- hidden",
                "time -p -- case a in a) hidden;; esac",
            ],
        ),
        (
            "here-document delimiter prefixes in substitutions",
            &[
                "echo $(cat <<E\nE)\nhidden\nE\n)",
                "echo $(cat <<'E'\nE\"$(hidden)\"\nE\n:\n)",
                "cat <(cat <<E\nE)\nhidden\nE\n)",
                "echo $(cat <<E\nE hidden)\nE\n)",
            ],
        ),
        (
            "quotes in arithmetic",
            &[
                "(( ' )) ' )) || hidden",
                "(('))'()));hidden",
                "for (( '))' ;0;)); do :; done; hidden",
            ],
        ),
        (
            "subscripts after redirections, coproc names, and in compound values",
            &[
                ">f a[ #]; hidden",
                "<<<x a[ #]; hidden",
                "2>f a[ #]; hidden",
                "&>f a[ #]; hidden",
                ">f >g a[ #]; hidden",
                "coproc x a[ #]; hidden",
                "A=\\\n(x) b[ #]; hidden",
                "declare -A a=([ #]=1); hidden\n)",
                "a=(x [ #]=1); hidden\n)",
                ">f a[<#]; hidden",
                ">f a[<<E ]\nhidden\nE",
            ],
        ),
        (
            "coproc names and loop headers",
            &[
                "coproc N$(:) { hidden; }; wait",
                "coproc N${x:+ } { hidden; }; wait",
                "coproc case if in *) hidden;; esac; wait",
                "for ((i=0;i<1;i++)) do hidden; done",
                "for ((i=0;i<1;i++)) { hidden; }",
                "set -- 1; for x do hidden; done",
            ],
        ),
        (
            "process substitutions in regex groups and quoted parameter words",
            &[
                "[[ a =~ (${x:-)} ]]; hidden",
                "[[ a =~ (${x:-(}) ]]; hidden",
                "git diff \"${x:-$'<(hidden)'}\"",
                "git diff \"${x:-$'>(hidden)'}\"",
                "git diff \"${x:-\"`: \\;hidden`\"}\"",
                "git diff \"${x:-\"`echo a\\|hidden`\"}\"",
                "git diff \"${x:-\"`\\\"|hidden`\"}\"",
            ],
        ),
    ];
    let mut failures = Vec::new();
    for default_mode in [PermissionModel::Default, PermissionModel::Bypass] {
        let rules = PermissionPolicy::compile(PermissionRuleSpec {
            default_mode,
            allow: if default_mode == PermissionModel::Default {
                vec!["Bash(git diff *)".into()]
            } else {
                vec![]
            },
            deny: vec!["Bash(hidden*)".into()],
            ..Default::default()
        })
        .unwrap();
        for (finding, commands) in cases {
            for (index, &cmd) in commands.iter().enumerate() {
                let actual =
                    rules.evaluate_resource(&Action::Bash, &Resource::Command(cmd.into()), None);
                if actual != Mode::Deny {
                    failures.push(format!(
                        "{finding} case {} {default_mode:?}: {actual:?}",
                        index + 1
                    ));
                }
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn bash_scanner_accepts_benign_heredocs_and_compound_groups() {
    let cases = [
        "git commit -m \"$(cat <<'EOF'\nfix: crash\nEOF\n)\"",
        "git commit -m \"$(cat <<'EOF'\nfix: don't crash\nEOF\n)\"",
        "git commit -m \"$(cat <<'EOF'\nfix: crash (#12)\nEOF\n)\"",
        "cat > a.json <<'EOF'\n{\"a\": 1}\nEOF",
        "cat > a.js <<'EOF'\nconst s = `${ a }`;\nEOF",
        "{ if true; then echo a; fi }",
        "echo a | { while read -r l; do echo \"$l\"; done }",
        "x='f(a)'; echo \"${x%%(*}\"",
        "x='a(b'; echo \"${x//(/[}\"",
        "echo ${x:-'${'}",
        "echo \"${x:-'hello'}\"",
        "echo \"${x:-\"hello\"}\"",
        "[[ a == a ]] && echo ok",
        "[[ a =~ [[:space:]] ]] || echo ok",
        "[[ a == =~ ]] || echo ok",
        "[[ ! -z a && (a == a || b =~ ^(x|y)$) ]] && echo ok",
        "cat <<EOF\n${x:-'hello'}\nEOF",
        "cat <<EOF\n${VAR:-\"$HOME\"}\nEOF",
        "cat <<EOF\nOutput dir: ${OUT_DIR:-\"$HOME/out\"}\nEOF",
        "cat <<EOF\n${x:-`echo \\\"hi\\\"`}\nEOF",
        "[[ a =~ (<foo>) ]] || echo ok",
        "[[ a =~ ($x) ]] || echo ok",
        "f() { echo ok; }; f",
        "f() # c\n{ echo ok; }; f",
        "arr[0]=1; echo ok",
        "a[i+1]=2 b[$k]=3",
        "arr[${#arr[@]}]=x; echo ok",
        "p=ab; [[ abc =~ ^(${p})c$ ]] && echo ok",
        "v=abc; echo \"${v:-$'->'}\"",
        "declare -A a=([k]=1 [foo]=bar); echo ok",
        "for x in a; do echo ok; done",
        "for ((i=0;i<1;i++)) do echo ok; done",
        "set -- a; for x do echo ok; done",
        "cat <<E; echo $(echo a\nb)\nE",
        "cd crates && cargo test --locked -p hya-backend --lib tool:: 2>&1 | tail -20",
        "for f in *.rs; do wc -l \"$f\"; done | sort -n | tail -5",
        "python3 - <<'EOF'\nimport json\nprint(json.dumps({'a': 1}))\nEOF",
        "if [ -f Cargo.toml ]; then cargo fmt --all -- --check || echo needs-fmt; fi",
        "export RUST_LOG=debug; cargo run -q -- --help >/tmp/out.txt 2>&1; echo $?",
        "find . -name '*.rs' -print0 | xargs -0 grep -l 'unwrap()' | head",
        "x=$(git rev-parse HEAD); echo \"${x:0:8}\"",
        "case \"$OSTYPE\" in linux*) echo linux ;; darwin*) echo mac ;; *) echo other ;; esac",
    ];
    let mut failures = Vec::new();
    for (default_mode, deny, expected) in [
        (
            PermissionModel::Default,
            vec!["Bash(rm -rf *)".into()],
            Mode::Ask,
        ),
        (PermissionModel::Bypass, vec![], Mode::Allow),
        (
            PermissionModel::Bypass,
            vec!["Bash(rm -rf *)".into()],
            Mode::Allow,
        ),
    ] {
        let rules = PermissionPolicy::compile(PermissionRuleSpec {
            default_mode,
            allow: vec!["Bash(git diff *)".into()],
            deny,
            ..Default::default()
        })
        .unwrap();
        for (index, cmd) in cases.iter().enumerate() {
            let actual =
                rules.evaluate_resource(&Action::Bash, &Resource::Command((*cmd).into()), None);
            if actual != expected {
                failures.push(format!(
                    "case {} {default_mode:?}: {actual:?} for {cmd:?}",
                    index + 1
                ));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn bash_scanner_heredoc_expansion_follows_delimiter_quoting() {
    let rules = PermissionPolicy::compile(PermissionRuleSpec {
        default_mode: PermissionModel::Bypass,
        deny: vec!["Bash(hidden*)".into()],
        ..Default::default()
    })
    .unwrap();
    for (cmd, expected) in [
        ("cat <<'EOF'\n$(hidden)\nEOF", Mode::Allow),
        ("cat <<\"EOF\"\n$(hidden)\nEOF", Mode::Allow),
        ("cat <<\\EOF\n$(hidden)\nEOF", Mode::Allow),
        ("cat <<EOF\n' # ) { <(hidden) \\$(hidden)\nEOF", Mode::Allow),
        ("cat <<EOF\n' # ) { \"$(hidden)\"\nEOF", Mode::Deny),
        (
            "cat <<'FIRST' <<-SECOND\n$(hidden)\nFIRST\n\t$(hidden)\n\tSECOND",
            Mode::Deny,
        ),
        ("(cat <<EOF\n' # ) {\nEOF\n)", Mode::Allow),
        ("{ cat <<'EOF'\n}\nEOF\n}", Mode::Allow),
        ("cat <<EOF\nEO\\\nF\nprintf done", Mode::Allow),
        ("cat <<-EOF\nEO\\\n\tF\n' # ) {\nEOF", Mode::Allow),
        ("cat <<< '$(hidden)'", Mode::Allow),
        ("echo $$", Mode::Allow),
        ("git diff \\\n --stat", Mode::Allow),
    ] {
        assert_eq!(
            rules.evaluate_resource(&Action::Bash, &Resource::Command(cmd.into()), None),
            expected,
            "{cmd:?}"
        );
    }
}

#[test]
fn bash_scanner_checks_commands_inside_process_arithmetic_and_case() {
    let cases: &[(&str, &[&str])] = &[
        (
            "process substitution",
            &[
                "cat <((hidden))",
                "true >((hidden))",
                "git diff ${x:-<((hidden))}",
                "git diff ${x:->((hidden))}",
            ],
        ),
        (
            "arithmetic",
            &[
                r#"true "$(( 0 ? '$(hidden)' : 1 ))""#,
                "true $(( ' + $(hidden) + ' ))",
                "(( ' + $(hidden) + ' ))",
                "cat <<EOF\n$(( ' + $(hidden) + ' ))\nEOF",
                "true $(( ' + `hidden` + ' ))",
                "true $(( ' + ${x:-$(hidden)} + ' ))",
            ],
        ),
        (
            "case",
            &[
                r#"git diff "$(case a in a) hidden ;; esac)""#,
                r#"git diff "$(case a in a|b) hidden ;; esac)""#,
                "cat <<EOF\n$(case a in a) hidden ;; esac)\nEOF",
                r#"git diff "${x:-"$(case a in a) hidden ;; esac)"}""#,
                "git diff $(( $(case a in a) hidden ;; esac) ))",
                "git diff <(case a in a) hidden ;; esac)",
                "git diff >(case a in a) hidden ;; esac)",
                "(case a in a) hidden ;; esac)",
            ],
        ),
    ];
    let mut failures = Vec::new();
    for default_mode in [PermissionModel::Default, PermissionModel::Bypass] {
        let rules = PermissionPolicy::compile(PermissionRuleSpec {
            default_mode,
            allow: vec!["Bash(git diff *)".into()],
            deny: vec!["Bash(hidden*)".into()],
            ..Default::default()
        })
        .unwrap();
        for (finding, commands) in cases {
            for &cmd in *commands {
                let actual =
                    rules.evaluate_resource(&Action::Bash, &Resource::Command(cmd.into()), None);
                if actual != Mode::Deny {
                    failures.push(format!(
                        "{finding}: {default_mode:?} returned {actual:?} for {cmd:?}"
                    ));
                }
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// `brush-parser` ends `$(...)` at the `)` of a `case` pattern without a
/// leading `(` (reubeno/brush#1052), so such input fails closed.
#[test]
fn bash_scanner_accepts_benign_case_commands() {
    for (default_mode, expected) in [
        (PermissionModel::Default, Mode::Ask),
        (PermissionModel::Bypass, Mode::Allow),
    ] {
        let rules = PermissionPolicy::compile(PermissionRuleSpec {
            default_mode,
            allow: vec!["Bash(git diff *)".into()],
            deny: vec!["Bash(hidden*)".into()],
            ..Default::default()
        })
        .unwrap();
        for cmd in [
            r#"git diff "$(case b in (a) echo a ;& (b|c) echo b ;;& (*) echo rest; esac)""#,
            r#"git diff "$(echo case)""#,
            r#"git diff "$(case ')' in (')') { echo ok; } esac)""#,
            "case a in a) echo ok ;; esac; git diff",
        ] {
            assert_eq!(
                rules.evaluate_resource(&Action::Bash, &Resource::Command(cmd.into()), None),
                expected,
                "{default_mode:?}: {cmd:?}",
            );
        }
        for cmd in [
            r#"git diff "$(case a in a) echo ok ;; esac)""#,
            "git diff \"$(ca\\\nse a i\\\nn a) case a in (a) echo ok ;; esac ;; esac)\"",
            r#"git diff "$(case a a) echo ok ;; esac)""#,
            r#"git diff "$(case a in a) echo ok)""#,
            r#"git diff "$(case a in a | ) echo ok ;; esac)""#,
        ] {
            assert_eq!(
                rules.evaluate_resource(&Action::Bash, &Resource::Command(cmd.into()), None),
                Mode::Deny,
                "{default_mode:?}: {cmd:?}",
            );
        }
    }
}

/// Bash evaluates the value of `x` as code in `${!x}`, `${a[x]}`, `${v:x}`,
/// and `${x@P}`, so no static rule sees what such a word runs: a prefix rule
/// never allows it, and a deny rule cannot match what it runs.
#[test]
fn bash_scanner_requires_explicit_allow_for_value_evaluation() {
    let rules = policy(&["Bash(git diff *)"], &["Bash(hidden*)"]);
    for cmd in [
        r"git diff ${x:=\$\(hidden\)} ${x@P}",
        "git diff '$(hidden)'; git diff ${_@P}",
        r"git diff ${x:=a[\$\(hidden\)]} ${a[x]}",
        r"git diff ${x:=a[\$\(hidden\)]} ${!x}",
        "git diff 'a[$(hidden)]'; git diff ${b[_]}",
        "git diff 'a[$(hidden)]'; git diff ${_:_}",
        "git diff ${#a[_]}",
        "git diff ${a[@]@\\\nP}",
        "git diff \"${x:-${_:_}}\"",
        "git diff \"${a[@]}\"",
        "git diff ${#a[*]} ${x:-1}",
    ] {
        assert_ne!(
            rules.evaluate_resource(&Action::Bash, &Resource::Command(cmd.into()), None),
            Mode::Allow,
            "{cmd:?}"
        );
    }
    let bypass = PermissionPolicy::compile(PermissionRuleSpec {
        default_mode: PermissionModel::Bypass,
        deny: vec!["Bash(rm -rf *)".into()],
        ..Default::default()
    })
    .unwrap();
    for cmd in [
        r#"echo "${arr[0]}""#,
        r#"echo "${x:0:5}""#,
        "echo ${!x}",
        "git diff \"${a[@]}\"",
        "git diff ${#a[*]} ${x:-1}",
    ] {
        assert_eq!(
            bypass.evaluate_resource(&Action::Bash, &Resource::Command(cmd.into()), None),
            Mode::Allow,
            "{cmd:?}"
        );
    }
}

/// Prefix rules allow only plain literal simple commands joined by `;`, `&&`,
/// `||`, `|`, or newlines; anything else needs an exact or regex rule.
#[test]
fn prefix_allow_rules_apply_only_to_literal_commands() {
    let rules = policy(&["Bash(git diff *)", "Bash(git status)"], &[]);
    let bypass = spec_policy(PermissionRuleSpec {
        default_mode: PermissionModel::Bypass,
        deny: vec!["Bash(rm -rf *)".into()],
        ..Default::default()
    });
    let eval = |p: &PermissionPolicy, c: &str| {
        p.evaluate_resource(&Action::Bash, &Resource::Command(c.into()), None)
    };
    for cmd in [
        "git diff --stat",
        "  git diff --stat  ",
        "git diff 'a b' -- x.rs",
        r#"git diff "a b""#,
        "git diff a && git status",
        "git diff a || git diff b; git status | git diff c",
        "git diff a\ngit status\n",
        "git diff\ta",
    ] {
        assert_eq!(eval(&rules, cmd), Mode::Allow, "{cmd:?}");
    }
    for cmd in [
        "git diff $x",
        "git diff ${x}",
        r#"git diff "$x""#,
        "git diff $(pwd)",
        "git diff `pwd`",
        "git diff $((1))",
        "git diff $'x'",
        "git diff <(true)",
        "git diff > out",
        "git diff 2>&1",
        "git diff <<< x",
        "X=1 git diff",
        "git diff # note",
        "git diff *.rs",
        "git diff {a,b}",
        "git diff ~/x",
        "git diff a\\ b",
        "git diff a\\\nb",
        r#"git diff "a\"b""#,
        "git diff &",
        // `brush-parser` folds a comment into the newline token after it.
        "git diff # note\ngit diff --stat",
        "# note\ngit diff --stat",
        "git diff --stat # note\n",
        "! git diff",
        "time git diff",
        "(git diff)",
        "{ git diff; }",
        "if true; then git diff; fi",
        "for x in a; do git diff; done",
        "f() { git diff; }",
        "git status; echo ok",
    ] {
        assert_eq!(eval(&rules, cmd), Mode::Ask, "{cmd:?}");
        assert_eq!(eval(&bypass, cmd), Mode::Allow, "{cmd:?}");
    }
    // Bash reads `\r` as part of a word, not as a blank.
    assert_eq!(eval(&rules, "git diff\r"), Mode::Ask);
    assert_eq!(
        eval(&policy(&["Bash(git diff $x)"], &[]), "git diff $x"),
        Mode::Allow
    );
    assert_eq!(
        eval(
            &policy(&[r"Bash(re:^git diff \$\(pwd\)$)"], &[]),
            "git diff $(pwd)"
        ),
        Mode::Allow
    );
}

/// Deny rules match the commands Bash runs in every construct, including
/// names that quotes or escapes spell.
#[test]
fn deny_rules_see_commands_in_every_construct() {
    let nested_case = |n| {
        format!(
            "{}hidden{}",
            "case x in x) ".repeat(n),
            " ;; esac".repeat(n)
        )
    };
    let mut cases: Vec<String> = [
        "git diff | hidden",
        "git diff |& hidden",
        "git diff && hidden",
        "git diff || hidden",
        "git diff; hidden",
        "git diff & hidden",
        "git diff\nhidden",
        "! hidden",
        "time hidden",
        "time -p hidden",
        "(hidden)",
        "{ hidden; }",
        "if hidden; then :; fi",
        "if :; then :; elif hidden; then :; fi",
        "if :; then :; else hidden; fi",
        "while hidden; do break; done",
        "until hidden; do :; done",
        "for x in a; do hidden; done",
        "for ((i=0;i<1;i++)); do hidden; done",
        "case a in a) hidden;; esac",
        "f() { hidden; }; f",
        "function f { hidden; }; f",
        "a[x]() { hidden; }; a[x]",
        "a?() { hidden; }; a?",
        "'hid''den'",
        "\\hidden",
        "\"hidden\"",
        "hid\"den\"",
        "X=1 hidden",
        ">out hidden 2>&1",
        "git diff $(hidden)",
        "git diff `hidden`",
        "git diff \"$(hidden)\"",
        "git diff $(git diff $(hidden))",
        "git diff <(hidden)",
        "git diff >(hidden)",
        "git diff > $(hidden)",
        "git diff <<< $(hidden)",
        "cat <<E\n$(hidden)\nE",
        "cat <<E\n`hidden`\nE",
        "git diff ${x:-$(hidden)}",
        "git diff $(( $(hidden) ))",
        "a[$(hidden)]=1",
        "X=$(hidden)",
        "declare a=$(hidden)",
        "[[ $(hidden) ]]",
        "(( $(hidden) ))",
        "case $(hidden) in *) ;; esac",
        "for x in $(hidden); do :; done",
    ]
    .map(str::to_owned)
    .into();
    cases.push(nested_case(4));
    let prefix = policy(&["Bash(git diff *)"], &["Bash(hidden*)"]);
    let bypass = spec_policy(PermissionRuleSpec {
        default_mode: PermissionModel::Bypass,
        deny: vec!["Bash(hidden*)".into()],
        ..Default::default()
    });
    let unrelated = spec_policy(PermissionRuleSpec {
        default_mode: PermissionModel::Bypass,
        deny: vec!["Bash(rm -rf *)".into()],
        ..Default::default()
    });
    let mut failures = Vec::new();
    for cmd in &cases {
        let resource = Resource::Command(cmd.clone());
        let modes = [&prefix, &bypass, &unrelated]
            .map(|p| p.evaluate_resource(&Action::Bash, &resource, None));
        // Allowed under an unrelated deny rule: the deny comes from extraction.
        if modes != [Mode::Deny, Mode::Deny, Mode::Allow] {
            failures.push(format!("{modes:?} for {cmd:?}"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// The R2-6 review inputs on Bash 5.2: F1 to F10 run `hidden`, F11 is benign.
#[test]
fn review_r2_6_findings_keep_deny() {
    let hidden: &[(&str, &[&str])] = &[
        (
            "F1",
            &[
                "git diff \"${HOME#${u:-<$'(hidden)'}}\"",
                "git diff \"${HOME%${u:-<$'(hidden)'}}\"",
                "git diff \"${HOME/a/${HOME:+>$'(hidden)'}}\"",
                "git diff \"${HOME#${u:-$'<'$'(hidden)'}}\"",
                "shopt -s compat42\ngit diff \"${HOME#<$'(hidden)'}\"",
                "cat <<EOF\n${HOME#${u:-<$'(hidden)'}}\nEOF",
            ],
        ),
        (
            "F2",
            &[
                "a[x]() { hidden; }; a[x]",
                "a?() { hidden; }; a?",
                "?() { hidden; }; ?",
                "function a[x] { hidden; }; 'a[x]'",
            ],
        ),
        (
            "F3",
            &[
                "!(:)#\\\nhidden",
                "if(:)#\\\nhidden\nthen :; fi",
                "time(:)#\\\nhidden",
                "coproc c (:)#\\\nhidden",
                "!((1))#'\nhidden\n#'",
            ],
        ),
        (
            "F4",
            &[
                "shopt -s extglob\ncoproc @() b[ #]; hidden",
                "shopt -s extglob\nx=@(a) b[<#]; hidden",
                "shopt -s extglob\nx=@() b[ #]; hidden",
                "shopt -s extglob\n>@(a) b[ #]; hidden",
                "shopt -s extglob\ndeclare -A a=(@(x) [ #]=1); hidden\n)",
            ],
        ),
        (
            "F5",
            &[
                "set -o posix\ntime -p [[ x | hidden ]]",
                "set -o posix\ntime -- [[|hidden ]]",
                "POSIXLY_CORRECT=\ntime -p [[ x ; hidden ]]",
                "set -o posix;`time -p [[|hidden ]]`",
            ],
        ),
        (
            "F6",
            &[
                ": <&>(:)#;hidden",
                ": >&>(:)#;hidden",
                ":&&>(:)#;hidden",
                "git diff&&>(:)#|hidden",
            ],
        ),
        (
            "F7",
            &[
                "echo \"$(( #))\nhidden\n) )\"",
                "git diff \"$(( 1 #))\nhidden\n) )\"",
                "cat <<E\n$(( #))\nhidden\n) )\nE",
            ],
        ),
        (
            "F8",
            &[
                "a=(;'\nhidden\n')",
                "a=(x;)'\nhidden\n'",
                "declare a=(;'\nhidden\n')",
                "a=(@(x)#'\nhidden\n#')",
            ],
        ),
        (
            "F9",
            &[
                "if (:)then hidden;fi",
                "if((1))then hidden;fi",
                "if [[ x ]] then hidden; fi",
                "while (:)do hidden;break;done",
                "if false; then { :; } else hidden; fi",
            ],
        ),
        (
            "F10",
            &[
                "cat <<EOF\n${u:-$\"(hidden)\"}\nEOF",
                "git diff <<EOF\n${HOME:+$\"(hidden)\"}\nEOF",
                "cat <<EOF\n${u:-\"$\"\"(hidden)\"}\nEOF",
            ],
        ),
    ];
    let mut failures = Vec::new();
    for default_mode in [PermissionModel::Default, PermissionModel::Bypass] {
        let rules = spec_policy(PermissionRuleSpec {
            default_mode,
            allow: vec!["Bash(git diff *)".into()],
            deny: vec!["Bash(hidden*)".into()],
            ..Default::default()
        });
        for (finding, cmds) in hidden {
            for cmd in *cmds {
                let mode =
                    rules.evaluate_resource(&Action::Bash, &Resource::Command((*cmd).into()), None);
                if mode != Mode::Deny {
                    failures.push(format!("{finding} {default_mode:?}: {mode:?} for {cmd:?}"));
                }
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    let bypass = spec_policy(PermissionRuleSpec {
        default_mode: PermissionModel::Bypass,
        deny: vec!["Bash(rm -rf *)".into()],
        ..Default::default()
    });
    for cmd in [
        "x=$(cat <<END\nENDPOINT=1\nEND\n); test \"$x\" = ENDPOINT=1",
        "git commit -m \"$(cat <<'EOF'\nfix: handle EOF in tokenizer\n\nEOF tokens were dropped.\nEOF\n)\"",
        "sql=$(cat <<SQL\nSQLITE_BUSY handling\nSQL\n); echo \"$sql\"",
        "diff <(cat <<'EOF'\nEOF a\nEOF\n) <(echo 'EOF a')",
    ] {
        assert_eq!(
            bypass.evaluate_resource(&Action::Bash, &Resource::Command(cmd.into()), None),
            Mode::Allow,
            "F11: {cmd:?}"
        );
    }
}

/// Input past the analysis limits, or syntax where `brush-parser` and Bash
/// read different commands, is unanalyzable. An active Bash deny rule blocks it.
/// Without one, the mode resolves approval regardless of an exact allow rule.
#[test]
fn shell_analysis_guards_fail_closed() {
    let nested_case = |n| {
        format!(
            "{}hidden{}",
            "case x in x) ".repeat(n),
            " ;; esac".repeat(n)
        )
    };
    let cases = [
        // Bash 5.3 brace command substitutions.
        "git diff ${ hidden; }".to_owned(),
        "git diff ${| hidden; }".to_owned(),
        // Unclosed `${` (reubeno/brush#540).
        "git diff ${USER".to_owned(),
        "git diff ${x:-unclosed; hidden".to_owned(),
        "git diff $[ ${x ]; hidden".to_owned(),
        // Size, nested parses, and nesting limits.
        format!("git diff {}", "a".repeat(64 * 1024)),
        format!("git diff {}hidden{}", "$(".repeat(17), ")".repeat(17)),
        format!("git diff {}x{}", "${x:-".repeat(17), "}".repeat(17)),
        format!("{}hidden{}", "(".repeat(1000), ")".repeat(1000)),
        format!("{}hidden; {}", "{ ".repeat(1000), "} ".repeat(1000)),
        // Nested `case` backtracks exponentially (reubeno/brush#1420).
        nested_case(5),
        nested_case(20),
        // `select` loops, which `brush-parser` does not parse.
        "select x in a; do hidden; break; done".to_owned(),
        // `case` patterns inside `$(...)` (reubeno/brush#1052).
        "git diff $(case x in x) hidden;; esac)".to_owned(),
        // `brush-parser` reads a comment where Bash reads none.
        "[[ 'issue#12' =~ ^(issue)#([0-9]+)$ ]] && echo ok".to_owned(),
        "[[ c#b =~ a|#b ]] && echo ok".to_owned(),
        "(echo ok)#c".to_owned(),
        "A=(x)#; hidden".to_owned(),
        "git diff $((1 #$(hidden)\n))".to_owned(),
        "[[ a =~ (]] <<:) ]]\nhidden\n:".to_owned(),
        // Bash does not end a here-document at a delimiter line with a trailing blank.
        "cat <<EOF\n$(hidden)\nEOF ".to_owned(),
        // Outside the supported subset.
        "coproc hidden".to_owned(),
        "coproc n { hidden; }".to_owned(),
        "shopt -s extglob; ls !(x)".to_owned(),
        "[[ x == @(a|b) ]] || hidden".to_owned(),
        "git diff $[ $(hidden) ]".to_owned(),
        "cat <<$E\nx\n$E".to_owned(),
        "exec {fd}>f".to_owned(),
        "! time hidden".to_owned(),
        "time -- hidden".to_owned(),
        "echo a | time hidden".to_owned(),
        "echo \"${x:-\"`hidden`\"}\"".to_owned(),
    ];
    for cmd in &cases {
        let resource = Resource::Command(cmd.clone());
        for (default_mode, deny, expected) in [
            (PermissionModel::Bypass, "Read(*)", Mode::Allow),
            (PermissionModel::Bypass, "Bash(rm -rf *)", Mode::Deny),
            (PermissionModel::Default, "Read(*)", Mode::Ask),
            (PermissionModel::DontAsk, "Read(*)", Mode::Deny),
        ] {
            let rules = spec_policy(PermissionRuleSpec {
                default_mode,
                allow: vec![format!("Bash({cmd})")],
                deny: vec![deny.into()],
                ..Default::default()
            });
            assert_eq!(
                rules.evaluate_resource(&Action::Bash, &resource, None),
                expected,
                "{default_mode:?} {deny}: {:?}",
                &cmd[..cmd.len().min(80)]
            );
        }
    }
    let started = std::time::Instant::now();
    let rules = policy(&[], &["Bash(rm -rf *)"]);
    rules.evaluate_resource(&Action::Bash, &Resource::Command(nested_case(20)), None);
    assert!(started.elapsed() < Duration::from_millis(500));
}

/// Each command makes Bash run `hidden`, so a `Bash(hidden*)` deny rule must
/// hold whether the analyzer records it or finds the input unanalyzable.
#[test]
fn review_r2_7_findings_keep_deny() {
    let hidden: &[(&str, &[&str])] = &[
        (
            "F4 `$((` that Bash reads as a command substitution",
            &[
                r#"echo "$((hidden) ))""#,
                "cat <<E\n$((hidden) ))\nE",
                r#"echo ${u:-$((hidden) ))}"#,
                r#"git diff "$(( hidden ) ))""#,
                "echo $(( hidden $(cat <<'A') ))\n\"\nA\n",
                "git diff $(( hidden $(cat <<'A') ))\n\"\nA\n",
            ],
        ),
        (
            "F5 here-document delimiters in `$'...'` or `$\"...\"`",
            &[
                "cat <<$'E'\nE\nhidden\n$E",
                "cat <<$\"E\"\nE\nhidden\n$E",
                "cat <<E$'O'F\nEOF\nhidden\nE$OF\n",
                "echo $(cat <<$'EOF'\nEOF\nhidden\n$EOF\n)",
                "git diff <<$'EOF'\nEOF\nhidden\n$EOF\n",
            ],
        ),
        (
            "F6 backquotes inside double quotes and here-documents",
            &[
                "echo \"`\\'\nhidden\n'`\"",
                "cat <<E\n`\\'\nhidden\n'`\nE\n",
                "git diff \"`: \\'\nhidden\n'`\"",
                r#"echo "`echo \' \\\" ; hidden ; \\\" \'`""#,
                r#"echo "`: \"'$(case x in x) hidden;; esac)'\"`""#,
            ],
        ),
        (
            "F7 brace expansion",
            &[
                "{hidden,}",
                ": | {hidden,}",
                "echo $({hidden,})",
                "{hid,}den",
                "echo {$,}['$(hidden)']",
                "echo {$,}{a['$(hidden)']}",
            ],
        ),
        (
            "F8 Bash 5.3 `${ ...; }` rescanned from `$'...'`",
            &[
                r#"echo "${x:-$'"${| hidden; }"'}""#,
                r#"cat <<<"${HOME:+$'"${| hidden; }"'}""#,
                r#"echo "${x:-$'${ hidden; }'}""#,
            ],
        ),
        (
            "F9 `time` forms Bash accepts and brush-parser does not",
            &[
                "! time x=1 hidden",
                "time time ! hidden",
                "time -- x=1 hidden",
                "! time coproc hidden",
                "echo $(time >f -p hidden)",
                "cat <(>f time x=1 hidden)",
            ],
        ),
        (
            "F10 named file descriptor subscripts",
            &[
                "{a['$(hidden)']}>f :",
                "exec {a['$(hidden)']}>f",
                "{a['`hidden`']}<<<x :",
            ],
        ),
        (
            "F11 Bash 5.2 expands a `>&word` target twice",
            &[
                "echo >&'$(hidden)'",
                "git diff >&'$(hidden)'",
                "echo >&'${u:-$(hidden)}'",
            ],
        ),
    ];
    let mut failures = Vec::new();
    for default_mode in [PermissionModel::Default, PermissionModel::Bypass] {
        let rules = spec_policy(PermissionRuleSpec {
            default_mode,
            allow: vec!["Bash(git diff *)".into()],
            deny: vec!["Bash(hidden*)".into()],
            ..Default::default()
        });
        for (finding, cmds) in hidden {
            for cmd in *cmds {
                let mode =
                    rules.evaluate_resource(&Action::Bash, &Resource::Command((*cmd).into()), None);
                if mode != Mode::Deny {
                    failures.push(format!("{finding} {default_mode:?}: {mode:?} for {cmd:?}"));
                }
            }
        }
    }
    let bypass = spec_policy(PermissionRuleSpec {
        default_mode: PermissionModel::Bypass,
        deny: vec!["Bash(rm -rf *)".into()],
        ..Default::default()
    });
    for cmd in [
        "(( 1 << 3 ))",
        "echo $(( 1 + (2 * 3) ))",
        "cat <<EOF\n${x:-`echo \\\"hi\\\"`}\nEOF",
        "v=abc; echo \"${v:-\\\"`echo \\\\$HOME`\\\"}\"",
        "cp foo.{rs,bak} /tmp",
        "mkdir -p a/{b,c}",
        "echo {1..5}",
        "echo ${x:-'${'}",
        "make 2>&1",
        "echo x >&2",
        "exec 3>&-",
        "make >&out.log",
        "time -p make",
        "! grep -q x f",
    ] {
        let mode = bypass.evaluate_resource(&Action::Bash, &Resource::Command(cmd.into()), None);
        if mode != Mode::Allow {
            failures.push(format!("benign: {mode:?} for {cmd:?}"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// Analysis runs on tokio workers with a 2 MiB stack. Deep nesting, long
/// chains, nested `case`, and repeated reparsing must neither overflow that
/// stack nor hold the worker.
#[test]
fn shell_analysis_is_bounded_on_a_worker_stack() {
    // Valid 60 KB commands that Bash runs in ~25 ms, where each nested
    // expansion reparses the text inside it. A bypass-mode tool call
    // (`authorize`, then `assert` as `bash.rs` does) must fail closed on them,
    // which a deny rule turns into `Deny`.
    let reparse = [
        (
            "R8 F1 nested subscripts",
            // This case reached 553 ms of thread CPU on CI.
            1_000,
            format!(
                "git diff {}{}1{}",
                "${a[0".repeat(16),
                "1+".repeat(29900),
                "]}".repeat(16)
            ),
        ),
        (
            "R8 F1 nested parameter words",
            500,
            format!(
                "git diff {}{}{}",
                "${a:-".repeat(16),
                "x".repeat(60000),
                "}".repeat(16)
            ),
        ),
        (
            "R8 F1 nested arithmetic",
            500,
            format!(
                "git diff {}{}1{}",
                "$((".repeat(16),
                "1+".repeat(29900),
                "))".repeat(16)
            ),
        ),
    ];
    let mut cases: Vec<(&str, u64, String)> = vec![
        (
            "F1 [[ ! ]]",
            50,
            format!("[[ {}x ]] || hidden", "! ".repeat(2000)),
        ),
        ("F1 coproc", 50, format!("{}x", "coproc ".repeat(1000))),
        (
            "F1 [[ || ]]",
            50,
            format!("[[ {} ]] && hidden", ["a"; 12000].join("||")),
        ),
        (
            "F1 closing words",
            50,
            format!("{} hidden;{}", "{ : fi;".repeat(1000), " };".repeat(1000)),
        ),
        (
            "F1 [[ == ]] then !",
            50,
            format!("[[ a == ]] && {}x ]]", "! ".repeat(2000)),
        ),
        ("F1 (( & newline", 50, "{ (( 1 &\n} )); ".repeat(500)),
        ("F1 array newline", 50, "{ a=(\n}); ".repeat(500)),
        ("F1 =~ (;})", 50, "{ [[ x =~ (;}) ]]; ".repeat(500)),
        (
            "F1 case pattern }",
            50,
            "{ case x in\n}) ;; esac; ".repeat(500),
        ),
        (
            "F1 functions",
            50,
            format!("{}:;{}", "f() { ".repeat(500), " }".repeat(500)),
        ),
        (
            "F1 process substitution",
            50,
            format!("cat {}x{}", "<(cat ".repeat(500), ")".repeat(500)),
        ),
        (
            "F1 ${a:-\"",
            50,
            format!("echo {}x{}", "${a:-\"".repeat(1000), "\"}".repeat(1000)),
        ),
        (
            "F1 arithmetic parens",
            50,
            format!("echo $(( {}1{} ))", "(".repeat(5000), ")".repeat(5000)),
        ),
        (
            "F1 subscripts",
            50,
            format!("a[{}1{}]=1", "b[".repeat(3000), "]".repeat(3000)),
        ),
        (
            "F2 case",
            10,
            format!(
                "{}hidden{}",
                "case x in x) : esac; ".repeat(16),
                "\nesac".repeat(16)
            ),
        ),
        (
            "F2 invalid case",
            10,
            format!(
                "{}hidden{}",
                "case x in x) : esac; ".repeat(16),
                " esac".repeat(16)
            ),
        ),
        (
            "F3 extglob",
            300,
            format!(
                "{}hidden {}{}",
                "!($(".repeat(8),
                "a".repeat(60000),
                "))".repeat(8)
            ),
        ),
        (
            "F3 extglob arithmetic",
            300,
            format!(
                "{}hidden; (( {})){}",
                "!($(".repeat(10),
                "a ".repeat(29000),
                "))".repeat(10)
            ),
        ),
        ("&& chain", 200, ["a"; 5000].join(" && ")),
        ("pipe chain", 200, ["a"; 5000].join(" | ")),
        (
            "elif chain",
            200,
            format!("if :; then :; {}fi", "elif :; then :; ".repeat(500)),
        ),
    ];
    cases.extend(reparse.iter().cloned());
    fn thread_cpu_now() -> Duration {
        #[cfg(unix)]
        {
            let mut ts = std::mem::MaybeUninit::<libc::timespec>::uninit();
            // SAFETY: `ts` is a valid writable `timespec` pointer for `clock_gettime`.
            if unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, ts.as_mut_ptr()) } == 0 {
                // SAFETY: `clock_gettime` returned 0 and initialized `ts`.
                let ts = unsafe { ts.assume_init() };
                return Duration::new(ts.tv_sec as u64, ts.tv_nsec as u32);
            }
        }
        static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
        START.get_or_init(std::time::Instant::now).elapsed()
    }
    let slow = std::thread::Builder::new()
        .stack_size(2 << 20)
        .spawn(move || {
            let rules = policy(&["Bash(git diff *)"], &["Bash(hidden*)"]);
            let mut slow = Vec::new();
            for (name, limit, cmd) in cases {
                let started = thread_cpu_now();
                let mode = rules.evaluate_resource(&Action::Bash, &Resource::Command(cmd), None);
                let took = thread_cpu_now().saturating_sub(started);
                if took > Duration::from_millis(limit) || mode == Mode::Allow {
                    slow.push(format!("{name}: {mode:?} in {took:?}, limit {limit} ms"));
                }
            }
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let (plane, _asks) = PermissionPlane::new(spec_policy(PermissionRuleSpec {
                default_mode: PermissionModel::Bypass,
                deny: vec!["Bash(hidden*)".into()],
                ..Default::default()
            }));
            for (name, limit, cmd) in reparse {
                let started = thread_cpu_now();
                let call = rt.block_on(async {
                    let authorized = plane
                        .authorize(&Invocation::command("bash", cmd.clone()))
                        .await?;
                    authorized
                        .assert(Action::Bash, Resource::Command(cmd))
                        .await
                });
                let took = thread_cpu_now().saturating_sub(started);
                if took > Duration::from_millis(limit) || call.is_ok() {
                    slow.push(format!(
                        "{name} bypass call: ok={} in {took:?}, limit {limit} ms",
                        call.is_ok()
                    ));
                }
            }
            slow
        })
        .unwrap()
        .join()
        .unwrap();
    assert!(slow.is_empty(), "{}", slow.join("\n"));
}

/// `job input` writes text into an interactive terminal, where readline reads
/// control characters as editing keys and Bash expands history (`!`). Prefix
/// allow rules vouch only for `bash -c` commands, so they never approve it;
/// deny rules, exact allow rules, and bypass mode still apply. For `bash -c`,
/// the literal track rejects the same characters, while ordinary Git revision
/// syntax (`HEAD~1`, `HEAD^!`, `@{u}`) stays literal.
#[test]
fn terminal_input_needs_more_than_a_prefix_rule() {
    use hya_builtins::tools as kt;
    let registry = hya_backend::tool::ToolRegistry::default();
    kt::register_standard_tool(&registry, kt::job_tool());
    let job = registry.resolve("job").unwrap();
    let input = |text: &str| {
        job.invocation(&json!({"op": "input", "ids": ["j1"], "text": text}))
            .unwrap()
    };
    let typed = |rules: PermissionPolicy, text: &str| {
        let (plane, _rx) = PermissionPlane::new(rules);
        plane.evaluate_invocation(&input(text)).mode
    };
    let prefix = || policy(&["Bash(git diff *)"], &[]);
    for text in ["git diff HEAD~1\n", "git diff '\u{15}hidden\n'\n"] {
        assert_eq!(typed(prefix(), text), Mode::Ask, "{text:?}");
    }
    assert_eq!(
        typed(policy(&["Bash(git diff HEAD~1)"], &[]), "git diff HEAD~1\n"),
        Mode::Allow
    );
    assert_eq!(
        typed(
            policy(&["Bash(git diff *)"], &["Bash(hidden*)"]),
            "git diff; hidden\n"
        ),
        Mode::Deny
    );
    let bypass = |deny: &[&str]| {
        spec_policy(PermissionRuleSpec {
            default_mode: PermissionModel::Bypass,
            deny: deny.iter().map(|d| (*d).into()).collect(),
            ..Default::default()
        })
    };
    assert_eq!(typed(bypass(&[]), "git diff HEAD~1\n"), Mode::Allow);
    assert_eq!(typed(bypass(&["Bash(hidden*)"]), "hidden\n"), Mode::Deny);

    let rules = prefix();
    let mode =
        |cmd: &str| rules.evaluate_resource(&Action::Bash, &Resource::Command(cmd.into()), None);
    for cmd in [
        "git diff '\u{15}hidden\n'",
        "git diff '\u{17}x'",
        "git diff '\u{7f}x'",
        "git diff 'a\rhidden'",
        "git diff \"\u{15}x\"",
        "git diff '\";hidden #' \"!#:2:s/'//\"",
        "git diff \"x!\"",
        "git diff 'a\n!#'",
        "git diff !#",
        "git diff !!",
        "! git diff",
        "git diff ~/x",
        "git diff {a,b}",
    ] {
        assert_eq!(mode(cmd), Mode::Ask, "{cmd:?}");
    }
    for cmd in [
        "git diff HEAD~1",
        "git diff main~2 -- src",
        "git diff HEAD^!",
        "git diff @{u}",
        "git diff HEAD@{1}",
        "git diff stash@{0}",
        "git diff 'multi\nline'",
    ] {
        assert_eq!(mode(cmd), Mode::Allow, "{cmd:?}");
    }
}

/// `job input` checks the text again where it runs. That check keeps prefix
/// allow rules off as well, and the approval of the call satisfies it without
/// a second prompt, on a plain plane and on a session-compiled one.
#[tokio::test]
async fn terminal_input_check_keeps_prefix_rules_off_and_prompts_once() {
    use hya_builtins::tools as kt;
    // `None` when the check waits for an answer, that is, it prompted.
    async fn typed(plane: &PermissionPlane, text: &str) -> Option<Result<(), PermissionError>> {
        tokio::time::timeout(
            Duration::from_millis(500),
            plane.assert_terminal_input(text.into()),
        )
        .await
        .ok()
    }
    let text = "git diff HEAD~1\n";
    let (plane, mut asks) = PermissionPlane::new(policy(&["Bash(git diff *)"], &[]));
    assert!(typed(&plane, text).await.is_none());
    assert_eq!(
        asks.try_recv().unwrap().resource,
        Resource::Command(text.into())
    );
    let (plane, mut asks) = PermissionPlane::new(policy(&["Bash(git diff HEAD~1)"], &[]));
    assert!(matches!(typed(&plane, text).await, Some(Ok(()))));
    assert!(asks.try_recv().is_err());
    let (plane, _asks) = PermissionPlane::new(policy(&["Bash(git diff *)"], &["Bash(hidden*)"]));
    assert!(matches!(
        typed(&plane, "git diff; hidden\n").await,
        Some(Err(PermissionError::Denied { .. }))
    ));
    let (plane, _asks) = PermissionPlane::new(PermissionPolicy::with_mode(PermissionModel::Bypass));
    assert!(matches!(typed(&plane, text).await, Some(Ok(()))));

    let registry = hya_backend::tool::ToolRegistry::default();
    kt::register_standard_tool(&registry, kt::job_tool());
    let input = registry
        .resolve("job")
        .unwrap()
        .invocation(&json!({"op": "input", "ids": ["j1"], "text": text}))
        .unwrap();
    for session_compiled in [false, true] {
        let (plane, mut asks) = PermissionPlane::new(policy(&["Bash(git diff *)"], &[]));
        let wd = std::env::temp_dir();
        let plane = plane
            .for_session(SessionId::new())
            .with_permission_workdir(wd.clone());
        let current =
            plane.compile_for_session(&[wd], &[], |m| (0, m, None), |p| Some(p.to_path_buf()));
        let (generation, base) = if session_compiled {
            current()
        } else {
            (0, plane)
        };
        let (authorized, ()) = tokio::join!(base.authorize(&input), async {
            let ask = asks.recv().await.unwrap();
            ask.reply.send(Decision::AllowOnce).unwrap();
        });
        let mut authorized = authorized.unwrap();
        if session_compiled {
            authorized = authorized.follow_session_approval(generation, current.clone());
        }
        assert!(
            matches!(typed(&authorized, text).await, Some(Ok(()))),
            "session_compiled={session_compiled}"
        );
        assert!(
            asks.try_recv().is_err(),
            "session_compiled={session_compiled}"
        );
    }
}

#[tokio::test]
async fn permission_modes_rules_identity_and_job_gating_suite() {
    session_snapshots_follow_the_plane_model_override();
    deny_wins_over_allow_and_ask_lifecycle().await;
    each_builtin_mode_resolves_unmatched_actions().await;
    subagents_start_unasked_unless_a_rule_says_otherwise().await;
    bypass_skips_prompts_and_honors_deny_unless_ignored().await;
    permission_semantic_identity_tracks_policy_and_interceptors();
    job_input_is_gated_like_a_shell_command();
}

#[tokio::test]
async fn permission_remember_scopes_and_external_directory_grants_suite() {
    asks_report_project_session_or_unscoped_remember_scope().await;
    saved_and_scoped_external_directory_grants_match_exact_directories().await;
    external_directory_bypass_call_grant_and_approver().await;
}
