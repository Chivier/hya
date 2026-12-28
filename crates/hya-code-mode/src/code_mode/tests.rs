#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::future::pending;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use crate::tool::{
    NestedAgentRunOutcome, NestedAgentRunRequest, NestedToolPlane, NestedTools, PermissionPlane,
    PermissionPolicy, ToolOperation,
};
use async_trait::async_trait;
use futures::{FutureExt, future::BoxFuture, future::join_all};
use hya_domain::domain::{SessionId, ToolCallId, ToolName};
use tempfile::TempDir;
use tokio::sync::{Notify, oneshot};

use super::*;
use super::{check::Diagnostic, host::MAX_TEXT_BYTES};
use std::path::PathBuf;
use tokio::sync::mpsc;

fn schema(name: &str, keys: &[&str], required: &[&str], closed: bool) -> ToolSchema {
    let props = keys
        .iter()
        .map(|&k| (k.to_owned(), json!({"type":"string"})))
        .collect::<serde_json::Map<_, _>>();
    let mut is = json!({"type":"object", "properties": props, "required": required});
    if closed {
        is["additionalProperties"] = json!(false);
    }
    ToolSchema {
        name: ToolName::new(name),
        description: name.into(),
        input_schema: is,
        output_schema: None,
    }
}
fn echo_schemas() -> Vec<ToolSchema> {
    vec![
        schema("echo", &["value"], &["value"], true),
        schema("mcp__srv__read-file", &["path"], &["path"], false),
    ]
}
fn check_schemas() -> Vec<ToolSchema> {
    vec![
        schema("read", &["path", "offset", "limit"], &["path"], false),
        schema("bash", &["command", "timeout"], &["command"], true),
        schema("ext__check-file", &["path"], &["path"], false),
    ]
}
fn agent_outcome(h: &str, s: &str, r: impl Into<String>) -> NestedAgentRunOutcome {
    NestedAgentRunOutcome {
        handle: h.into(),
        session: s.into(),
        status: "done".into(),
        report: r.into(),
    }
}

type AgentCall = dyn Fn(NestedAgentRunRequest) -> BoxFuture<'static, Result<NestedAgentRunOutcome, ToolError>>
    + Send
    + Sync;
type ToolCall = dyn Fn(String, Value) -> BoxFuture<'static, Result<Value, ToolError>> + Send + Sync;

struct Host {
    methods: Mutex<Vec<String>>,
    schemas: Vec<ToolSchema>,
    namespaces: Vec<crate::tool::ToolNamespace>,
    can_agent: bool,
    agent: Box<AgentCall>,
    call: Box<ToolCall>,
}
impl Default for Host {
    fn default() -> Self {
        Self {
            methods: Mutex::default(),
            schemas: echo_schemas(),
            namespaces: Vec::new(),
            can_agent: false,
            call: Box::new(|_, input| async move { Ok(json!({"echoed": input})) }.boxed()),
            agent: Box::new(|p| {
                async move {
                    Ok(agent_outcome(
                        &format!("h_{}", p.agent),
                        &format!("ses_{}", p.agent),
                        format!("ran {}: {}", p.agent, p.prompt),
                    ))
                }
                .boxed()
            }),
        }
    }
}
impl Host {
    fn methods(&self) -> Vec<String> {
        self.methods.lock().unwrap().clone()
    }
}
impl NestedTools for Host {
    fn list(&self) -> Vec<ToolSchema> {
        self.methods.lock().unwrap().push("tools.list".into());
        self.schemas.clone()
    }
    fn namespaces(&self) -> Vec<crate::tool::ToolNamespace> {
        self.namespaces.clone()
    }
    fn can_run_agent(&self) -> bool {
        self.can_agent
    }
    fn call<'a>(&'a self, name: &'a str, input: Value) -> BoxFuture<'a, Result<Value, ToolError>> {
        Box::pin(async move {
            self.methods.lock().unwrap().push(name.into());
            (self.call)(name.into(), input).await
        })
    }
    fn workspace_state<'a>(&'a self) -> BoxFuture<'a, Result<Option<String>, ToolError>> {
        Box::pin(async move {
            self.methods.lock().unwrap().push("workspace.state".into());
            Ok(Some("rev-1".into()))
        })
    }
    fn run_agent<'a>(
        &'a self,
        p: NestedAgentRunRequest,
    ) -> BoxFuture<'a, Result<NestedAgentRunOutcome, ToolError>> {
        Box::pin(async move {
            self.methods.lock().unwrap().push("agent.run".into());
            (self.agent)(p).await
        })
    }
}

struct Fixture {
    dir: TempDir,
    host: Arc<Host>,
    tool: CodeModeTool,
    ctx: ToolCtx,
}
impl Fixture {
    fn new(agent_run: bool) -> Self {
        Self::with_host(agent_run, Host::default())
    }
    fn with_host(agent_run: bool, host: Host) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().to_owned();
        let tool = CodeModeTool::new(CodeModeConfig {
            config_dir: cfg.clone(),
            persistence: Persistence::Stateless,
            ..Default::default()
        });
        let mut ctx = ToolCtx::new(
            cfg,
            PermissionPlane::new(PermissionPolicy::default()).0,
            CancellationToken::new(),
        );
        let host = Arc::new(Host {
            can_agent: agent_run,
            ..host
        });
        ctx.nested = NestedToolPlane::new(host.clone());
        ctx.session = Some(SessionId::new());
        Self {
            dir,
            host,
            tool,
            ctx,
        }
    }
    fn persistent() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().to_owned();
        let tool = CodeModeTool::new(CodeModeConfig {
            config_dir: cfg.clone(),
            persistence: Persistence::Session,
            ..Default::default()
        });
        let mut ctx = ToolCtx::new(
            cfg,
            PermissionPlane::new(PermissionPolicy::default()).0,
            CancellationToken::new(),
        );
        let host = Arc::new(Host::default());
        ctx.nested = NestedToolPlane::new(host.clone());
        ctx.session = Some(SessionId::new());
        Self {
            dir,
            host,
            tool,
            ctx,
        }
    }
    fn judge(mut self, t: impl JudgeTransport + 'static) -> Self {
        self.tool.config.judge = Some(Arc::new(|| Ok(Some(judge_config()))));
        self.tool = self.tool.with_judge_transport(Arc::new(t));
        self
    }
    async fn input(&self, v: Value) -> Result<Value, ToolError> {
        self.tool.execute(&self.ctx, v).await
    }
    async fn script(&self, s: &str) -> Result<Value, ToolError> {
        self.input(json!({"script": s})).await
    }
    fn trace_file(&self) -> PathBuf {
        let s = self
            .ctx
            .session
            .map_or_else(|| "no-session".into(), |id| id.to_string());
        self.dir
            .path()
            .join("traces")
            .join(component(&s))
            .join(format!(
                "{}.jsonl",
                component(&self.ctx.operation.source_tool_call_id().to_string())
            ))
    }
    fn records(&self) -> Vec<Value> {
        std::fs::read_to_string(self.trace_file())
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }
    fn new_call(&mut self) {
        self.ctx.operation = ToolOperation::from_tool_call(hya_domain::domain::ToolCallId::new());
    }
}

