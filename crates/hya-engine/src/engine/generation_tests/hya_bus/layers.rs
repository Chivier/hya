//! Calls by mount point and delegation below the layer that a caller owns.
use super::*;
use crate::engine::hya_bus::{
    Access, LayerReply, MountHandler, StreamEndpoint, StreamHandler, StreamLimits, StreamPeer,
    StreamRequest, StreamTarget,
};
use crate::engine::mount_table::{
    ExecutionMode, MountNode, MountPolicyOverride, MountTopology, ScopeTier,
};
use crate::engine::{
    ApiMethod, ApiPathTemplate, ApiScope, BundleApiCall, BundleApiProvider, BundleApiReply,
    BundleApiRequest, RuntimeSourceExport, RuntimeSourceOwner, SourceApi,
};
use crate::provider_test_support::{FakeProvider, FakeStep};
use crate::tool::{NamedTool, Tool, ToolCtx, ToolError, ToolPermission, ToolRegistrySnapshot};
use hya_domain::domain::{Event, ToolSchema};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::Mutex;

const POINT: &str = "demo/text/normalize";
const FILES: &str = "hya.api/files";

#[derive(Default)]
struct Layer(Mutex<Vec<CallContext>>);

impl Layer {
    fn last(&self) -> CallContext {
        self.0.lock().unwrap().last().unwrap().clone()
    }
}

impl Endpoint for Layer {
    fn execute<'a>(
        &'a self,
        ctx: CallContext,
        _: Option<&'a Spec>,
        body: Vec<u8>,
    ) -> BoxFuture<'a, Result<Reply, Error>> {
        self.0.lock().unwrap().push(ctx);
        Box::pin(async move { Ok(body.into()) })
    }
}

impl StreamEndpoint for Layer {
    fn open_stream<'a>(
        &'a self,
        ctx: CallContext,
        _: Option<&'a Spec>,
        request: StreamRequest,
    ) -> BoxFuture<'a, Result<StreamPeer, Error>> {
        self.0.lock().unwrap().push(ctx);
        Box::pin(async move { Ok(Box::new(request.stream_id) as StreamPeer) })
    }
}

fn order(points: &[&str]) -> BTreeMap<String, MountPolicyOverride> {
    points
        .iter()
        .map(|point| {
            let order = MountPolicyOverride {
                order: vec![A.into(), B.into()],
                ..Default::default()
            };
            ((*point).to_owned(), order)
        })
        .collect()
}

fn layer(id: &str, endpoint: &Arc<Layer>, revisions: &[u32], handles_files: bool) -> RuntimeSource {
    let node = MountNode::new(
        FILES,
        id,
        MountTopology::ExclusiveStack,
        ExecutionMode::Scoped,
        ScopeTier::Global,
    );
    let handler = MountHandler {
        point: FILES.into(),
        endpoint: endpoint.clone(),
    };
    source(id, &Arc::new(Probe::default()), &[])
        .with_bus(
            revisions
                .iter()
                .map(|&r| Offer {
                    spec: contract(r),
                    endpoint: endpoint.clone(),
                })
                .collect(),
        )
        .with_mount_nodes(vec![node])
        .with_mount_handlers(handles_files.then_some(handler).into_iter().collect())
}

