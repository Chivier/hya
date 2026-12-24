//! Several providers of one tool name: which one serves, and when the next takes over.
use super::*;
use crate::engine::engine::fixture::{self, TestTurn as _};
use crate::engine::{RuntimeSourceExport, RuntimeSourceId, RuntimeSourceOwner, SessionEngine};
use crate::provider_test_support::{FakeProvider, FakeStep};
use crate::tool::{
    Decision, NamedTool, PermissionPlane, PermissionPolicy, Tool, ToolCtx, ToolError,
    ToolPermission, ToolRegistrySnapshot,
};
use hya_domain::domain::tool_error::{FailureKind, ToolFailure};
use hya_domain::domain::{Event, ToolSchema};
use serde_json::{Value, json};
use std::sync::{Mutex, Weak};

/// What a provider does with a call that it was given.
#[derive(Clone, Copy, Debug)]
enum Run {
    Answer,
    Fail,
    Timeout,
    Crash,
    Cancel,
    /// Delegate to the next layer.
    Next,
    /// Put the other provider first, then answer.
    Reorder,
}

struct Peek {
    provider: &'static str,
    run: Run,
    runs: AtomicUsize,
    /// How many more times the provider is ready. Afterwards it cannot start.
    ready: AtomicUsize,
    engine: Mutex<Weak<SessionEngine>>,
}

impl Peek {
    fn new(provider: &'static str, run: Run, ready: usize) -> Arc<Self> {
        Arc::new(Self {
            provider,
            run,
            runs: AtomicUsize::new(0),
            ready: AtomicUsize::new(ready),
            engine: Mutex::default(),
        })
    }
    fn runs(&self) -> usize {
        self.runs.load(Ordering::SeqCst)
    }
}

impl Tool for Peek {
    fn name(&self) -> &str {
        "peek"
    }
    fn schema(&self) -> ToolSchema {
        crate::tool::tool::obj_schema("peek", self.provider, json!({}), &[])
    }
    fn ready(&self) -> BoxFuture<'_, Result<(), ToolError>> {
        Box::pin(async {
            let take = |n: usize| n.checked_sub(1);
            let left = self
                .ready
                .try_update(Ordering::SeqCst, Ordering::SeqCst, take);
            left.map(drop)
                .map_err(|_| ToolError::Other("cannot start".into()))
        })
    }
    fn execute<'a>(
        &'a self,
        ctx: &'a ToolCtx,
        input: Value,
    ) -> BoxFuture<'a, Result<Value, ToolError>> {
        Box::pin(async move {
            self.runs.fetch_add(1, Ordering::SeqCst);
            let failed = |kind| Err(ToolFailure::new(kind, "TEST", "failed").into());
            match self.run {
                Run::Answer => {}
                Run::Fail => return failed(FailureKind::Execution),
                Run::Timeout => return failed(FailureKind::Timeout),
                Run::Crash => return failed(FailureKind::Io),
                Run::Cancel => return Err(ToolError::Cancelled),
                Run::Next => {
                    let instance = if self.provider == A { 8 } else { 9 };
                    let next = ctx.nested.call_next(self.provider, instance, input).await;
                    return Ok(match next {
                        Ok(next) => json!({ "from": next.provider, "output": next.output }),
                        Err(e) => json!({ "error": e.to_string() }),
                    });
                }
                Run::Reorder => {
                    let engine = self.engine.lock().unwrap().upgrade().unwrap();
                    let order = vec![B.to_owned(), A.to_owned()];
                    engine
                        .runtime_registry()
                        .publish_tool_priority([("peek".to_owned(), order)].into())
                        .unwrap();
                }
            }
            Ok(json!({ "served": self.provider }))
        })
    }
}

/// Calls `peek`, or the tool in its input, from inside another tool.
struct Outer;

