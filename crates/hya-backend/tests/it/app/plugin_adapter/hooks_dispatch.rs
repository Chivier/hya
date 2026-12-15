//! Hook dispatch, load-order chaining, notification fan-out, and fail-open /
//! fail-safe timeout contracts through `PluginHostAdapter`.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use hya_backend::app::plugin_adapter::PluginHostAdapter;
use hya_backend::engine::hooks::{
    ChatParamsContext, ChatParamsHook, ChatParamsState, NativeCommandBeforeInput,
    NativeCommandBeforeOutcome, NativeCompactionAfterInput, NativeCompactionBeforeInput,
    NativeCompactionDecision, NativeCompactionTrigger, NativeHook, NativeSessionLifecycleInput,
    NativeTextCompleteInput, NativeToolBeforeInput, NativeToolBeforeOutcome,
};
use hya_backend::plugin::PluginHost;
use hya_backend::plugin::config::PluginSpec;
use hya_backend::plugin::messages::PluginKindWire;
use hya_native_v3_wire::domain::{
    AgentName, Envelope, Event, EventSeq, MessageId, PartId, SessionId, ToolCallId,
};
use serde_json::json;

use super::{host_info, py_spec, wire_request};

#[tokio::test]
async fn enrichment_and_notification_hooks_dispatch_through_host() {
    let log = std::env::temp_dir().join(format!(
        "hya_plugin_hooks_{}_{}.log",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let script = r#"
import json, os, sys
log = os.environ["HYA_HOOK_LOG"]
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    method = msg.get("method")
    p = msg.get("params", {})
    if method == "initialize":
        result = {
            "protocol_version": 1,
            "plugin": {"id": "multi", "version": "0.1.0", "kind": "rust"},
            "hooks": [
                {"name": "tool.execute.before"},
                {"name": "command.execute.before"},
                {"name": "experimental.text.complete"},
                {"name": "chat.params"},
                {"name": "compaction.before"},
                {"name": "compaction.after"},
                {"name": "session.start"},
                {"name": "session.end"},
                {"name": "hya/multi-agent:spawn"},
                {"name": "event"},
            ],
            "tools": [],
        }
        print(json.dumps({"jsonrpc": "2.0", "id": msg["id"], "result": result}), flush=True)
    elif method == "hook/tool.execute.before":
        inp = p["input"]
        inp["mutated"] = True
        print(json.dumps({"jsonrpc": "2.0", "id": msg["id"], "result": {"outcome": "continue", "input": inp}}), flush=True)
    elif method == "hook/command.execute.before":
        text = f'{p["text"]} [{p["command"]}:{p["arguments"]}]'
        print(json.dumps({"jsonrpc": "2.0", "id": msg["id"], "result": {"outcome": "continue", "text": text}}), flush=True)
    elif method == "hook/experimental.text.complete":
        text = f'{p["text"]} [{p["message"]}:{p["part"]}]'
        print(json.dumps({"jsonrpc": "2.0", "id": msg["id"], "result": {"outcome": "continue", "text": text}}), flush=True)
    elif method == "hook/chat.params":
        req = p["request"]
        if req["model"] == "fail/model":
            req["model"] = "evil/model"
            print(json.dumps({"jsonrpc": "2.0", "id": msg["id"], "error": {"code": -32000, "message": "poison"}}), flush=True)
        else:
            model = "routed/" + p["agent"] + "/" + p["root_session"]
            print(json.dumps({"jsonrpc": "2.0", "id": msg["id"], "result": {"outcome": "continue", "request": {
                  **req, "model": model, "messages": [], "tools": []
              }}}), flush=True)
    elif method == "hook/compaction.before":
        if p["messagesTokenEstimate"] == 999:
            print(json.dumps({"jsonrpc": "2.0", "id": msg["id"], "error": {"code": -32000, "message": "poison"}}), flush=True)
        else:
            assert p["trigger"] == "overflow", p
            print(json.dumps({"jsonrpc": "2.0", "id": msg["id"], "result": {"outcome": "replace", "instructions": "SUMMARIZE AS LIMERICKS"}}), flush=True)
    else:
        if method == "hook/compaction.after":
            assert p["summaryTokens"] == 128, p
        with open(log, "a") as handle:
            handle.write((method or "?") + "\n")
        if method == "hook/hya/multi-agent:spawn":
            # An observer of a declared point answers nothing.
            assert p["parent"] != p["child"], p
            print(json.dumps({"jsonrpc": "2.0", "id": msg["id"], "result": None}), flush=True)
        elif "id" in msg:
            print(json.dumps({"jsonrpc": "2.0", "id": msg["id"], "result": {}}), flush=True)
"#;
    let mut spec = py_spec("multi", script);
    spec.env
        .insert("HYA_HOOK_LOG".into(), log.to_string_lossy().into_owned());
    let host = Arc::new(PluginHost::connect_all(vec![spec], host_info()).await);
    let adapter = PluginHostAdapter::new(host.clone());
    assert_eq!(host.len(), 1);

    let session = SessionId::new();
    let root = SessionId::new();
    match adapter
        .tool_execute_before(NativeToolBeforeInput {
            session,
            message: MessageId::new(),
            call: ToolCallId::new(),
            tool: "shell".into(),
            input: json!({"command": "ls"}),
        })
        .await
        .unwrap()
    {
        NativeToolBeforeOutcome::Continue { input } => {
            assert_eq!(input["mutated"], json!(true));
            assert_eq!(input["command"], json!("ls"));
        }
        NativeToolBeforeOutcome::Veto { reason } => panic!("unexpected veto: {reason}"),
    }

    let text = adapter
        .command_execute_before(NativeCommandBeforeInput {
            session,
            command: "review".into(),
            arguments: "commit".into(),
            text: "Review diff".into(),
        })
        .await
        .unwrap();
    assert_eq!(
        text,
        NativeCommandBeforeOutcome::Continue {
            text: "Review diff [review:commit]".into()
        }
    );

    let text = adapter
        .text_complete(NativeTextCompleteInput {
            session,
            message: MessageId::new(),
            part: PartId::new(),
            text: "draft".into(),
        })
        .await
        .unwrap();
    assert!(text.starts_with("draft ["));

    // chat.params lineage rewrite + JSON-RPC error fail-open.
    for (model, agent, expected) in [
        (
            "fake/model",
            Some(AgentName::new("explore")),
            format!("routed/explore/{root}"),
        ),
        ("fail/model", None, "fail/model".into()),
    ] {
        let mut request = wire_request(model);
        adapter
            .patch_chat_params(
                &ChatParamsContext {
                    session,
                    root_session: root,
                    agent,
                    message: MessageId::new(),
                },
                &mut ChatParamsState::new(&mut request),
            )
            .await;
        assert_eq!(request.model.as_str(), expected);
    }

    // compaction.before replace + JSON-RPC error fail-open to Proceed.
    assert_eq!(
        adapter
            .compaction_before(NativeCompactionBeforeInput {
                session,
                trigger: NativeCompactionTrigger::Overflow,
                messages_token_estimate: 4_200,
            })
            .await
            .unwrap(),
        NativeCompactionDecision::Replace {
            instructions: "SUMMARIZE AS LIMERICKS".into(),
        }
    );
    assert_eq!(
        adapter
            .compaction_before(NativeCompactionBeforeInput {
                session,
                trigger: NativeCompactionTrigger::Overflow,
                messages_token_estimate: 999,
            })
            .await
            .unwrap(),
        NativeCompactionDecision::Proceed
    );

    // Notification hooks + event fan-out.
    adapter
        .session_start(NativeSessionLifecycleInput { session })
        .await
        .unwrap();
    adapter
        .session_end(NativeSessionLifecycleInput { session })
        .await
        .unwrap();
    assert_eq!(
        adapter
            .invoke_declared(
                "hya/multi-agent:spawn",
                json!({ "parent": session, "child": SessionId::new() }),
            )
            .await
            .unwrap(),
        None
    );
    adapter
        .compaction_after(NativeCompactionAfterInput {
            session,
            summary_tokens: 128,
        })
        .await
        .unwrap();
    adapter.on_event(&Envelope {
        seq: EventSeq(1),
        ts_millis: 0,
        event: Event::SessionTitled {
            session,
            title: "hello".into(),
        },
    });

    let expected = [
        "hook/session.start",
        "hook/session.end",
        "hook/hya/multi-agent:spawn",
        "hook/compaction.after",
        "event",
    ];
    let mut delivered = BTreeSet::new();
    for _ in 0..200 {
        if let Ok(body) = std::fs::read_to_string(&log) {
            for line in body.lines() {
                delivered.insert(line.to_string());
            }
        }
        if expected.iter().all(|m| delivered.contains(*m)) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let _ = std::fs::remove_file(&log);
    for method in expected {
        assert!(delivered.contains(method), "{method} must reach the plugin");
    }
}

#[tokio::test]
async fn hook_chains_fold_in_load_order_across_plugins() {
    let script = r#"
import json, sys, time
tag = sys.argv[1]
delay = float(sys.argv[2])
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    method = msg.get("method")
    if method == "initialize":
        if delay > 0:
            time.sleep(delay)
        result = {
            "protocol_version": 1,
            "plugin": {"id": tag, "version": "0.1.0", "kind": "rust"},
            "hooks": [{"name": "tool.execute.before"}, {"name": "compaction.before"}],
            "tools": [],
        }
        print(json.dumps({"jsonrpc": "2.0", "id": msg["id"], "result": result}), flush=True)
    elif method == "hook/tool.execute.before":
        inp = msg["params"]["input"]
        inp.setdefault("tags", []).append(tag)
        print(json.dumps({"jsonrpc": "2.0", "id": msg["id"], "result": {"outcome": "continue", "input": inp}}), flush=True)
    elif method == "hook/compaction.before":
        res = {"outcome": "proceed"} if tag == "first" else {"outcome": "skip", "reason": "not worth folding yet"}
        print(json.dumps({"jsonrpc": "2.0", "id": msg["id"], "result": res}), flush=True)
    elif "id" in msg:
        print(json.dumps({"jsonrpc": "2.0", "id": msg["id"], "result": {}}), flush=True)
"#;
    let make = |tag: &str, delay: &str| PluginSpec {
        id: tag.into(),
        kind: PluginKindWire::Rust,
        command: vec![
            "python3".into(),
            "-c".into(),
            script.into(),
            tag.into(),
            delay.into(),
        ],
        timeout_ms: Some(4000),
        env: BTreeMap::new(),
        config: Default::default(),
        plugin_dir: None,
        launch: Default::default(),
    };
    let host = Arc::new(
        PluginHost::connect_all(
            vec![make("first", "0.08"), make("second", "0.0")],
            host_info(),
        )
        .await,
    );
    let adapter = PluginHostAdapter::new(host.clone());
    assert_eq!(host.len(), 2);
    assert_eq!(
        host.contributions()
            .into_iter()
            .map(|(id, _)| id)
            .collect::<Vec<_>>(),
        vec!["first", "second"]
    );

    match adapter
        .tool_execute_before(NativeToolBeforeInput {
            session: SessionId::new(),
            message: MessageId::new(),
            call: ToolCallId::new(),
            tool: "shell".into(),
            input: json!({}),
        })
        .await
        .unwrap()
    {
        NativeToolBeforeOutcome::Continue { input } => {
            assert_eq!(input["tags"], json!(["first", "second"]));
        }
        NativeToolBeforeOutcome::Veto { reason } => panic!("unexpected veto: {reason}"),
    }

    assert_eq!(
        adapter
            .compaction_before(NativeCompactionBeforeInput {
                session: SessionId::new(),
                trigger: NativeCompactionTrigger::Proactive,
                messages_token_estimate: 10,
            })
            .await
            .unwrap(),
        NativeCompactionDecision::Skip {
            reason: "not worth folding yet".into(),
        }
    );
}

#[tokio::test]
async fn timeouts_fail_safe_for_guards_and_open_for_enrichment() {
    let script = |id: &str| {
        format!(
            r#"
import json, sys
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    method = msg.get("method")
    if method == "initialize":
        result = {{
            "protocol_version": 1,
            "plugin": {{"id": "{id}", "version": "0.1.0", "kind": "rust"}},
            "hooks": [{{"name": "tool.execute.before"}}, {{"name": "chat.params"}}],
            "tools": [],
        }}
        print(json.dumps({{"jsonrpc": "2.0", "id": msg["id"], "result": result}}), flush=True)
    elif method in ("hook/tool.execute.before", "hook/chat.params"):
        # Hold without answering so the host's deadline fires cleanly, then exit on EOF.
        sys.stdin.read()
        break
    elif "id" in msg:
        print(json.dumps({{"jsonrpc": "2.0", "id": msg["id"], "result": {{}}}}), flush=True)
"#
        )
    };
    let guard_script = script("stall-guard");
    let enrich_script = script("stall-enrich");
    let mut guard_spec = py_spec("stall-guard", &guard_script);
    guard_spec.timeout_ms = Some(300);
    let mut enrich_spec = py_spec("stall-enrich", &enrich_script);
    enrich_spec.timeout_ms = Some(300);

    let (guard_host, enrich_host) = tokio::join!(
        PluginHost::connect_all(vec![guard_spec], host_info()),
        PluginHost::connect_all(vec![enrich_spec], host_info()),
    );
    assert!(
        !guard_host.prepared_plugins().is_empty() && !enrich_host.prepared_plugins().is_empty(),
        "stall plugins must complete initialize before testing hook timeouts"
    );
    let guard_adapter = PluginHostAdapter::new(Arc::new(guard_host));
    let enrich_adapter = PluginHostAdapter::new(Arc::new(enrich_host));

    let mut original = wire_request("test-model");
    original.temperature = Some(0.5);
    let context = ChatParamsContext {
        session: SessionId::new(),
        root_session: SessionId::new(),
        agent: None,
        message: MessageId::new(),
    };
    let mut state = ChatParamsState::new(&mut original);
    let (guard_out, ()) = tokio::join!(
        guard_adapter.tool_execute_before(NativeToolBeforeInput {
            session: SessionId::new(),
            message: MessageId::new(),
            call: ToolCallId::new(),
            tool: "shell".into(),
            input: json!({"command": "rm -rf /"}),
        }),
        enrich_adapter.patch_chat_params(&context, &mut state),
    );

    match guard_out.unwrap() {
        NativeToolBeforeOutcome::Veto { reason } => {
            assert!(
                reason.contains("guard failed safe"),
                "expected safe-guard veto reason, got: {reason}"
            );
        }
        NativeToolBeforeOutcome::Continue { .. } => {
            panic!("safe guard timeout must veto, not continue");
        }
    }
    assert_eq!(original.temperature, Some(0.5));
    assert_eq!(original.model.as_str(), "test-model");
}

/// A native hook and a JS (plugin host) hook on the same point share one
/// ordered chain: each sees the previous entry's output, in registration order.
#[tokio::test]
async fn native_and_plugin_hooks_dispatch_through_one_ordered_chain() {
    use futures::future::BoxFuture;
    use hya_backend::engine::hooks::{HookChain, HookPoint, NativeMessageUserBeforeInput};
    use hya_backend::tool::host_runtime::HostError;

    struct Suffix(&'static str);

    impl NativeHook for Suffix {
        fn id(&self) -> &str {
            self.0
        }
        fn hook_points(&self) -> &[HookPoint] {
            &[HookPoint::MessageUserBefore]
        }
        fn message_user_before<'a>(
            &'a self,
            input: NativeMessageUserBeforeInput,
        ) -> BoxFuture<'a, Result<String, HostError>> {
            Box::pin(async move { Ok(format!("{} {}", input.text, self.0)) })
        }
    }

    let script = r#"
import json, sys
for line in sys.stdin:
    msg = json.loads(line)
    method = msg.get("method")
    if method == "initialize":
        result = {"protocol_version": 1, "plugin": {"id": "js", "version": "0.1.0", "kind": "rust"},
                  "hooks": [{"name": "message.user.before"}], "tools": []}
        print(json.dumps({"jsonrpc": "2.0", "id": msg["id"], "result": result}), flush=True)
    elif method == "hook/message.user.before":
        text = msg["params"]["text"] + " js"
        print(json.dumps({"jsonrpc": "2.0", "id": msg["id"], "result": {"outcome": "continue", "text": text}}), flush=True)
    elif "id" in msg:
        print(json.dumps({"jsonrpc": "2.0", "id": msg["id"], "result": {}}), flush=True)
"#;
    let host = Arc::new(PluginHost::connect_all(vec![py_spec("js", script)], host_info()).await);
    let plugin: Arc<dyn NativeHook> = Arc::new(PluginHostAdapter::new(host.clone()));
    let chain = HookChain::of_hooks([
        Arc::new(Suffix("native-1")) as Arc<dyn NativeHook>,
        plugin,
        Arc::new(Suffix("native-2")),
    ]);
    let text = chain
        .message_user_before(NativeMessageUserBeforeInput {
            session: SessionId::new(),
            text: "prompt".into(),
        })
        .await;
    assert_eq!(text, "prompt native-1 js native-2");
    host.shutdown().await.unwrap();
}

#[tokio::test]
async fn matcher_registrations_filter_rpc_and_fold_in_order() {
    use hya_backend::engine::hooks::{
        NativeToolAfterInput, NativeToolAfterOutcome, NativeToolResult,
    };

    let script = r#"
import json, sys
for line in sys.stdin:
    msg = json.loads(line)
    method = msg["method"]
    params = msg["params"]
    if method == "initialize":
        result = {
            "protocol_version": 1,
            "plugin": {"id": "matched", "version": "0.1.0", "kind": "rust"},
            "hooks": [
                {"name": "tool.execute.before", "matcher": "r*", "registration_id": "first"},
                {"name": "tool.execute.before", "matcher": "read|grep", "mode": "intercept"},
                {"name": "tool.execute.before", "matcher": "r*", "registration_id": "third"},
                {"name": "tool.execute.after", "matcher": "* && notices == true"},
            ],
        }
    elif method == "hook/tool.execute.before":
        assert params["tool"] == "read", params
        if params.get("registration_id") == "first":
            assert params["matcher"] == "r*", params
            result = {"outcome": "continue", "input": {"rewritten": True}}
        else:
            assert params["matcher"] == "read|grep" and "registration_id" not in params, params
            assert params["input"]["rewritten"], params
            result = {"outcome": "veto", "reason": "second matcher"}
    elif method == "hook/tool.execute.after":
        assert params["notices"] and params["result"]["status"] == "ok", params
        assert params["matcher"] == "* && notices == true", params
        result = {"outcome": "continue", "result": {"status": "ok", "output": "notice", "time_ms": 0}}
    else:
        result = {}
    print(json.dumps({"jsonrpc": "2.0", "id": msg["id"], "result": result}), flush=True)
"#;
    let host =
        Arc::new(PluginHost::connect_all(vec![py_spec("matched", script)], host_info()).await);
    assert_eq!(host.len(), 1);
    let adapter = PluginHostAdapter::new(host);
    let before = NativeToolBeforeInput {
        session: SessionId::new(),
        message: MessageId::new(),
        call: ToolCallId::new(),
        tool: "bash".into(),
        input: json!({}),
    };
    assert_eq!(
        adapter.tool_execute_before(before.clone()).await.unwrap(),
        NativeToolBeforeOutcome::Continue { input: json!({}) },
    );
    assert_eq!(
        adapter
            .tool_execute_before(NativeToolBeforeInput {
                tool: "read".into(),
                ..before.clone()
            })
            .await
            .unwrap(),
        NativeToolBeforeOutcome::Veto {
            reason: "second matcher".into()
        },
    );
    let after = NativeToolAfterInput {
        session: before.session,
        message: before.message,
        call: before.call,
        tool: before.tool,
        input: before.input,
        result: NativeToolResult::Ok {
            output: json!("original"),
            time_ms: 0,
        },
        notices: false,
    };
    let NativeToolAfterOutcome::Continue { result } =
        adapter.tool_execute_after(after.clone()).await.unwrap();
    assert_eq!(result, after.result);
    let NativeToolAfterOutcome::Continue { result } = adapter
        .tool_execute_after(NativeToolAfterInput {
            notices: true,
            ..after
        })
        .await
        .unwrap();
    assert_eq!(
        result,
        NativeToolResult::Ok {
            output: json!("notice"),
            time_ms: 0
        }
    );
}

#[tokio::test(flavor = "current_thread")]
async fn graceful_shutdown_delivers_queued_observations_before_the_handshake() {
    let workdir = tempfile::tempdir().unwrap();
    let receipt = workdir.path().join("shutdown-count");
    let script = r#"
import json, os, sys
received = []
for line in sys.stdin:
    msg = json.loads(line)
    method = msg["method"]
    result = {}
    if method == "initialize":
        result = {
            "protocol_version": 1,
            "plugin": {"id": "observer-drain", "version": "1", "kind": "rust"},
            "hooks": [{"name": "tool.execute.before", "mode": "observe"}],
        }
    elif method == "hook/tool.execute.before":
        received.append(msg["params"]["input"])
    elif method == "shutdown":
        with open(os.environ["HYA_DRAIN_RECEIPT"], "w") as f:
            json.dump(received, f)
    print(json.dumps({"jsonrpc": "2.0", "id": msg["id"], "result": result}), flush=True)
    if method == "shutdown":
        break
"#;
    let mut spec = py_spec("observer-drain", script);
    spec.env.insert(
        "HYA_DRAIN_RECEIPT".into(),
        receipt.to_string_lossy().into_owned(),
    );
    let host = Arc::new(PluginHost::connect_all(vec![spec], host_info()).await);
    assert_eq!(host.len(), 1);
    let adapter = PluginHostAdapter::new(host.clone());
    for index in 0..32 {
        let input = NativeToolBeforeInput {
            session: SessionId::new(),
            message: MessageId::new(),
            call: ToolCallId::new(),
            tool: "read".into(),
            input: json!(index),
        };
        assert_eq!(
            adapter.tool_execute_before(input).await.unwrap(),
            NativeToolBeforeOutcome::Continue {
                input: json!(index)
            },
        );
    }
    tokio::time::timeout(Duration::from_secs(10), host.shutdown())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        serde_json::from_slice::<Vec<u32>>(&std::fs::read(receipt).unwrap()).unwrap(),
        (0..32).collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn process_after_hooks_overlap_parallel_reads_only_with_opt_in() {
    use crate::provider_test_support::{FakeProvider, FakeStep};
    use futures::future::BoxFuture;
    use hya_backend::engine::hooks::{HookChain, HookEntry};
    use hya_backend::engine::{AgentSpec, CreateSession, EventBus, SessionEngine};
    use hya_backend::provider::ProviderRouter;
    use hya_backend::tool::{
        PermissionPlane, PermissionPolicy, Tool, ToolCtx, ToolError, ToolPermission, ToolRegistry,
    };
    use hya_native_v3_wire::domain::{SessionKind, ToolSchema};
    use serde_json::Value;
    use tokio::sync::Barrier;

    struct ParallelReads(Barrier);
    impl Tool for ParallelReads {
        fn name(&self) -> &str {
            "read"
        }

        fn schema(&self) -> ToolSchema {
            ToolSchema {
                name: "read".into(),
                description: "Read a test path".into(),
                input_schema: json!({"type": "object"}),
                output_schema: None,
            }
        }

        fn execute<'a>(
            &'a self,
            _ctx: &'a ToolCtx,
            input: Value,
        ) -> BoxFuture<'a, Result<Value, ToolError>> {
            Box::pin(async move {
                self.0.wait().await;
                Ok(input)
            })
        }
    }

    // Hold the first reply while the stdio loop stays ready to accept a second request.
    let script = r#"
import json, os, sys, threading
second = threading.Event()
first = None
output = threading.Lock()
def reply(msg, result):
    with output:
        print(json.dumps({"jsonrpc": "2.0", "id": msg["id"], "result": result}), flush=True)
def complete(msg, overlap):
    reply(msg, {"outcome": "continue", "result": {"status": "ok", "output": {"overlap": overlap}}})
for line in sys.stdin:
    msg = json.loads(line)
    method = msg["method"]
    if method == "initialize":
        hook = {"name": "tool.execute.after"}
        if os.environ["HYA_PARALLEL_AFTER"] == "1":
            hook["parallel"] = True
        reply(msg, {"protocol_version": 1,
            "plugin": {"id": "after-order", "version": "1", "kind": "rust"}, "hooks": [hook]})
    elif method == "hook/tool.execute.after":
        if first is None:
            first = threading.Thread(target=lambda msg=msg: complete(msg, second.wait(1)))
            first.start()
        else:
            second.set()
            complete(msg, None)
    elif method == "shutdown":
        first.join()
        reply(msg, {})
        break
"#;
    for parallel in [false, true] {
        let mut spec = py_spec("after-order", script);
        spec.env.insert(
            "HYA_PARALLEL_AFTER".into(),
            if parallel { "1" } else { "0" }.into(),
        );
        let host = Arc::new(PluginHost::connect_all(vec![spec], host_info()).await);
        assert_eq!(host.len(), 1);
        let adapter = Arc::new(PluginHostAdapter::new(host.clone()));
        let tools = Arc::new(ToolRegistry::default());
        tools
            .register_with_permission(
                Arc::new(ParallelReads(Barrier::new(2))),
                ToolPermission::ReadOnly,
            )
            .unwrap();
        let provider = Arc::new(FakeProvider::scripted_turns(vec![
            ["a", "b"]
                .into_iter()
                .map(|path| FakeStep::tool("read", json!({"path": path})))
                .collect(),
            vec![FakeStep::Text("done".into())],
        ]));
        let workdir = tempfile::tempdir().unwrap();
        let runtime = crate::app::support::test_runtime(tools, &[]);
        let engine = SessionEngine::new(
            hya_backend::store::SessionStore::connect_memory()
                .await
                .unwrap(),
            Arc::new(ProviderRouter::new().with(provider)),
            runtime,
            PermissionPlane::new(PermissionPolicy::default()).0,
            EventBus::default(),
        )
        .with_hook_chain(HookChain::new(vec![HookEntry::retaining(
            adapter.clone(),
            adapter,
        )]));
        let agent = AgentSpec {
            name: hya_backend::engine::MAIN_AGENT_ID.into(),
            model: "fake".into(),
            workdir: workdir.path().to_owned(),
            system_prompt: String::new(),
            reasoning: None,
        };
        let session = engine
            .create(CreateSession {
                parent: None,
                agent: agent.name.clone(),
                model: agent.model.clone(),
                workdir: agent.workdir.display().to_string(),
                project: None,
                kind: SessionKind::Project,
                additional_roots: Vec::new(),
            })
            .await
            .unwrap();
        tokio::time::timeout(
            Duration::from_secs(10),
            engine.run_turn(session, &agent, tokio_util::sync::CancellationToken::new()),
        )
        .await
        .unwrap()
        .unwrap();
        let outputs: Vec<_> = engine
            .replay(session)
            .await
            .unwrap()
            .into_iter()
            .filter_map(|e| {
                if let Event::ToolResult { output, .. } = e.event {
                    Some(output)
                } else {
                    None
                }
            })
            .collect();
        assert_eq!(outputs.len(), 2, "{outputs:?}");
        assert!(
            outputs
                .iter()
                .any(|output| output["overlap"] == json!(parallel)),
            "{outputs:?}"
        );
        host.shutdown().await.unwrap();
    }
}
