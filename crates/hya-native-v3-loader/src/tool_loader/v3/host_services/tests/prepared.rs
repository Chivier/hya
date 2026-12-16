use super::*;
use abi::{BundleApiInvocation, BundleApiResult, HostError, HostRuntime as _, ports::Call};

#[derive(Default)]
struct Extensions(AtomicUsize);
impl ports::ExtensionDispatch for Extensions {
    fn has_bundle<'a>(&'a self, _: &'a str) -> Call<'a, bool> {
        Box::pin(async { Ok(true) })
    }
    fn invoke_bundle_api(&self, call: BundleApiInvocation) -> Call<'_, BundleApiResult> {
        self.0.fetch_add(1, Ordering::SeqCst);
        assert_eq!(call.bundle, "test/target");
        Box::pin(async { Err(HostError::PermissionDenied("private".into())) })
    }
    fn has_hook<'a>(&'a self, _: Option<SessionId>, _: &'a str) -> Call<'a, bool> {
        unreachable!()
    }
    fn invoke_hook<'a>(
        &'a self,
        _: Option<SessionId>,
        _: &'a str,
        _: Value,
    ) -> Call<'a, Option<Value>> {
        unreachable!()
    }
}

struct Offers(AtomicUsize, p::Event);
impl PreparedApi for Offers {
    fn invoke(&self, call: BundleApiInvocation) -> Call<'_, PreparedApiReply> {
        self.0.fetch_add(1, Ordering::SeqCst);
        assert_eq!(call.bundle, "test/target");
        Box::pin(async {
            Ok((
                BundleApiResult {
                    status: 200,
                    body: Value::Null,
                },
                vec![self.1.clone()],
            ))
        })
    }
}

#[derive(Default)]
struct FailingStore(AtomicUsize);
impl ports::SessionCommit for FailingStore {
    fn append_batch(&self, batch: abi::AppendBatch) -> Call<'_, abi::AppendedBatch> {
        self.0.fetch_add(1, Ordering::SeqCst);
        assert_eq!(batch.events.len(), 1);
        Box::pin(async { Err(HostError::Storage("rolled back".into())) })
    }
    fn append_events(
        &self,
        _: SessionId,
        _: Option<ActorClaim>,
        _: Vec<p::Event>,
    ) -> Call<'_, Vec<p::Envelope>> {
        unreachable!()
    }
    fn append_extension_event<'a>(
        &'a self,
        _: SessionId,
        _: &'a str,
        _: &'a str,
        _: Value,
        _: Option<ActorClaim>,
    ) -> Call<'a, p::Envelope> {
        unreachable!()
    }
    fn publish_extension<'a>(
        &'a self,
        _: SessionId,
        _: &'a str,
        _: &'a str,
        _: Value,
    ) -> Call<'a, ()> {
        unreachable!()
    }
}