#[tokio::test]
async fn layers_keep_their_contract_position_owner_and_call_chain() {
    let (engine, runtime, _store) = make_engine(Arc::new(ProviderRouter::new())).await;
    let (a, b) = (Arc::new(Layer::default()), Arc::new(Layer::default()));
    runtime
        .refresh(|c| {
            c.replace_catalog(catalog(&[USER, A, B]));
            c.replace_bus_policies(order(&[POINT, FILES]));
            c.upsert_sources(vec![
                source(USER, &Arc::new(Probe::default()), &[]),
                layer(A, &a, &[1, 3], true),
                layer(B, &b, &[1, 2], false),
            ])
        })
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let id = engine.create(create_spec(None, dir.path())).await.unwrap();
    let served = |provider: &str, revision: Option<u32>| LayerReply::Served {
        provider: provider.into(),
        spec: revision.map(contract),
        reply: b"x".to_vec().into(),
    };
    let point = async |ctx: CallContext, point: &str, preferred: Option<&str>| {
        engine
            .invoke_bus_point(ctx, point, preferred, b"x".to_vec(), |_, _| true)
            .await
    };
    // The caller of `next` runs the given layer of its own stack.
    let next = async |mut ctx: CallContext, point: &str, cursor: usize, exact: Option<u32>| {
        ctx.stack_cursor = cursor;
        let exact = exact.map(contract);
        engine
            .invoke_bus_next(ctx, point, exact.as_ref(), b"x".to_vec(), |_, _| true)
            .await
    };
    let own = |caller: &str, instance: u64| {
        CallContext::new(id, caller, instance, 0, CancellationToken::new())
    };

    // An exact call reports the position the selected provider really has.
    engine
        .invoke_bus(context(id), &contract(2), None, b"x".to_vec(), |_, _| true)
        .await
        .unwrap();
    let seen = b.last();
    assert_eq!(seen.stack_cursor, 1);
    assert_eq!(seen.mount_point.as_deref(), Some(POINT));
    assert_eq!(seen.access, Access::Contract);

    // A point alone selects the owner and its newest contract.
    assert_eq!(
        point(context(id), POINT, None).await,
        Ok(served(A, Some(3)))
    );
    assert_eq!(a.last().access, Access::Point);
    assert_eq!(
        point(context(id), POINT, Some(B)).await,
        Ok(served(B, Some(2)))
    );
    assert_eq!(b.last().stack_cursor, 1);

    // Delegation keeps the exact contract and never substitutes another.
    assert_eq!(
        next(own(A, 8), POINT, 0, Some(1)).await,
        Ok(served(B, Some(1)))
    );
    let seen = b.last();
    assert_eq!((seen.stack_cursor, seen.access), (1, Access::Next));
    let calls = b.0.lock().unwrap().len();
    assert_eq!(
        next(own(A, 8), POINT, 0, Some(3)).await,
        Err(Error::Incompatible)
    );
    assert_eq!(
        next(own(B, 9), POINT, 1, Some(1)).await,
        Err(Error::Missing)
    );
    for (ctx, cursor) in [(own(USER, 7), 0), (own(A, 9), 0), (own(A, 8), 1)] {
        assert_eq!(next(ctx, POINT, cursor, Some(1)).await, Err(Error::Denied));
    }
    let refused = engine
        .invoke_bus_next(own(A, 8), POINT, Some(&contract(1)), Vec::new(), |_, _| {
            false
        })
        .await;
    assert_eq!(refused, Err(Error::Denied));
    assert_eq!(b.0.lock().unwrap().len(), calls);

    // A chain continues through calls that borrow it, so a layer cannot re-enter.
    let mut back = own(B, 9);
    back.call_chain = a.last().call_chain;
    assert_eq!(back.call_chain.depth(), 1);
    assert_eq!(point(back, POINT, None).await, Err(Error::Unavailable));

    // System mounts carry no contract. A layer without a handler never runs.
    assert_eq!(point(context(id), FILES, None).await, Ok(served(A, None)));
    assert_eq!(a.last().mount_point.as_deref(), Some(FILES));
    assert_eq!(
        next(own(A, 8), FILES, 0, None).await,
        Ok(LayerReply::Unhandled {
            provider: B.into(),
            instance: 9,
            cursor: 1,
            apis: None,
            payload: b"x".to_vec(),
        })
    );
    assert!(!engine.has_active_service_work(id));
}

/// Answers with its own generation and the session it was given.
struct Api(&'static str);

impl BundleApiProvider for Api {
    fn request<'a>(
        &'a self,
        req: BundleApiRequest,
    ) -> BoxFuture<'a, Result<BundleApiReply, String>> {
        Box::pin(async move {
            Ok(BundleApiReply {
                status: 200,
                body: json!({ "generation": self.0, "session": req.session }),
            })
        })
    }
}