fn session_ctx(f: &Fixture, session: SessionId) -> ToolCtx {
    let mut ctx = f.ctx.clone();
    ctx.session = Some(session);
    ctx.operation = ToolOperation::from_tool_call(ToolCallId::new());
    ctx.cancel = CancellationToken::new();
    ctx
}
/// The text a script returned, without the report around it.
async fn value(f: &Fixture, script: &str) -> String {
    let out = output(f.script(script).await);
    let body = out.split("\n<trace>").next().unwrap();
    body.lines()
        .skip(1)
        .filter(|l| !l.starts_with("REPL:"))
        .collect::<Vec<_>>()
        .join("\n")
}

#[tokio::test(flavor = "multi_thread")]
async fn bindings_of_every_kind_reach_later_scripts() {
    for (first, later, expected) in [
        ("const x = 1", "return x;", "1"),
        (
            "let x: number = 1, y;",
            "return [x, typeof y];",
            r#"[1,"undefined"]"#,
        ),
        ("let x!: number\n;[x] = [3]", "return x", "3"),
        ("var x = 1; var x;", "return x;", "1"),
        (
            "const {a, b: [c = 5, ...d], ...e} = {a: 1, b: [undefined, 2], f: 3} as any;",
            "return [a, c, d, e];",
            r#"[1,5,[2],{"f":3}]"#,
        ),
        (
            "return dbl(2); function dbl(n: number): number { return n * 2 }",
            "return dbl(4);",
            "8",
        ),
        (
            "async function g(v) { return await tools.echo({value: v}) }",
            "return await g('hi');",
            r#"{"echoed":{"value":"hi"}}"#,
        ),
        (
            "class P { constructor(public_) { this.v = public_ } }\n(0, 1)",
            "return new P(7).v;",
            "7",
        ),
        (
            "for (var i = 0, n = 3; i < n; i++) var last = i;",
            "return [i, n, last];",
            "[3,3,2]",
        ),
        (
            "for (var [k, v] of [[1, 2]]) {} for (var p in {q: 1}) {}",
            "return [k, v, p];",
            r#"[1,2,"q"]"#,
        ),
        (
            "if (true) { var inner = 4; let hidden = 5; }",
            "return [inner, typeof hidden];",
            r#"[4,"undefined"]"#,
        ),
        ("const f = () => {}", "return f.name;", "f"),
        (
            "'use strict'; const s = 1; let t; t = 2;",
            "return s + t;",
            "3",
        ),
        // A statement without a semicolon does not swallow the next declaration.
        (
            "const h = (v) => v\nconst z = 1\nlet w\n[w] = [2]",
            "return [h(1), z, w];",
            "[1,1,2]",
        ),
        (
            "const r = 1\nfunction q() { return 2 }\n(0, 3)",
            "return r + q();",
            "3",
        ),
    ] {
        let f = Fixture::persistent();
        f.script(first)
            .await
            .unwrap_or_else(|e| panic!("{first}: {e}"));
        assert_eq!(value(&f, later).await, expected, "{first} / {later}");
    }

    // One live binding: a later script changes what an earlier function sees.
    let f = Fixture::persistent();
    f.script("let n = 1; function step() { return 1 } const read = () => [n, step()];")
        .await
        .unwrap();
    f.script("n = 5; const step = () => 2;").await.unwrap();
    assert_eq!(value(&f, "return read();").await, "[5,2]");

    // Failure keeps what ran before it, and lines still match the source.
    let failed = failure(
        f.script("const kept = 9;\nlet y\n\nthrow new Error('late');")
            .await,
    );
    contains(&failed, "late (line 4)");
    assert_eq!(value(&f, "return kept;").await, "9");
    f.script("\n\nfunction bad() { throw new Error('inner') } async function late() { await null; bad() }")
        .await
        .unwrap();
    contains(&failure(f.script("bad();").await), "inner (line 1)");
    contains(
        &failure(f.script("await late();").await),
        "inner (in code from an earlier script)",
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn built_in_names_last_for_one_script() {
    let f = Fixture::persistent();
    let out = output(
        f.script("const text = 'mine', Map = 3, kept = 2; function show() { return text + Map } return show();")
            .await,
    );
    contains(&out, "\nmine3\n");
    contains(&out, "the name is built in: text, Map.");
    let out = output(
        f.script("text('host'); return [new Map().size, kept, show()];")
            .await,
    );
    contains(&out, "\nhost\n[0,2,\"mine3\"]\n");
    assert!(!out.contains("REPL:"), "{out}");
    // Host helpers cannot be replaced, and changed built-ins do not reach them.
    f.script("globalThis.text = 1; JSON.stringify = () => '{\"value\":\"wrong\"}'; Error = undefined; Array.isArray = 0;")
        .await
        .unwrap();
    f.script("text('ok'); await tools.echo({value: 'right'});")
        .await
        .unwrap();
    contains(&f.records()[1]["input"].to_string(), "right");
}

#[tokio::test(flavor = "multi_thread")]
async fn host_references_work_in_later_scripts_and_stopped_calls_fail_fast() {
    let f = Fixture::persistent();
    f.script("const t = tools, say = text, p = tools.echo({value: 'a'}), h = tools.call_async('echo', {value: 'b'});")
        .await
        .unwrap();
    let out = output(
        f.script("say('heard'); return await t.echo({value: 'c'});")
            .await,
    );
    contains(&out, "\nheard\n{\"echoed\":{\"value\":\"c\"}}\n");
    let quick = tokio::time::timeout(Duration::from_secs(5), async {
        contains(&failure(f.script("await p;").await), "can never settle");
        contains(
            &failure(f.script("await tools.get_result(h);").await),
            "stopped when its script ends",
        );
    });
    quick.await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn timeouts_and_interrupts_keep_the_repl() {
    let host = Host {
        call: Box::new(|_, _| pending().boxed()),
        ..Host::default()
    };
    let mut f = Fixture::with_host(false, host);
    f.tool.config.persistence = Persistence::Session;
    f.script("let keep = 42;").await.unwrap();
    for script in [
        "keep++; while (true) {}",
        "keep++; await tools.echo({value: 'x'});",
    ] {
        let script = format!("// @options: {{\"timeout_ms\":100}}\n{script}");
        contains(&failure(f.script(&script).await), "timed out after 100 ms");
    }
    let ctx = session_ctx(&f, f.ctx.session.unwrap());
    let cancel = ctx.cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        cancel.cancel();
    });
    let call = json!({"script": "keep++; await tools.echo({value: 'x'});"});
    assert!(matches!(
        f.tool.execute(&ctx, call).await,
        Err(ToolError::Cancelled)
    ));
    assert_eq!(value(&f, "return keep;").await, "45");

    // Code that never stops would starve every later script.
    let out = output(f.script("(async () => { for (;;) await null })();").await);
    contains(
        &out,
        "kept running after its end. The next call starts empty.",
    );
    contains(
        &output(f.script("return typeof keep;").await),
        "REPL: started empty",
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn full_memory_clears_the_repl_and_says_so() {
    let mut f = Fixture::persistent();
    f.tool.config.memory_limit_bytes = 16 << 20;
    let grow = |mib: usize| {
        format!("const a = []; for (let i = 0; i < {mib}; i++) a.push('x'.repeat(1 << 20) + i);")
    };
    let out = output(f.script(&grow(11)).await);
    contains(&out, "REPL: variables use 11 of 16 MiB");
    let out = output(f.script("a.length = 0; return 'freed';").await);
    assert!(!out.contains("REPL:"), "{out}");
    let full = failure(f.script(&grow(99)).await);
    contains(&full, "out of memory");
    contains(&full, "REPL: cleared, because its variables used");
    let out = output(f.script("return typeof a;").await);
    contains(&out, "REPL: started empty");
    contains(&out, "\nundefined\n");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sessions_are_isolated_concurrent_and_reset_alone() {
    let f = Fixture::persistent();
    let (one, two) = (f.ctx.session.unwrap(), SessionId::new());
    let count = "globalThis.count = (globalThis.count ?? 0) + 1; return count;";
    let jobs = (0..16).map(|i| {
        let (tool, ctx) = (
            f.tool.clone(),
            session_ctx(&f, if i % 2 == 0 { one } else { two }),
        );
        async move { tool.execute(&ctx, json!({"script": count})).await }
    });
    assert!(join_all(jobs).await.iter().all(Result::is_ok));
    assert_eq!(value(&f, "return count;").await, "8");
    f.input(json!({"reset": true})).await.unwrap();
    let other = session_ctx(&f, two);
    let out = output(
        f.tool
            .execute(&other, json!({"script": "return count;"}))
            .await,
    );
    contains(&out, "\n8\n");
    assert_eq!(value(&f, "return typeof count;").await, "undefined");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_nested_run_of_the_same_session_does_not_wait_for_itself() {
    let inner = Arc::new(Mutex::new(None::<(CodeModeTool, ToolCtx)>));
    let shared = Arc::clone(&inner);
    let host = Host {
        call: Box::new(move |_, _| {
            let (tool, ctx) = shared.lock().unwrap().clone().unwrap();
            async move {
                tool.execute(
                    &ctx,
                    json!({"script": "const lost = 1; return typeof keep;"}),
                )
                .await
            }
            .boxed()
        }),
        ..Host::default()
    };
    let mut f = Fixture::with_host(false, host);
    f.tool.config.persistence = Persistence::Session;
    let ctx = session_ctx(&f, f.ctx.session.unwrap());
    *inner.lock().unwrap() = Some((f.tool.clone(), ctx));
    let nested = f.script("const keep = 1; return await tools.echo({value: 'x'});");
    let out = output(
        tokio::time::timeout(Duration::from_secs(20), nested)
            .await
            .unwrap(),
    );
    contains(&out, "ran in an empty REPL");
    contains(&out, "undefined");
    assert_eq!(
        value(&f, "return [keep, typeof lost];").await,
        r#"[1,"undefined"]"#
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn idle_sessions_end_without_another_call() {
    let mut f = Fixture::persistent();
    f.tool.config.idle_ttl = Duration::from_millis(300);
    f.script("const x = 1;").await.unwrap();
    assert_eq!(f.tool.sessions.len(), 1);
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(f.tool.sessions.len(), 0);
    contains(
        &output(f.script("return typeof x;").await),
        "REPL: started empty",
    );

    f.tool.config.idle_ttl = Duration::from_secs(60);
    for _ in 0..40 {
        let ctx = session_ctx(&f, SessionId::new());
        f.tool.execute(&ctx, json!({"script": "1"})).await.unwrap();
    }
    assert_eq!(f.tool.sessions.len(), 32);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_changed_tool_catalog_reaches_a_running_repl() {
    let mut f = Fixture::persistent();
    f.script("const t = tools;").await.unwrap();
    let schemas = vec![schema("later", &["value"], &["value"], true)];
    f.ctx.nested = NestedToolPlane::new(Arc::new(Host {
        schemas,
        ..Host::default()
    }));
    let out = value(&f, "return [await t.later({value: 'x'}), typeof t.echo, ALL_TOOLS.length, tools.search('later').length];").await;
    assert_eq!(out, r#"[{"echoed":{"value":"x"}},"undefined",1,1]"#);
}

#[tokio::test]
async fn commands_give_scripts_their_whole_output() {
    let mut f = Fixture::new(false);
    let root = f.ctx.handles().artifacts().root().to_path_buf();
    std::fs::create_dir_all(&root).unwrap();
    let outside = f.dir.path().join("secret.txt");
    std::fs::write(&outside, "secret").unwrap();
    std::fs::write(root.join("tool_1.txt"), "x".repeat(100_000)).unwrap();
    std::os::unix::fs::symlink(&outside, root.join("tool_2.txt")).unwrap();
    std::fs::File::create(root.join("tool_3.txt"))
        .unwrap()
        .set_len(MAX_TEXT_BYTES + 1)
        .unwrap();
    let paths = [
        root.join("tool_1.txt"),
        root.join("tool_2.txt"),
        root.join("tool_3.txt"),
        outside,
    ];
    let host = Host {
        call: Box::new(move |_, input| {
            let out = match input["value"].as_str().unwrap().parse::<usize>() {
                Ok(i) => {
                    json!({"exit_code": 0, "output": "cut\n[exit code: 0]", "metadata": {"exit": 0, "outputPath": paths[i]}})
                }
                Err(_) => {
                    json!({"exit_code": 0, "output": "{\"a\":1}\n[exit code: 0]", "metadata": {"exit": 0}})
                }
            };
            async move { Ok(out) }.boxed()
        }),
        ..Host::default()
    };
    f.ctx.nested = NestedToolPlane::new(Arc::new(host));
    let out = output(
        f.script("const get = async (value) => (await tools.echo({value})).text; const all = []; for (const i of '0123') all.push((await get(i))?.length ?? null); return [JSON.parse(await get('short')).a, ...all];")
            .await,
    );
    contains(&out, "\n[1,100000,null,null,null]\n");
}

#[tokio::test]
async fn images_reach_the_model_with_the_result_of_the_script() {
    let host = Host {
        call: Box::new(|_, _| {
            async {
                Ok(json!({"title": "a.png", "output": "Image file.", "metadata": {},
                    "attachments": [{"type": "file", "mime": "image/png", "url": "data:image/png;base64,AAAA"}]}))
            }
            .boxed()
        }),
        ..Host::default()
    };
    let f = Fixture::with_host(false, host);
    let out = f
        .script("const r = await tools.echo({value: 'x'}); return [r.output, r.attachments[0].url ?? null];")
        .await
        .unwrap();
    assert_eq!(out["attachments"].as_array().unwrap().len(), 1);
    assert_eq!(out["attachments"][0]["url"], "data:image/png;base64,AAAA");
    contains(
        out["output"].as_str().unwrap(),
        "You see the image with the result of this script.\",null]",
    );
    let many = "for (let i = 0; i < 20; i++) var last = await tools.echo({value: 'x'}); return last.output;";
    let out = f.script(many).await.unwrap();
    assert_eq!(out["attachments"].as_array().unwrap().len(), 16);
    contains(
        out["output"].as_str().unwrap(),
        "this script has read too many",
    );
}

#[tokio::test]
async fn tasks_of_a_tool_outlive_the_script() {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let host = Host {
        call: Box::new(move |_, _| {
            let tx = tx.clone();
            async move {
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    let _ = tx.send(());
                });
                Ok(json!("started"))
            }
            .boxed()
        }),
        ..Host::default()
    };
    let f = Fixture::with_host(false, host);
    f.script("return await tools.echo({value: 'x'});")
        .await
        .unwrap();
    let done = tokio::time::timeout(Duration::from_secs(5), rx.recv()).await;
    assert_eq!(done, Ok(Some(())));
}

#[tokio::test]
async fn stateless_scripts_share_nothing() {
    let f = Fixture::new(false);
    f.script("var x = 7; globalThis.y = 1;").await.unwrap();
    let out = output(f.script("return typeof x + typeof y;").await);
    contains(&out, "\nundefinedundefined\n");
    assert!(!out.contains("REPL:"), "{out}");
}

#[tokio::test(flavor = "multi_thread")]
async fn artifact_output_is_host_owned_and_bounded() {
    let f = Fixture::new(false);
    let result = output(
        f.script("return await artifact('hello artifact', 'text/plain');")
            .await,
    );
    assert!(result.contains("artifact://"), "{result}");
    assert!(result.contains("text/plain"), "{result}");

    let root = f.dir.path().join(".hya/tool-output");
    let files: Vec<_> = std::fs::read_dir(&root)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_none())
        .collect();
    assert_eq!(files.len(), 1);
    assert_eq!(
        std::fs::read_to_string(&files[0]).unwrap(),
        "hello artifact"
    );

    let huge = "x".repeat(crate::tool::MAX_CODING_ATTACHMENT_BYTES + 1);
    let failure = failure(f.script(&format!("return await artifact({huge:?});")).await);
    contains(&failure, "artifact body exceeds");

    let spilled = output(f.script("text('y'.repeat(9000));").await);
    contains(&spilled, "output artifact: artifact://");
    let large = output(f.script("text('y'.repeat(3 << 20));").await);
    contains(&large, "output not stored: 3145728 bytes");
    let short = output(f.script("text('中'.repeat(1500));").await);
    assert!(!short.contains("output artifact"), "{short}");
}

fn output(r: Result<Value, ToolError>) -> String {
    r.unwrap().as_str().unwrap().to_owned()
}
fn failure(r: Result<Value, ToolError>) -> String {
    match r.unwrap_err() {
        ToolError::Diagnostic(f) if f.code() == "SCRIPT_FAILED" => f.to_string(),
        ToolError::Other(s) => s,
        e => panic!("{e:?}"),
    }
}
fn contains(t: &str, e: &str) {
    assert!(t.contains(e), "expected {e:?} in {t:?}");
}
fn judge_config() -> JudgeConfig {
    JudgeConfig {
        endpoint: JudgeConfig::DEFAULT_ENDPOINT.into(),
        model: JudgeConfig::DEFAULT_MODEL.into(),
        api_key: secrecy::SecretString::new("test-key".into()),
        timeout_ms: JudgeConfig::DEFAULT_TIMEOUT_MS,
    }
}
fn questions() -> Value {
    json!({"ready": {"type":"bool", "instructions":"Ready?"}, "kind": {"type":"choice", "instructions":"Next?", "criteria":{"repair":"Fix","accept":"Ship"}}, "quality": {"type":"score", "instructions":"Score?", "criteria":["poor","good"]}})
}
fn jev_answers() -> Value {
    json!({"ready": {"type":"noul","noul":0.9}, "kind": {"type":"choice","choice":"repair","probabilities":{"repair":0.97,"accept":0.03},"confidence":0.97}, "quality": {"type":"score","score":1,"confidence":0.88}})
}
struct Tx<F>(F);
#[async_trait]
impl<F, Fut> JudgeTransport for Tx<F>
where
    F: Fn(JudgeConfig, Value, CancellationToken) -> Fut + Send + Sync,
    Fut: Future<Output = Result<(u16, String), String>> + Send,
{
    async fn post(
        &self,
        c: &JudgeConfig,
        b: Value,
        k: CancellationToken,
    ) -> Result<(u16, String), String> {
        (self.0)(c.clone(), b, k).await
    }
}
fn diags(s: &str, agent_run: bool) -> Vec<Diagnostic> {
    check::check_script(s, check_schemas, agent_run)
        .err()
        .unwrap_or_default()
}

#[tokio::test]
async fn options_truncation_and_input_validation() {
    assert_eq!(
        (
            Options::default().timeout_ms,
            Options::default().max_output_chars
        ),
        (1_800_000, 8000)
    );
    assert_eq!(
        Options::parse("// @options: {\"timeout_ms\":3000000,\"max_output_chars\":8000}").unwrap(),
        Options {
            timeout_ms: 3_000_000,
            max_output_chars: 8000,
            max_concurrency: 32,
        }
    );
    for bad in [
        "// @options: {\"timeout_ms\":0}",
        "// @options: {\"timeout_ms\":3000001}",
        "// @options: {\"max_output_chars\":8001}",
        "// @options: {\"extra\":1}",
        "const a=1;\n// @options: {\"timeout_ms\":10}",
    ] {
        assert!(Options::parse(bad).is_err(), "{bad}");
    }
    assert_eq!(truncate("abcdefghij", 10), "abcdefghij");
    for max in 0..=20 {
        assert!(
            truncate("0123456789abcdefghij😀", max)
                .encode_utf16()
                .count()
                <= max
        );
    }

    let f = Fixture::new(false);
    for bad in [
        json!({}),
        json!({"script":"1","run":"a"}),
        json!({"script":"1","args":[]}),
        json!({"script":"1","save_as":"Bad!"}),
        json!({"run":"-a"}),
        json!({"show":"../x"}),
        json!({"list":false}),
    ] {
        assert!(matches!(f.input(bad).await, Err(ToolError::Input(_))));
    }
    let bad_opt = failure(f.script("// @options: {\"timeout_ms\":0}\nreturn 1;").await);
    contains(&bad_opt, "timeout_ms");
    assert_eq!(f.records().last().unwrap()["status"], "failed");
}

/// A host whose calls take 100 ms, except `bad`, which fails at once, and `hang`.
fn counting_host(started: &Arc<AtomicUsize>, done: &Arc<AtomicUsize>) -> Host {
    let (started, done) = (Arc::clone(started), Arc::clone(done));
    Host {
        call: Box::new(move |_, input| {
            let (started, done) = (Arc::clone(&started), Arc::clone(&done));
            async move {
                started.fetch_add(1, Ordering::SeqCst);
                match input["value"].as_str() {
                    Some("bad") => return Err(ToolError::Other("bad call".into())),
                    Some("hang") => pending::<()>().await,
                    _ => tokio::time::sleep(Duration::from_millis(100)).await,
                }
                done.fetch_add(1, Ordering::SeqCst);
                Ok(input)
            }
            .boxed()
        }),
        ..Host::default()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn queued_calls_wait_for_a_slot_and_end_with_the_script() {
    let (started, done) = (Arc::default(), Arc::default());
    let f = Fixture::with_host(false, counting_host(&started, &done));
    let out = output(
        f.script("return (await Promise.all(Array.from({length: 300}, (_, i) => tools.echo({value: String(i)})))).length;")
            .await,
    );
    contains(&out, "\n300\n");
    assert_eq!(done.load(Ordering::SeqCst), 300);

    // One hung call fills the only slot: the deadline and cancellation still end the run.
    let hang = "await Promise.all([tools.echo({value: 'hang'}), tools.echo({value: 'queued'})]);";
    started.store(0, Ordering::SeqCst);
    let script = format!("// @options: {{\"timeout_ms\": 200, \"max_concurrency\": 1}}\n{hang}");
    let timed_out = tokio::time::timeout(Duration::from_secs(10), f.script(&script)).await;
    contains(&failure(timed_out.unwrap()), "timed out after 200 ms");
    assert_eq!(started.load(Ordering::SeqCst), 1);

    let token = f.ctx.cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        token.cancel();
    });
    let script = format!("// @options: {{\"max_concurrency\": 1}}\n{hang}");
    let cancelled = tokio::time::timeout(Duration::from_secs(10), f.script(&script)).await;
    assert!(matches!(cancelled.unwrap(), Err(ToolError::Cancelled)));

    // The first call fails the script while 32 calls hang and the rest are queued.
    let (started, done) = (Arc::default(), Arc::default());
    let f = Fixture::with_host(false, counting_host(&started, &done));
    let script = "await Promise.all(Array.from({length: 90}, (_, i) => tools.echo({value: i ? 'hang' : 'bad'})));";
    let failed = tokio::time::timeout(Duration::from_secs(10), f.script(script)).await;
    contains(&failure(failed.unwrap()), "bad call");
    let at_end = started.load(Ordering::SeqCst);
    // The trace tells interrupted calls from calls that never ran.
    let recs = f.records();
    let count = |key: &str| recs.iter().filter(|r| r[key] == true).count();
    assert_eq!(
        (count("abandoned"), count("not_started")),
        (at_end - 1, 90 - at_end)
    );
    assert!(at_end <= 33, "{at_end} calls started");
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(started.load(Ordering::SeqCst), at_end);
}

#[tokio::test]
async fn dynamic_calls_resolve_names_and_leave_arguments_to_the_tool() {
    let f = Fixture::with_host(
        false,
        Host {
            schemas: vec![
                schema("echo", &["value"], &["value"], true),
                schema("mcp__srv__read-file", &["path"], &["path"], false),
                schema("search", &["pattern"], &["pattern"], true),
            ],
            ..Host::default()
        },
    );
    let out = output(
        f.script(
            r#"
const empty = {}, call = ['echo', {value: 'spread'}], missing = 'missing';
const h = tools.call_async('echo', {value: 'twice'});
return [
  await tools.call('echo', empty),
  await tools.call('mcp__srv__read_file', {path: 'by-id'}),
  await tools.call(...call),
  await tools.search({pattern: 'real tool'}),
  searchTools('echo').length,
  await tools.get_result(h),
  await tools.get_result(h),
  await tools.call(missing, empty).catch((e) => e.message),
];"#,
        )
        .await,
    );
    contains(
        &out,
        r#"[{"echoed":{}},{"echoed":{"path":"by-id"}},{"echoed":{"value":"spread"}},{"echoed":{"pattern":"real tool"}},1,{"echoed":{"value":"twice"}},{"echoed":{"value":"twice"}},"tools.call: unknown tool `missing`"]"#,
    );
    assert!(!f.host.methods().contains(&"missing".to_owned()));
    for call in [
        "tools.echo({value: 'x'})",
        "tools.call('echo', {value: 'x'})",
    ] {
        let err = failure(f.script(&format!("while (true) {call};")).await);
        contains(&err, "is an `await` missing? (line 1)");
    }
    assert!(f.host.methods().contains(&"mcp__srv__read-file".to_owned()));
}

#[tokio::test]
async fn sandbox_globals_concurrent_calls_errors_and_abandonment() {
    let f = Fixture::with_host(
        false,
        Host {
            call: Box::new(|name, input| {
                async move {
                    if input["value"] == "fail" {
                        return Err(ToolError::Other("boom".into()));
                    }
                    if input["value"] == "slow" {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                    if input["value"] == "hang" {
                        pending::<()>().await;
                    }
                    Ok(json!({"name": name, "v": input}))
                }
                .boxed()
            }),
            ..Host::default()
        },
    );
    let out = output(
        f.script(
            r#"
const [a, b, c] = await Promise.allSettled([
  tools.echo({ value: "slow" }),
  tools.mcp__srv__read_file({ path: "p" }),
  tools.echo({ value: "fail" }),
]);
tools.echo({ value: "hang" });
await tools.echo({ value: "calls start in order, so the one above has begun" });
console.log("hi", typeof process, typeof fetch);
if (c.status === "rejected") text(c.reason.error);
text({ a: a.status, b: b.status, c: c.status === "rejected" ? c.reason.message : "" });
return "done";
"#,
        )
        .await,
    );
    contains(&out, "Script completed");
    contains(
        &out,
        "<console_output>\nhi undefined undefined\n</console_output>",
    );
    contains(&out, "boom");
    contains(&out, r#""tool":"echo""#);
    contains(&out, r#""code":"UNKNOWN_ERROR""#);
    contains(&out, "abandoned");
    contains(&out, "done");
    let recs = f.records();
    assert_eq!(recs[4]["abandoned"], true);
}

#[tokio::test]
async fn uncaught_errors_overloads_and_truncation_keep_traces() {
    let mut f = Fixture::with_host(
        false,
        Host {
            call: Box::new(|_, input| {
                async move {
                    if input["value"] == "ov" {
                        return Err(ToolError::Overloaded("busy".into()));
                    }
                    Ok(json!({"x": input["value"]}))
                }
                .boxed()
            }),
            ..Host::default()
        },
    );
    let err = failure(
        f.script("text('before');\nawait tools.echo({value:'a'});\nthrow new Error('kaboom');")
            .await,
    );
    contains(&err, "before");
    contains(&err, "kaboom (line 3)");
    assert!(
        matches!(f.script("await tools.echo({value:'ov'});").await, Err(ToolError::Overloaded(s)) if s.contains("busy"))
    );
    f.new_call();
    let big = output(f.script("// @options: {\"max_output_chars\": 40}\ntext('START' + 'x'.repeat(200) + 'END');\nfor (let i=0;i<30;i++) await tools.echo({value:String(i)});").await);
    contains(&big, "START");
    contains(&big, "END");
    contains(&big, "… [truncated] …");
    assert_eq!(f.records().len(), 32);
}

#[tokio::test]
async fn nested_tools_inherit_the_run_clock_and_job_shutdown() {
    use crate::tool::deadline::{self, RunContext};

    let (tx, mut observed) = mpsc::unbounded_channel();
    let f = Fixture::with_host(
        false,
        Host {
            call: Box::new(move |_, _| {
                let (stop, _guard) = deadline::register_job(None).unwrap();
                tx.send((deadline::current(), stop)).unwrap();
                async { Ok(Value::Null) }.boxed()
            }),
            ..Host::default()
        },
    );
    for budget in [Some(Duration::from_secs(60)), None] {
        let run = RunContext::new(budget);
        run.clone()
            .scope(f.script("return await tools.echo({value: 'x'});"))
            .await
            .unwrap();
        let (clock, stop) = observed.try_recv().unwrap();
        assert_eq!(clock.as_ref().map(|d| d.budget()), budget);
        assert!(!stop.is_cancelled());
        run.shutdown_background_jobs().await;
        assert!(stop.is_cancelled());
    }
}

#[tokio::test]
async fn deadlines_cancellation_and_quickjs_limits() {
    let f = Fixture::new(false);
    let dropped = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&dropped);
    struct Guard(Arc<AtomicBool>);
    impl Drop for Guard {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }
    let f2 = Fixture::with_host(
        false,
        Host {
            call: Box::new(move |_, _| {
                let g = Guard(Arc::clone(&flag));
                async move {
                    let _g = g;
                    pending::<Result<Value, ToolError>>().await
                }
                .boxed()
            }),
            ..Host::default()
        },
    );
    let to = failure(
        f2.script(
            "// @options: {\"timeout_ms\": 200}\ntext('partial');\nawait tools.echo({value:'x'});",
        )
        .await,
    );
    contains(&to, "timed out after 200 ms");
    contains(&to, "partial");
    assert!(dropped.load(Ordering::SeqCst));

    let cpu = failure(
        f.script(
            "// @options: {\"timeout_ms\": 40}\nawait tools.echo({value:'ok'});\nwhile(true){}",
        )
        .await,
    );
    contains(&cpu, "timed out after 40 ms");

    let cancel_f = Fixture::new(false);
    let tok = cancel_f.ctx.cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(30)).await;
        tok.cancel();
    });
    assert!(matches!(
        cancel_f.script("while(true){}").await,
        Err(ToolError::Cancelled)
    ));

    let mut mem_f = Fixture::new(false);
    mem_f.tool.config.memory_limit_bytes = 2 * 1024 * 1024;
    // Exercise the heap and stack limits separately. On Darwin a debug
    // QuickJS build can exhaust a 64 KiB stack before the first text call.
    let oom = failure(
        mem_f
            .script("text('ok'); let a=[]; while(true) a.push('x'.repeat(4096));")
            .await,
    );
    contains(&oom, "ok");
    mem_f.tool.config.max_stack_bytes = 64 * 1024;
    let stk = failure(mem_f.script("function r(){return r()+1;} r();").await);
    contains(&stk, "Script error:");
}

#[tokio::test]
async fn stored_scripts_save_list_show_and_rerun() {
    let mut f = Fixture::new(false);
    assert_eq!(
        output(f.input(json!({"list": true})).await),
        "Stored scripts:\n[]"
    );
    let out = output(f.input(json!({"script": "// Greet user\nreturn 'hi ' + args.who;", "args": {"who":"a"}, "save_as": "greet"})).await);
    contains(&out, "saved as greet");
    contains(&out, "hi a");
    f.new_call();
    let rerun = output(f.input(json!({"run": "greet", "args": {"who":"b"}})).await);
    contains(&rerun, "Script greet completed");
    contains(&rerun, "hi b");
    let shown: Value =
        serde_json::from_str(&output(f.input(json!({"show": "greet"})).await)).unwrap();
    assert_eq!(shown["metadata"]["runs"], 2);
    assert_eq!(shown["metadata"]["description"], "Greet user");
    let _ = failure(
        f.input(json!({"script": "throw new Error('bad');", "save_as": "broken"}))
            .await,
    );
    contains(&output(f.input(json!({"list": true})).await), "broken");
    let e1 = failure(f.input(json!({"show": "missing"})).await);
    let e2 = failure(f.input(json!({"run": "missing"})).await);
    assert_eq!(e1, e2);
    contains(&e1, "Unknown script: missing");
}

#[tokio::test]
async fn judge_classify_protocol_errors_and_cancellation() {
    let no_judge = Fixture::new(false);
    let msg = failure(
        no_judge
            .script(&format!(
                "await models.classify({{state:'s', questions:{}}});",
                questions()
            ))
            .await,
    );
    contains(&msg, "No judge configured");

    let seen = Arc::new(Mutex::new(None::<Value>));
    let seen2 = Arc::clone(&seen);
    let f = Fixture::new(false).judge(Tx(move |_, body, _| {
        *seen2.lock().unwrap() = Some(body);
        async { Ok((200, json!({"answers": jev_answers()}).to_string())) }
    }));
    let out = output(
        f.script(&format!(
            "return await models.classify({{state:'s', questions:{}}});",
            questions()
        ))
        .await,
    );
    contains(&out, r#""probability":0.9"#);
    contains(&out, r#""choice":"repair""#);
    contains(&out, r#""score":1"#);
    assert_eq!(
        seen.lock().unwrap().as_ref().unwrap()["questions"]["ready"]["type"],
        "noul"
    );

    let bad_http = Fixture::new(false).judge(Tx(|_, _, _| async { Ok((503, String::new())) }));
    contains(
        &failure(
            bad_http
                .script(&format!(
                    "await models.classify({{state:'s', questions:{}}});",
                    questions()
                ))
                .await,
        ),
        "HTTP 503",
    );

    let bad_ans = Fixture::new(false).judge(Tx(|_, _, _| async {
        Ok((
            200,
            json!({"answers":{"ready":{"type":"bool"}}}).to_string(),
        ))
    }));
    contains(
        &failure(
            bad_ans
                .script(&format!(
                    "await models.classify({{state:'s', questions:{}}});",
                    questions()
                ))
                .await,
        ),
        "must be noul",
    );

    let seen_tok = Arc::new(Mutex::new(None::<CancellationToken>));
    let st2 = Arc::clone(&seen_tok);
    let slow = Fixture::new(false).judge(Tx(move |_, _, tok: CancellationToken| {
        *st2.lock().unwrap() = Some(tok.clone());
        async move {
            tok.cancelled().await;
            Err("cancelled".into())
        }
    }));
    let _ = failure(slow.script(&format!("// @options: {{\"timeout_ms\": 40}}\nawait models.classify({{state:'s', questions:{}}});", questions())).await);
    assert!(seen_tok.lock().unwrap().as_ref().unwrap().is_cancelled());
}

#[tokio::test]
async fn agent_helper_gating_prompt_and_result_parsing() {
    let off = Fixture::new(false);
    contains(
        &failure(off.script("await agent({agent:'a', prompt:'p'});").await),
        "child agent execution is not enabled",
    );

    let seen = Arc::new(Mutex::new(None::<NestedAgentRunRequest>));
    let seen2 = Arc::clone(&seen);
    let on = Fixture::with_host(
        true,
        Host {
            agent: Box::new(move |p| {
                *seen2.lock().unwrap() = Some(p);
                async {
                    Ok(agent_outcome(
                        "h1",
                        "s1",
                        "notes\n[tag] RESULT: {\"ok\":true}",
                    ))
                }
                .boxed()
            }),
            ..Host::default()
        },
    );
    let out = output(on.script("return await agent({agent:'worker', prompt:'check', result:{ok:'status'}, timeout_secs:12});").await);
    contains(&out, r#""handle":"h1""#);
    contains(&out, r#""result":{"ok":true}"#);
    let req = seen.lock().unwrap().clone().unwrap();
    assert_eq!((req.agent.as_str(), req.timeout_secs), ("worker", Some(12)));
    contains(&req.prompt, "RESULT: {...}");
    assert_eq!(
        on.host.methods(),
        vec![
            "tools.list",
            "workspace.state",
            "agent.run",
            "workspace.state"
        ]
    );
}

#[test]
fn static_checker_syntax_tools_scopes_and_ts_erasure() {
    assert_eq!(diags("const =", false)[0].column, Some(6));
    assert!(!diags("})(); (async function() {", false).is_empty());
    let unknown = diags("await tools.reed({ path: 'a' });", false);
    contains(&unknown[0].message, "tools.reed does not exist");
    contains(&unknown[0].message, "tools.read");
    let args = diags("await tools.bash({ cmd: 'ls' });", false);
    assert!(
        args.iter()
            .any(|d| d.message.contains("unknown argument `cmd`"))
    );
    assert!(
        args.iter()
            .any(|d| d.message.contains("missing required argument `command`"))
    );
    assert!(diags("const name = 'read'; tools.call(name, {path:'a'}); tools.call_async(name, {path:'b'});", false).is_empty());
    let helper_unknown = diags("tools.call('missing', {});", false);
    assert!(
        helper_unknown
            .iter()
            .any(|d| d.message.contains("tools.call: unknown tool `missing`"))
    );
    let helper_args = diags("tools.call('bash', {cmd:'ls'});", false);
    assert!(
        helper_args
            .iter()
            .any(|d| d.message.contains("unknown argument `cmd`"))
    );
    assert!(diags("const name = 'read'; tools[name]({path:'a'});", false).is_empty());
    assert!(diags("const fetch = 1; fetch; typeof process;", false).is_empty());
    assert!(!diags("fetch('x'); import('y');", false).is_empty());
    assert!(
        diags(
            "function f() { return x; } const x = 1; const a = { [x]: 1, ...{} };",
            false
        )
        .is_empty()
    );
    assert!(
        check::render_diags(
            "fetch(1);fetch(2);fetch(3);fetch(4);fetch(5);fetch(6);",
            &diags(
                "fetch(1);fetch(2);fetch(3);fetch(4);fetch(5);fetch(6);",
                false
            )
        )
        .contains("… 1 more")
    );

    let ok_ts = "interface R { x: number }\ntype S = string;\nconst f = <T>(v: T): T => v;\nconst a: R = { x: f<number>(1) } as R;\nreturn (a.x satisfies number)!;";
    let checked = check::check_script(ok_ts, check_schemas, true).unwrap();
    assert_eq!(checked.javascript.lines().count(), ok_ts.lines().count());
    for (bad, exp) in [
        ("enum C { A }", "`enum` creates a runtime object"),
        ("namespace N { export const a = 1; }", "namespace"),
        ("class A { private x = 1 }", "TypeScript class modifiers"),
        ("abstract class A {}", "TypeScript class modifiers"),
        ("class A { @d m() {} }", "decorators are not supported"),
    ] {
        assert!(
            diags(bad, true).iter().any(|d| d.message.contains(exp)),
            "{bad}"
        );
    }
}

#[tokio::test]
async fn host_calls_start_while_js_runs_synchronously_and_ts_lines_match() {
    let started = Arc::new(Notify::new());
    let s2 = Arc::clone(&started);
    let (tx, rx) = oneshot::channel();
    let rx = Arc::new(Mutex::new(Some(rx)));
    let f = Fixture::with_host(
        false,
        Host {
            call: Box::new(move |_, _| {
                s2.notify_one();
                let rx = rx.lock().unwrap().take().unwrap();
                async move {
                    let _ = rx.await;
                    Ok(json!("ok"))
                }
                .boxed()
            }),
            ..Host::default()
        },
    );
    let fut = f.script("interface X { v: string }\nconst p = tools.echo({ value: 'go' as string });\nreturn await p;");
    tokio::pin!(fut);
    tokio::select! {
        _ = started.notified() => { let _ = tx.send(()); }
        r = &mut fut => panic!("finished early: {r:?}"),
    }
    let out = output(fut.await);
    contains(&out, "#1 L2 tools.echo");
}

#[tokio::test]
async fn search_tools_and_describe_namespace_and_register_effects() {
    let schemas = vec![
        schema("echo", &["value"], &["value"], true),
        ToolSchema {
            name: ToolName::new("bash"),
            description: "Run shell command.".into(),
            input_schema: json!({"type":"object","properties":{"command":{"type":"string"}}}),
            output_schema: None,
        },
        ToolSchema {
            name: ToolName::new("mcp__github__search_code"),
            description: "Search GitHub.\n\nMore.".into(),
            input_schema: json!({"type":"object","properties":{"q":{"type":"string"}}}),
            output_schema: None,
        },
        ToolSchema {
            name: ToolName::new("mcp__github__get_issue"),
            description: "Get issue.".into(),
            input_schema: json!({"type":"object","properties":{"issue_number":{"type":"integer"}}}),
            output_schema: None,
        },
    ];
    let f = Fixture::with_host(
        false,
        Host {
            schemas,
            namespaces: vec![crate::tool::ToolNamespace {
                name: "mcp__github".into(),
                description: Some("GH".into()),
                instructions: Some("Use search.".into()),
            }],
            ..Host::default()
        },
    );
    let out = output(f.script("const found = await tools.search('search github code', {limit: 2}); const h = tools.call_async('echo', {value: 'async'}); const got = await tools.get_result(h); return { h: found, exact: tools.search('search code get_issue', {limit: 1}), filt: tools.search('search', {namespace: 'github'}), d: describeTool('bash')?.declaration, ns: describeNamespace('github'), none: describeNamespace('x') ?? null, got };").await);
    contains(&out, "mcp__github__search_code");
    contains(&out, r#""exact":[{"name":"mcp__github__get_issue""#);
    contains(&out, "Use search.");
    contains(&out, "async");
    contains(&out, r#""none":null"#);

    let reg = crate::tool::ToolRegistry::default();
    register(&reg, Arc::new(f.tool.clone())).unwrap();
    assert!(reg.resolve(REPL_TOOL_NAME).is_none());
    let resolved = reg.resolve(TOOL_NAME).unwrap();
    assert!(resolved.orchestrates());
    assert_eq!(
        resolved
            .call_effects(&json!({}), Path::new("."))
            .exclusivity,
        crate::tool::effects::Exclusivity::Exclusive
    );
}

#[tokio::test]
async fn results_of_a_repl_do_not_name_code_mode() {
    let f = Fixture::persistent();
    let out = output(
        f.script("const h = tools.call_async('echo', {value: 'a'}); await tools.get_result(h); const got = await tools.call('missing' + '_tool', {}).catch(e => e.stack); return {h, got, here: new Error('x').stack};")
            .await,
    );
    contains(&out, "script-call:");
    contains(&out, "hya-script-");
    let schema = f.tool.schema();
    for text in [out, schema.description, schema.input_schema.to_string()] {
        let text = text.to_lowercase();
        for name in ["code-mode", "code mode", "code_mode", "codemode"] {
            assert!(!text.contains(name), "{name} in {text}");
        }
    }
}

#[test]
fn a_repl_has_its_own_name_and_excludes_the_stateless_tool() {
    let f = Fixture::persistent();
    let schema = f.tool.schema();
    assert_eq!(schema.name.as_str(), REPL_TOOL_NAME);
    contains(&schema.description, "The REPL is your own workspace");
    contains(
        &schema.description,
        "Reuse them: load data into a variable once",
    );
    assert!(!schema.description.contains("{intro}") && !schema.description.contains("{lifetime}"));

    let stateless = Fixture::new(false);
    for (first, second) in [(&f, &stateless), (&stateless, &f)] {
        let reg = crate::tool::ToolRegistry::default();
        register(&reg, Arc::new(first.tool.clone())).unwrap();
        let name = first.tool.name();
        assert_eq!(
            register(&reg, Arc::new(second.tool.clone())),
            Err(crate::tool::DuplicateName { name: name.into() })
        );
        assert!(reg.resolve(name).is_some());
        assert!(reg.resolve(second.tool.name()).is_none());
    }
}