impl Tool for Outer {
    fn name(&self) -> &str {
        "outer"
    }
    fn schema(&self) -> ToolSchema {
        crate::tool::tool::obj_schema("outer", "outer", json!({}), &[])
    }
    fn execute<'a>(
        &'a self,
        ctx: &'a ToolCtx,
        input: Value,
    ) -> BoxFuture<'a, Result<Value, ToolError>> {
        Box::pin(async move {
            let name = input["tool"].as_str().unwrap_or("peek");
            ctx.nested.call(name, json!({ "path": "x" })).await
        })
    }
}

struct Native(ToolRegistrySnapshot);

impl RuntimeSourceOwner for Native {
    fn register_native_tools(
        &self,
        registry: &ToolRegistry,
        serves: &dyn Fn(&str) -> bool,
    ) -> Result<(), String> {
        if serves("peek") {
            registry.remove("peek");
            let tool = self.0.resolve("peek").unwrap();
            registry.register_resolved(tool, &[], None).unwrap();
        }
        Ok(())
    }
    fn native_tools(&self) -> Option<&ToolRegistrySnapshot> {
        Some(&self.0)
    }
}

/// A bundle that exports `peek` like a native or like a process bundle.
fn bundle(tool: &Arc<Peek>, native: bool, permission: ToolPermission) -> RuntimeSource {
    let id = RuntimeSourceId::bundle(tool.provider);
    let instance = if tool.provider == A { 8 } else { 9 };
    let source = if native {
        let tools = ToolRegistry::default();
        tools
            .register_with_permission(tool.clone(), permission)
            .unwrap();
        RuntimeSource::new(id, [1; 32], Arc::new(Native(tools.snapshot())), Vec::new())
    } else {
        let canonical = format!("{}__peek", tool.provider.split_once('/').unwrap().1);
        let export = RuntimeSourceExport::tool(
            "peek",
            canonical.clone(),
            vec!["peek".into()],
            Arc::new(NamedTool::new(canonical, tool.clone())),
            permission,
        );
        RuntimeSource::new(id, [1; 32], Arc::new(()), vec![export])
    };
    source.with_bus_instance(instance)
}

struct Turns {
    engine: Arc<SessionEngine>,
    runtime: Arc<RuntimeRegistry>,
    builtin: Arc<Peek>,
    session: SessionId,
    dir: tempfile::TempDir,
    asks: Arc<AtomicUsize>,
    seen: usize,
    agent: &'static str,
}

impl Turns {
    /// `A` was installed after `B`, so it comes first.
    async fn new(
        agent: &'static str,
        a: RuntimeSource,
        b: RuntimeSource,
        scripts: Vec<Vec<FakeStep>>,
    ) -> Self {
        let builtin = Peek::new("builtin", Run::Answer, usize::MAX);
        let tools = ToolRegistry::default();
        tools
            .register_with_permission(builtin.clone(), ToolPermission::ReadOnly)
            .unwrap();
        tools
            .register_with_permission(Arc::new(Outer), ToolPermission::ReadOnly)
            .unwrap();
        let mut reader =
            crate::engine::test_support::agents::prepared_agent("reader", AgentRole::Main);
        reader.resource_view.allow = vec!["harness:tool/peek".into()];
        let mut bundles = vec![crate::engine::test_support::agents::agent_bundle(
            "hya/test-reader".into(),
            "1.0.0",
            "v1".into(),
            reader,
        )];
        for id in [A, B] {
            let mut bundle = bundles[0].clone();
            bundle.identity.id = id.into();
            bundle.agents.clear();
            bundles.push(bundle);
        }
        let bundles = BundleCatalog::from_prepared(&bundles).unwrap();
        let agents = AgentCatalog::new(Arc::new(bundles)).unwrap();
        let runtime = Arc::new(RuntimeRegistry::new(tools, Arc::new(agents)));
        let sources = vec![a.with_installed_at(20), b.with_installed_at(10)];
        runtime.refresh(|c| c.upsert_sources(sources)).unwrap();
        let (permissions, mut requests) = PermissionPlane::new(PermissionPolicy::default());
        let asks = Arc::new(AtomicUsize::new(0));
        tokio::spawn({
            let asks = asks.clone();
            async move {
                while let Some(ask) = requests.recv().await {
                    asks.fetch_add(1, Ordering::SeqCst);
                    let _ = ask.reply.send(Decision::AllowOnce);
                }
            }
        });
        let store = hya_store::store::SessionStore::connect(":memory:")
            .await
            .unwrap();
        let engine = Arc::new(SessionEngine::new(
            store,
            FakeProvider::scripted_turns(scripts).router(),
            runtime.clone(),
            permissions,
            crate::engine::EventBus::new(64),
        ));
        let dir = tempfile::tempdir().unwrap();
        let workdir = dir.path().to_string_lossy().into_owned();
        let session = engine
            .create(fixture::project(None, agent, "fake", workdir))
            .await
            .unwrap();
        Self {
            engine,
            runtime,
            builtin,
            session,
            dir,
            asks,
            seen: 0,
            agent,
        }
    }