#[tokio::test]
async fn a_delegated_api_runs_the_selected_generation_in_the_callers_session() {
    let (engine, runtime, _store) = make_engine(Arc::new(ProviderRouter::new())).await;
    let handler = Arc::new(Layer::default());
    let below = |generation| {
        let api = |id: &str, scope| SourceApi {
            id: id.into(),
            method: ApiMethod::Get,
            scope,
            path: ApiPathTemplate::parse(&format!("/{id}")).unwrap(),
            description: String::new(),
            request_schema: None,
            response_schema: None,
        };
        layer(B, &handler, &[], false).with_apis(
            vec![
                api("files", ApiScope::Session),
                api("status", ApiScope::Global),
            ],
            Arc::new(Api(generation)),
        )
    };
    runtime
        .refresh(|c| {
            c.replace_catalog(catalog(&[USER, A, B]));
            c.replace_bus_policies(order(&[FILES]));
            c.upsert_sources(vec![layer(A, &handler, &[], true), below("old")])
        })
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let id = engine.create(create_spec(None, dir.path())).await.unwrap();
    let ctx = CallContext::new(id, A, 8, 0, CancellationToken::new());
    let selected = engine
        .invoke_bus_next(ctx, FILES, None, Vec::new(), |_, _| true)
        .await;
    let Ok(LayerReply::Unhandled {
        apis: Some(apis), ..
    }) = selected
    else {
        panic!("{selected:?}");
    };
    runtime
        .refresh(|c| c.upsert_sources(vec![below("new")]))
        .unwrap();
    engine.refresh_session_bundles(id).await.unwrap();

    let call = |path: &str, session| BundleApiCall {
        bundle: B.into(),
        method: ApiMethod::Get,
        session,
        path: path.into(),
        query: BTreeMap::new(),
        body: Value::Null,
    };
    let body = async |path: &str, session| {
        engine
            .invoke_bundle_api_layer(call(path, session), id, &apis)
            .await
            .map(|out| out.body)
    };
    assert_eq!(
        engine
            .invoke_bundle_api(call("/files", Some(id)))
            .await
            .unwrap()
            .body["generation"],
        "new"
    );
    for session in [None, Some(id)] {
        assert_eq!(
            body("/files", session).await.unwrap(),
            json!({ "generation": "old", "session": id })
        );
    }
    // A layer passes a request for a global endpoint on unchanged.
    assert_eq!(
        body("/status", None).await.unwrap(),
        json!({ "generation": "old", "session": null })
    );
    assert!(body("/status", Some(id)).await.is_err());
    assert!(!engine.has_active_service_work(id));
}

/// Delegates to the layer below `provider`, or answers when it is the bottom.
struct Peek(Option<(&'static str, u64)>);

impl Tool for Peek {
    fn name(&self) -> &str {
        "peek"
    }
    fn schema(&self) -> ToolSchema {
        crate::tool::tool::obj_schema("peek", "test layer", json!({}), &[])
    }
    fn execute<'a>(
        &'a self,
        ctx: &'a ToolCtx,
        input: Value,
    ) -> BoxFuture<'a, Result<Value, ToolError>> {
        Box::pin(async move {
            assert_eq!(ctx.nested.mount_point().as_deref(), Some("hya.tool/peek"));
            let Some((provider, instance)) = self.0 else {
                assert!(!ctx.nested.is_connected());
                return Ok(json!({ "bottom": input }));
            };
            // Another provider, or another generation of this one, owns no layer.
            for (id, instance) in [("test/other", instance), (provider, instance + 1)] {
                let error = ctx.nested.call_next(id, instance, json!({})).await;
                assert!(matches!(error, Err(crate::tool::NextToolError::NotMounted)));
            }
            Ok(
                match ctx.nested.call_next(provider, instance, input).await {
                    Ok(next) => json!({ "from": next.provider, "output": next.output }),
                    Err(e) => json!({ "error": e.to_string() }),
                },
            )
        })
    }
}

/// Exports a tool like a native bundle, which replaces the builtin by name.
struct NativePeek {
    tools: ToolRegistrySnapshot,
    active: bool,
}

impl RuntimeSourceOwner for NativePeek {
    fn register_native_tools(&self, registry: &ToolRegistry) -> Result<(), String> {
        if self.active {
            registry.remove("peek");
            let tool = self.tools.resolve("peek").unwrap();
            registry.register_resolved(tool, &[], None).unwrap();
        }
        Ok(())
    }
    fn native_tools(&self) -> Option<&ToolRegistrySnapshot> {
        Some(&self.tools)
    }
}