#[tokio::test]
async fn ordinary_calls_and_prepared_grants_are_disjoint_and_generation_scoped() {
    let session = SessionId::new();
    let event = p::Event::Extension {
        session,
        bundle: "test/target".into(),
        kind: "offered".into(),
        payload: serde_json::json!({"data": 1}),
    };
    let extensions = Arc::new(Extensions::default());
    let commits = Arc::new(FailingStore::default());
    let offers = Arc::new(Offers(AtomicUsize::new(0), event.clone()));
    let host = ports::HostPorts {
        extensions: extensions.clone(),
        commits: commits.clone(),
        ..ports::HostPorts::from_runtime(Arc::new(abi::NoHost))
    };
    let invoke = || BundleApiInvocation {
        bundle: "test/target".into(),
        method: p::bundle::ApiMethod::Post,
        session: Some(session),
        path: "/offer".into(),
        query: Default::default(),
        body: Value::Null,
    };
    assert!(host.has_bundle("test/target").await.unwrap());
    let error = host
        .extensions
        .invoke_bundle_api(invoke())
        .await
        .unwrap_err();
    assert_eq!(extensions.0.load(Ordering::SeqCst), 1);
    assert_eq!(host.invoke_bundle_api(invoke()).await.unwrap_err(), error);
    assert!(matches!(error, HostError::PermissionDenied(_)));
    assert_eq!(extensions.0.load(Ordering::SeqCst), 2);

    let make = |api| {
        runtime_host_rpc_with_ports("test/caller", host.clone(), api, None)
            .dispatch
            .unwrap()
    };
    let ordinary = make(None);
    let first = make(Some(offers.clone()));
    let next = make(Some(offers.clone()));
    let mut call = Incoming::for_test(CallOptions {
        interface_id: extension_registry::ID,
        method_id: extension_registry::INVOKE_BUNDLE_API.id.method,
        encoding: ENCODING_PROTOBUF,
        context_token: 0,
        budget_ns: 0,
        deadline_mono_ns: 0,
    });
    let request = || {
        Request::new(w::BundleApiCall {
            bundle: "test/target".into(),
            method: w::HttpMethod::Post as i32,
            session: Some(session.to_string()),
            path: "/offer".into(),
            ..Default::default()
        })
        .encode(ENCODING_PROTOBUF)
        .unwrap()
    };
    assert_eq!(
        ordinary(call.clone(), request()).await.code,
        STATUS_PERMISSION_DENIED
    );
    assert_eq!(extensions.0.load(Ordering::SeqCst), 3);
    let reply = first(call.clone(), request()).await;
    assert_eq!(reply.code, STATUS_OK);
    let prepared = reply
        .payload
        .decode::<h::InvokeBundleApiResponse>(ENCODING_PROTOBUF)
        .unwrap();
    let token = prepared.message.prepared_events[0].capability.unwrap();
    assert_eq!(offers.0.load(Ordering::SeqCst), 1);
    assert_eq!(extensions.0.load(Ordering::SeqCst), 3);

    call.options.interface_id = session_store::ID;
    call.options.method_id = session_store::APPEND_BATCH.id.method;
    let batch = |copies| {
        let mut pkt = Request::<h::AppendBatchRequest>::default();
        for _ in 0..copies {
            let wire = encode_event(&mut pkt, &event).unwrap();
            pkt.message.events.push(h::EventWrite {
                session: session.to_string(),
                event: Some(wire),
                capability: Some(token),
            });
        }
        pkt.encode(ENCODING_PROTOBUF).unwrap()
    };
    // Reuse the very same incoming handle table: the dispatcher must still
    // reject the other generation. Neither this nor a duplicate consumes it.
    assert_eq!(
        next(call.clone(), batch(1)).await.code,
        STATUS_PERMISSION_DENIED
    );
    assert_eq!(
        first(call.clone(), batch(2)).await.code,
        STATUS_PERMISSION_DENIED
    );
    assert_eq!(commits.0.load(Ordering::SeqCst), 0);
    // A validated attempt spends the grant before storage, even on rollback.
    assert_eq!(first(call.clone(), batch(1)).await.code, STATUS_INTERNAL);
    assert_eq!(commits.0.load(Ordering::SeqCst), 1);
    assert_eq!(first(call, batch(1)).await.code, STATUS_PERMISSION_DENIED);
    assert_eq!(commits.0.load(Ordering::SeqCst), 1);

    let request = abi::AppendBatch {
        events: vec![(session, event)],
        ..Default::default()
    };
    let expected = host
        .commits
        .append_batch(request.clone())
        .await
        .unwrap_err();
    assert_eq!(commits.0.load(Ordering::SeqCst), 2);
    assert_eq!(host.append_batch(request).await.unwrap_err(), expected);
    assert_eq!(commits.0.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn batch_price_ceiling_is_checked_before_storage_in_both_encodings() {
    let session = SessionId::new();
    for encoding in [ENCODING_PROTOBUF, ENCODING_PROTOJSON] {
        for purpose in [p::UsagePurpose::Title, p::UsagePurpose::Compaction] {
            let event = p::Event::UsageRecorded {
                session,
                message: None,
                step: None,
                model: format!("demo/{}", "m".repeat(540)).into(),
                purpose,
                tokens: p::TokenUsage::default(),
                cost: None,
            };
            let mut priced_event = event.clone();
            if let p::Event::UsageRecorded { cost, .. } = &mut priced_event {
                *cost = Some(0.01234567890123456);
            }
            let priced = p::Envelope {
                seq: p::EventSeq(i64::MAX as u64),
                ts_millis: 1_700_000_000_000,
                event: priced_event,
            };
            let mut dry = Request::<h::AppendBatchResponse>::default();
            let item = bounded_envelope(&mut dry, &priced, encoding).unwrap();
            assert!(dry.attachments.is_empty());
            let bytes = |count| {
                Request::new(h::AppendBatchResponse {
                    envelopes: vec![item.clone(); count],
                    acquired: Vec::new(),
                })
                .encode(encoding)
                .unwrap()
                .message
                .len()
            };
            let count = (BATCH_MESSAGE_BYTES - bytes(1)) / (bytes(2) - bytes(1)) + 2;
            assert!(count <= MAX_BATCH_WRITES);
            assert!(bytes(count - 1) <= BATCH_MESSAGE_BYTES);
            assert!(bytes(count) > BATCH_MESSAGE_BYTES);
            let commits = Arc::new(FailingStore::default());
            let host = ports::HostPorts {
                commits: commits.clone(),
                ..ports::HostPorts::from_runtime(Arc::new(abi::NoHost))
            };
            let rpc = runtime_host_rpc_with_ports("test/caller", host, None, None);
            let call = Incoming::for_test(CallOptions {
                interface_id: session_store::ID,
                method_id: session_store::APPEND_BATCH.id.method,
                encoding,
                context_token: 0,
                budget_ns: 0,
                deadline_mono_ns: 0,
            });
            let mut pkt = Request::<h::AppendBatchRequest>::default();
            for _ in 0..count {
                let wire = encode_event(&mut pkt, &event).unwrap();
                pkt.message.events.push(h::EventWrite {
                    session: session.to_string(),
                    event: Some(wire),
                    capability: None,
                });
            }
            let input = pkt.encode(encoding).unwrap();
            assert!(input.message.len() <= BATCH_MESSAGE_BYTES);
            let reply = rpc.dispatch.unwrap()(call, input).await;
            assert_eq!(reply.code, STATUS_RESOURCE_EXHAUSTED);
            assert_eq!(commits.0.load(Ordering::SeqCst), 0);
        }
    }
}