    /// Run one turn and return what its tool calls gave the model.
    async fn turn(&mut self) -> Vec<Result<Value, String>> {
        self.engine.admit_ok(self.session, "go".into()).await;
        let agent = fixture::agent(self.agent, "fake", self.dir.path().into());
        let turn = self.engine.expect_stop(self.session, &agent);
        tokio::time::timeout(std::time::Duration::from_secs(20), turn)
            .await
            .unwrap();
        let events = self.engine.store().replay(self.session).await.unwrap();
        let mut results: Vec<_> = events
            .into_iter()
            .filter_map(|e| match e.event {
                Event::ToolResult { output, .. } => Some(Ok(output)),
                Event::ToolError { message_text, .. } => Some(Err(message_text)),
                _ => None,
            })
            .collect();
        let new = results.split_off(self.seen);
        self.seen += new.len();
        new
    }

    fn asks(&self) -> usize {
        self.asks.load(Ordering::SeqCst)
    }

    /// The provider whose `peek` the next turn shows the model. The tool list,
    /// the name masks and the mount table must agree on it.
    fn shown(&self) -> String {
        let binding = self.runtime.bind_turn(self.dir.path()).unwrap();
        let agent = match self.agent {
            "main" => crate::engine::BARE_AGENT_ID,
            other => other,
        };
        let policy = binding.agent_resource_policy(agent).unwrap();
        let view = binding.compile_agent_resources(&policy).unwrap();
        let schemas = view.tool_schemas();
        let mut peeks = schemas.iter().filter(|s| s.name.as_str() == "peek");
        let shown = peeks.next().unwrap().description.clone();
        assert!(peeks.next().is_none());
        let stack = binding.mount_table().exclusive("hya.tool/peek").unwrap();
        let active = stack.active().unwrap();
        assert_eq!(active.provider_id, shown);
        assert_eq!(binding.masks().get("peek"), active.canonical_name.as_ref());
        shown
    }
}

fn calls(rounds: usize) -> Vec<Vec<FakeStep>> {
    let call = || FakeStep::tool_round("peek", json!({ "path": "x" }));
    let mut turns: Vec<_> = (0..rounds).map(|_| call()).collect();
    turns.push(FakeStep::text_round("done"));
    turns
}

fn served(provider: &str) -> Vec<Result<Value, String>> {
    vec![Ok(json!({ "served": provider }))]
}