async fn peek(agent: &str, native: bool, lower: ToolPermission) -> Value {
    let store = hya_store::store::SessionStore::connect(":memory:")
        .await
        .unwrap();
    let tools = ToolRegistry::default();
    tools
        .register_with_permission(Arc::new(Peek(None)), ToolPermission::ReadOnly)
        .unwrap();
    let mut reader = crate::engine::test_support::agents::prepared_agent("reader", AgentRole::Main);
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
    let agents = Arc::new(
        AgentCatalog::new(Arc::new(BundleCatalog::from_prepared(&bundles).unwrap())).unwrap(),
    );
    let runtime = Arc::new(RuntimeRegistry::new(tools, agents));
    let mounted = |id: &'static str, instance: u64, permission| {
        let peek = Arc::new(Peek(Some((id, instance))));
        let source_id = crate::engine::RuntimeSourceId::bundle(id);
        if native {
            let tools = ToolRegistry::default();
            tools.register_with_permission(peek, permission).unwrap();
            let owner = Arc::new(NativePeek {
                tools: tools.snapshot(),
                active: id == A,
            });
            let node = MountNode::new(
                "hya.tool/peek",
                id,
                MountTopology::ExclusiveStack,
                ExecutionMode::Scoped,
                ScopeTier::Global,
            );
            return RuntimeSource::new(source_id, [1; 32], owner, Vec::new())
                .with_mount_nodes(vec![node])
                .with_bus_instance(instance);
        }
        let canonical = format!("{}__peek", id.split_once('/').unwrap().1);
        let export = RuntimeSourceExport::tool(
            "peek",
            canonical.clone(),
            vec!["peek".into()],
            Arc::new(NamedTool::new(canonical, peek)),
            permission,
        );
        RuntimeSource::new(source_id, [1; 32], Arc::new(()), vec![export])
            .with_bus_instance(instance)
    };
    runtime
        .refresh(|c| {
            c.replace_bus_policies(order(&["hya.tool/peek"]));
            c.upsert_sources(vec![
                mounted(A, 8, ToolPermission::ReadOnly),
                mounted(B, 9, lower),
            ])
        })
        .unwrap();
    let provider = FakeProvider::scripted_turns(vec![
        FakeStep::tool_round("peek", json!({ "path": "x" })),
        FakeStep::text_round("done"),
    ]);
    let (permissions, _) =
        crate::tool::PermissionPlane::new(crate::tool::PermissionPolicy::default());
    let engine = Arc::new(crate::engine::SessionEngine::new(
        store,
        provider.router(),
        runtime,
        permissions,
        crate::engine::EventBus::new(64),
    ));
    let dir = tempfile::tempdir().unwrap();
    let workdir = dir.path().to_string_lossy().into_owned();
    use crate::engine::engine::fixture::{self, TestTurn as _};
    let session = engine
        .create(fixture::project(None, agent, "fake", workdir))
        .await
        .unwrap();
    engine.admit_ok(session, "peek".into()).await;
    engine
        .expect_stop(session, &fixture::agent(agent, "fake", dir.path().into()))
        .await;
    let events = engine.store().replay(session).await.unwrap();
    events
        .into_iter()
        .find_map(|e| match e.event {
            Event::ToolResult { output, .. } => Some(output),
            Event::ToolError { message, .. } => panic!("{message}"),
            _ => None,
        })
        .unwrap()
}

#[tokio::test]
async fn a_tool_delegates_through_every_layer_down_to_the_builtin() {
    for native in [false, true] {
        assert_eq!(
            peek("main", native, ToolPermission::ReadOnly).await,
            json!({
                "from": B,
                "output": { "from": "builtin", "output": { "bottom": { "path": "x" } } },
            })
        );
    }
}

#[tokio::test]
async fn a_lower_tool_layer_above_the_agents_ceiling_is_not_run_or_skipped() {
    assert_eq!(
        peek("reader", true, ToolPermission::Tool).await,
        json!({
            "error": format!(
                "mount `hya.tool/peek` provider `{B}` exceeds the agent's effect ceiling"
            ),
        })
    );
}

/// Two unordered bundles tie on the mount, which only matters without a contract.
#[tokio::test]
async fn contract_streams_resolve_like_calls_on_a_tied_mount() {
    let (engine, runtime, _store) = make_engine(Arc::new(ProviderRouter::new())).await;
    let (a, b) = (Arc::new(Layer::default()), Arc::new(Layer::default()));
    let streams = |endpoint: &Arc<Layer>, revisions: &[u32]| {
        let handler = |&revision| StreamHandler {
            point: POINT.into(),
            spec: Some(contract(revision)),
            endpoint: endpoint.clone(),
        };
        revisions.iter().map(handler).collect::<Vec<_>>()
    };
    let publish = |policies| {
        runtime
            .refresh(|c| {
                c.replace_catalog(catalog(&[USER, A, B]));
                c.replace_bus_policies(policies);
                c.upsert_sources(vec![
                    source(USER, &Arc::new(Probe::default()), &[]),
                    layer(A, &a, &[1, 3], true).with_stream_handlers(streams(&a, &[1, 3])),
                    layer(B, &b, &[1, 2], true).with_stream_handlers(streams(&b, &[1, 2])),
                ])
            })
            .unwrap();
    };
    publish(BTreeMap::new());
    let dir = tempfile::tempdir().unwrap();
    let id = engine.create(create_spec(None, dir.path())).await.unwrap();
    let open = async |revision, preferred| {
        let request = StreamRequest {
            stream_id: 5,
            limits: StreamLimits {
                delivery_class: 1,
                session_bytes: 1024,
                total_bytes: 2048,
                session_records: 16,
                total_records: 32,
            },
            metadata: Vec::new(),
        };
        let exact = contract(revision);
        let target = StreamTarget::Contract(&exact);
        engine
            .open_bus_stream(context(id), target, preferred, request, |_, _| true)
            .await
            .map(|opened| opened.provider)
    };
    for (revision, preferred, want) in [
        (1, Some(A), Ok(A)),
        (1, Some(B), Ok(B)),
        (2, None, Ok(B)),
        (3, None, Ok(A)),
        (1, None, Err(Error::Ambiguous)),
        (3, Some(B), Err(Error::Incompatible)),
        (4, None, Err(Error::Incompatible)),
        (1, Some("test/no"), Err(Error::Missing)),
        (1, Some(" "), Err(Error::Invalid)),
    ] {
        let want = want.map(str::to_owned);
        assert_eq!(
            open(revision, preferred).await,
            want,
            "{revision} {preferred:?}"
        );
        // Tied providers occupy no layer, so they get none to delegate from.
        if let Ok(provider) = &want {
            let seen = if provider == A { a.last() } else { b.last() };
            assert_eq!((seen.stack_cursor, seen.mount_point), (0, None));
        }
        let exact = contract(revision);
        let call = engine
            .invoke_bus(context(id), &exact, preferred, b"x".to_vec(), |_, _| true)
            .await
            .map(|(served, _)| served.provider);
        assert_eq!(call, want, "{revision} {preferred:?}");
    }
    // A provider disabled on the mount accepts no stream and no call.
    let disabled = MountPolicyOverride {
        disable: [B.to_owned()].into(),
        ..Default::default()
    };
    publish(BTreeMap::from([(POINT.to_owned(), disabled)]));
    engine.refresh_session_bundles(id).await.unwrap();
    assert_eq!(open(1, Some(B)).await, Err(Error::Missing));
    assert_eq!(open(1, None).await, Ok(A.to_owned()));
    // The one left has a layer again.
    assert_eq!(a.last().mount_point.as_deref(), Some(POINT));
    for (revision, preferred, want) in [
        (1, Some(B), Err(Error::Missing)),
        (1, None, Ok(A)),
        (2, None, Err(Error::Incompatible)),
    ] {
        let exact = [contract(revision)];
        let found = engine
            .discover_bus(id, USER, 7, &exact, preferred, |_, _| true)
            .await
            .map(|found| {
                let ids = found.matches.into_iter().map(|m| m.provider);
                ids.collect::<Vec<_>>()
            });
        assert_eq!(found, want.map(|id| vec![id.to_owned()]));
        let call = engine
            .invoke_bus(context(id), &exact[0], preferred, b"x".to_vec(), |_, _| {
                true
            })
            .await
            .map(|(served, _)| served.provider);
        assert_eq!(call, want.map(str::to_owned));
    }
}