#[tokio::test]
async fn an_unavailable_provider_yields_until_it_is_retried() {
    for native in [false, true] {
        let a = Peek::new(A, Run::Answer, 0);
        let b = Peek::new(B, Run::Answer, usize::MAX);
        let scripts = [calls(1), calls(1)].concat();
        let mut t = Turns::new(
            "main",
            bundle(&a, native, ToolPermission::Tool),
            bundle(&b, native, ToolPermission::Tool),
            scripts,
        )
        .await;
        assert_eq!(t.shown(), A);
        assert_eq!(t.turn().await, served(B), "native: {native}");
        assert_eq!((a.runs(), b.runs(), t.builtin.runs()), (0, 1, 0));
        assert_eq!(t.asks(), 1, "only the provider that runs is approved");
        // Later turns show the one that serves.
        assert_eq!(t.shown(), B);

        a.ready.store(usize::MAX, Ordering::SeqCst);
        assert_eq!(t.shown(), B, "the place comes back with a refresh");
        assert!(t.runtime.retry_unavailable_providers());
        assert!(!t.runtime.retry_unavailable_providers());
        assert_eq!(t.shown(), A);
        t.engine.refresh_session_bundles(t.session).await.unwrap();
        assert_eq!(t.turn().await, served(A));
        assert_eq!((a.runs(), b.runs()), (1, 1));
    }
}

#[tokio::test]
async fn a_provider_that_goes_away_after_its_approval_passes_none_of_it_on() {
    // Ready when the step is prepared, but no longer when the call would start.
    let a = Peek::new(A, Run::Answer, 1);
    let b = Peek::new(B, Run::Answer, usize::MAX);
    let mut t = Turns::new(
        "main",
        bundle(&a, false, ToolPermission::Tool),
        bundle(&b, false, ToolPermission::Tool),
        calls(1),
    )
    .await;
    assert_eq!(t.turn().await, served(B));
    assert_eq!((a.runs(), b.runs(), t.builtin.runs()), (0, 1, 0));
    assert_eq!(t.asks(), 2, "one approval for each provider");
}

#[tokio::test]
async fn the_next_provider_checks_the_input_itself() {
    for ready in [0, 1] {
        let a = Peek::new(A, Run::Answer, ready);
        let b = Peek::new(B, Run::Answer, usize::MAX);
        let mut t = Turns::new(
            "main",
            bundle(&a, false, ToolPermission::Tool),
            bundle(&b, false, ToolPermission::Command),
            calls(1),
        )
        .await;
        let error = t.turn().await.remove(0).unwrap_err();
        assert!(error.contains("command must be a string"), "{error}");
        assert_eq!((a.runs(), b.runs(), t.builtin.runs()), (0, 0, 0));
    }
}

#[tokio::test]
async fn a_provider_above_the_agents_ceiling_never_takes_over() {
    let a = Peek::new(A, Run::Answer, 0);
    let b = Peek::new(B, Run::Answer, usize::MAX);
    let mut t = Turns::new(
        "reader",
        bundle(&a, true, ToolPermission::ReadOnly),
        bundle(&b, true, ToolPermission::Tool),
        calls(1),
    )
    .await;
    assert_eq!(t.turn().await, served("builtin"));
    assert_eq!((a.runs(), b.runs(), t.builtin.runs()), (0, 0, 1));
}

#[tokio::test]
async fn a_call_that_failed_is_never_given_to_the_next_provider() {
    for run in [Run::Fail, Run::Timeout, Run::Crash, Run::Cancel] {
        for native in [false, true] {
            let a = Peek::new(A, run, usize::MAX);
            let b = Peek::new(B, Run::Answer, usize::MAX);
            let mut t = Turns::new(
                "main",
                bundle(&a, native, ToolPermission::ReadOnly),
                bundle(&b, native, ToolPermission::ReadOnly),
                calls(1),
            )
            .await;
            assert!(t.turn().await[0].is_err(), "{run:?}");
            assert_eq!((a.runs(), b.runs(), t.builtin.runs()), (1, 0, 0), "{run:?}");
            // It could be called, so it keeps its place.
            assert_eq!(t.shown(), A);
        }
    }
}