/// Streams select a layer like calls do, and never skip one that cannot stream.
#[tokio::test]
async fn streams_open_on_the_selected_layer_and_pin_no_generation() {
    let (engine, runtime, _store) = make_engine(Arc::new(ProviderRouter::new())).await;
    let (a, b) = (Arc::new(Layer::default()), Arc::new(Layer::default()));
    let stream = |point: &str, revision: Option<u32>| StreamHandler {
        point: point.into(),
        spec: revision.map(contract),
        endpoint: b.clone(),
    };
    runtime
        .refresh(|c| {
            c.replace_catalog(catalog(&[USER, A, B]));
            c.replace_bus_policies(order(&[POINT, FILES]));
            c.upsert_sources(vec![
                source(USER, &Arc::new(Probe::default()), &[]),
                layer(A, &a, &[1, 3], true),
                layer(B, &b, &[1, 2], true).with_stream_handlers(vec![
                    stream(POINT, Some(1)),
                    stream(POINT, Some(2)),
                    stream(FILES, None),
                ]),
            ])
        })
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let id = engine.create(create_spec(None, dir.path())).await.unwrap();
    let open = async |ctx: CallContext, target: StreamTarget<'_>, preferred, allowed: bool| {
        let request = StreamRequest {
            stream_id: 5,
            limits: StreamLimits {
                delivery_class: 1,
                session_bytes: 1024,
                total_bytes: 2048,
                session_records: 16,
                total_records: 32,
            },
            metadata: Vec::new(),
        };
        engine
            .open_bus_stream(ctx, target, preferred, request, |_, _| allowed)
            .await
    };
    let (one, two, four) = (contract(1), contract(2), contract(4));
    let exact = StreamTarget::Contract;

    // Only B offers revision 2. Both offer 1, and A comes first.
    let opened = open(context(id), exact(&two), None, true).await.unwrap();
    assert_eq!((&*opened.provider, &opened.spec), (B, &Some(contract(2))));
    assert_eq!(opened.peer.downcast_ref::<u64>(), Some(&5));
    let seen = b.last();
    assert_eq!((seen.access, seen.stack_cursor), (Access::Contract, 1));
    assert_eq!(seen.mount_point.as_deref(), Some(POINT));
    assert_eq!(seen.call_chain.hops.last().unwrap().instance_id, 9);
    let point = open(context(id), StreamTarget::Point(POINT), Some(B), true)
        .await
        .unwrap();
    assert_eq!(point.spec, Some(contract(2)), "the newest contract");
    assert_eq!(b.last().access, Access::Point);

    let error = async |target, preferred, allowed| {
        let opened = open(context(id), target, preferred, allowed).await;
        opened.err().unwrap()
    };
    // The order of the mount does not choose between equal contracts.
    assert_eq!(error(exact(&one), None, true).await, Error::Ambiguous);
    assert_eq!(error(exact(&one), Some(A), true).await, Error::Unsupported);
    assert!(open(context(id), exact(&one), Some(B), true).await.is_ok());
    assert_eq!(error(exact(&four), None, true).await, Error::Incompatible);
    assert_eq!(error(exact(&one), None, false).await, Error::Missing);
    let files = StreamTarget::Point(FILES);
    assert_eq!(error(files, None, true).await, Error::Unsupported);
    assert_eq!(error(files, Some(B), false).await, Error::Denied);
    let nobody = StreamTarget::Point("hya.api/nobody");
    assert_eq!(error(nobody, None, true).await, Error::Missing);
    // A provider cannot open its own layer, nor one already on the chain.
    let own = CallContext::new(id, B, 9, 0, CancellationToken::new());
    let refused = open(own, files, None, true).await.err();
    assert_eq!(refused, Some(Error::Unsupported), "A is on top");
    let own = CallContext::new(id, B, 9, 0, CancellationToken::new());
    let refused = open(own, files, Some(B), true).await.err();
    assert_eq!(refused, Some(Error::Denied));
    let mut looped = context(id);
    looped.call_chain = looped.call_chain.enter_hop(9, FILES).unwrap();
    let refused = open(looped, files, Some(B), true).await.err();
    assert_eq!(refused, Some(Error::Unavailable));

    // An open stream counts as session work, which revokes it.
    assert!(engine.has_active_service_work(id));
    engine.cancel_service_work(id).await;
    assert!(opened.work.cancellation().is_cancelled());
    drop((opened, point));
    assert!(!engine.has_active_service_work(id));

    // Released work leaves the session idle, but ends with it all the same.
    let start = async || {
        let opened = open(context(id), exact(&two), None, true).await;
        opened.unwrap().work
    };
    let (mut work, other) = (start().await, start().await);
    work.release();
    work.release();
    assert!(engine.has_active_service_work(id), "the other one counts");
    drop(other);
    assert!(!engine.has_active_service_work(id));
    engine.wait_service_work_idle(id).await.unwrap();
    engine.cancel_service_work(SessionId::new()).await;
    assert!(!work.cancellation().is_cancelled());
    assert!(!engine.cancel_service_work(id).await, "nothing was busy");
    assert!(work.cancellation().is_cancelled());
    let mut next = start().await;
    assert!(!next.cancellation().is_cancelled());
    next.release();
    drop(work);
    engine.forget_deleted_session_scopes(&[id]);
    assert!(next.cancellation().is_cancelled());
}