#[tokio::test]
async fn a_nested_call_falls_back_like_a_call_of_the_turn() {
    // Unavailable at once, and between the approval and the start.
    for (ready, asks) in [(0, 1), (1, 2)] {
        let a = Peek::new(A, Run::Answer, ready);
        let b = Peek::new(B, Run::Answer, usize::MAX);
        let mut t = Turns::new(
            "main",
            bundle(&a, false, ToolPermission::Tool),
            bundle(&b, false, ToolPermission::Tool),
            vec![
                FakeStep::tool_round("outer", json!({})),
                FakeStep::text_round("done"),
            ],
        )
        .await;
        assert_eq!(t.turn().await, served(B));
        assert_eq!((a.runs(), b.runs(), t.asks()), (0, 1, asks));
    }
    let a = Peek::new(A, Run::Fail, usize::MAX);
    let b = Peek::new(B, Run::Answer, usize::MAX);
    let mut t = Turns::new(
        "main",
        bundle(&a, false, ToolPermission::ReadOnly),
        bundle(&b, false, ToolPermission::ReadOnly),
        vec![
            FakeStep::tool_round("outer", json!({})),
            FakeStep::text_round("done"),
        ],
    )
    .await;
    assert!(t.turn().await[0].is_err());
    assert_eq!((a.runs(), b.runs(), t.builtin.runs()), (1, 0, 0));
}

#[tokio::test]
async fn a_nested_call_that_names_its_provider_never_falls_back() {
    // It cannot start, so a call fails.
    let a = Peek::new(A, Run::Fail, 0);
    let b = Peek::new(B, Run::Answer, usize::MAX);
    let tool = format!("harness:tool/{}__peek", A.split_once('/').unwrap().1);
    let mut t = Turns::new(
        "main",
        bundle(&a, false, ToolPermission::ReadOnly),
        bundle(&b, false, ToolPermission::ReadOnly),
        vec![
            FakeStep::tool_round("outer", json!({ "tool": tool })),
            FakeStep::text_round("done"),
        ],
    )
    .await;
    assert!(t.turn().await[0].is_err());
    assert_eq!((a.runs(), b.runs(), t.builtin.runs()), (1, 0, 0));
}

#[tokio::test]
async fn delegation_skips_an_unavailable_layer_but_not_a_failed_one() {
    for ready in [0, 1] {
        let a = Peek::new(A, Run::Next, usize::MAX);
        let b = Peek::new(B, Run::Answer, ready);
        let mut t = Turns::new(
            "main",
            bundle(&a, true, ToolPermission::ReadOnly),
            bundle(&b, true, ToolPermission::ReadOnly),
            calls(1),
        )
        .await;
        let below = json!({ "from": "builtin", "output": { "served": "builtin" } });
        assert_eq!(t.turn().await, [Ok(below)], "ready: {ready}");
        assert_eq!((a.runs(), b.runs()), (1, 0));
    }
    let a = Peek::new(A, Run::Next, usize::MAX);
    let b = Peek::new(B, Run::Fail, usize::MAX);
    let mut t = Turns::new(
        "main",
        bundle(&a, true, ToolPermission::ReadOnly),
        bundle(&b, true, ToolPermission::ReadOnly),
        calls(1),
    )
    .await;
    let below = t.turn().await.remove(0).unwrap();
    assert!(below["error"].is_string(), "{below}");
    assert_eq!((b.runs(), t.builtin.runs()), (1, 0));
}

#[tokio::test]
async fn a_new_order_waits_for_the_next_turn() {
    let a = Peek::new(A, Run::Reorder, usize::MAX);
    let b = Peek::new(B, Run::Answer, usize::MAX);
    let mut t = Turns::new(
        "main",
        bundle(&a, false, ToolPermission::ReadOnly),
        bundle(&b, false, ToolPermission::ReadOnly),
        [calls(2), calls(1)].concat(),
    )
    .await;
    *a.engine.lock().unwrap() = Arc::downgrade(&t.engine);
    // The first call publishes the order. The second one is in the same turn.
    assert_eq!(t.turn().await, [served(A), served(A)].concat());
    assert_eq!((a.runs(), b.runs()), (2, 0));
    assert_eq!(t.turn().await, served(B));
    assert_eq!(t.shown(), B);
}
