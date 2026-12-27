use super::*;

mod prepared;
mod turns;
use std::sync::atomic::{AtomicUsize, Ordering};

#[tokio::test]
async fn unconfigured_host_retains_negotiation_and_default_outcomes() {
    use abi::HostRuntime as _;
    let host = Arc::new(abi::NoHost);
    let rpc = runtime_host_rpc("test/bundle", host.clone(), None);
    assert_eq!(
        rpc.interfaces,
        [
            ("hya.native.v3.host.SessionStore", 1, 1),
            ("hya.native.v3.host.BundleStorage", 2, 1),
            ("hya.native.v3.host.TurnRunner", 3, 2),
            ("hya.native.v3.host.ModelCaller", 4, 1),
            ("hya.native.v3.host.EventBus", 5, 1),
            ("hya.native.v3.host.CatalogReader", 6, 2),
            ("hya.native.v3.host.ExtensionRegistry", 7, 1),
            ("hya.native.v3.host.ToolHost", 13, 2),
            ("hya.native.v3.host.BusyLeases", 10, 1),
            ("hya.native.v3.host.ProviderAccounts", 14, 1),
            ("hya.native.v3.host.Interactions", 15, 1),
        ]
    );
    let id = SessionId::new();
    assert!(!host.session_exists(id).await.unwrap());
    assert!(host.session_metadata(id).await.unwrap().is_none());
    assert!(host.read_events(id, None, None).await.unwrap().is_empty());
    assert!(matches!(
        host.turn_status(id).await,
        Ok(abi::TurnStatus::Idle)
    ));
    assert!(matches!(
        host.append_events(id, None, vec![]).await,
        Err(abi::HostError::Unavailable(_))
    ));
    let caller = p::AgentName::new("caller");
    host.authorize_agent_run(id, &caller, &caller)
        .await
        .unwrap();
    assert!(matches!(
        host.authorize_permission(Action::Tool, Resource::Tool("probe".into()), None, true)
            .await,
        Err(abi::HostError::PermissionDenied(_))
    ));
    let dispatch = rpc.dispatch.unwrap();
    for (bundle, expected) in [
        ("", STATUS_OK),
        ("test/bundle", STATUS_OK),
        ("other/bundle", STATUS_PERMISSION_DENIED),
    ] {
        let call = Incoming::for_test(CallOptions {
            interface_id: catalog_reader::ID,
            method_id: catalog_reader::BUNDLE_CONFIG.id.method,
            encoding: ENCODING_PROTOBUF,
            context_token: 0,
            budget_ns: 0,
            deadline_mono_ns: 0,
        });
        let pkt = Packet::<_, Attachment>::new(h::BundleConfigRequest {
            bundle: bundle.into(),
            ..Default::default()
        })
        .encode(ENCODING_PROTOBUF)
        .unwrap();
        assert_eq!(dispatch(call, pkt).await.code, expected);
    }
}

struct CountingHost {
    appended: Arc<AtomicUsize>,
}

impl abi::HostRuntime for CountingHost {
    fn append_extension_event<'a>(
        &'a self,
        session: SessionId,
        bundle: &'a str,
        kind: &'a str,
        payload: Value,
        claim: Option<ActorClaim>,
    ) -> BoxFuture<'a, std::result::Result<p::Envelope, abi::HostError>> {
        assert_eq!(claim.unwrap().actor_id, session);
        let event = p::Event::Extension {
            session,
            bundle: bundle.into(),
            kind: kind.into(),
            payload,
        };
        Box::pin(async move {
            Ok(self
                .append_events(session, claim, vec![event])
                .await?
                .remove(0))
        })
    }

    fn append_events<'a>(
        &'a self,
        _session: SessionId,
        _claim: Option<p::ActorClaim>,
        events: Vec<p::Event>,
    ) -> BoxFuture<'a, std::result::Result<Vec<p::Envelope>, abi::HostError>> {
        let appended = Arc::clone(&self.appended);
        Box::pin(async move {
            let start = appended.fetch_add(events.len(), Ordering::SeqCst) as u64;
            Ok(events
                .into_iter()
                .enumerate()
                .map(|(idx, event)| p::Envelope {
                    seq: p::EventSeq(start + idx as u64 + 1),
                    ts_millis: 1_700_000_000_000,
                    event,
                })
                .collect())
        })
    }
}

#[tokio::test]
async fn tool_can_append_its_own_extension_only_with_its_calling_turns_fence() {
    use crate::tool::{PermissionPlane, PermissionPolicy, ToolCtx};

    let id = "third-party/tool";
    let session = SessionId::new();
    let claim = ActorClaim {
        actor_id: session,
        epoch: ActorEpoch::from_storage(3),
        owner_run_id: p::OwnerRunId::new(),
    };
    let fence = wire_actor_claim(claim, id);
    let mut ctx = ToolCtx::new(
        std::env::temp_dir(),
        PermissionPlane::new(PermissionPolicy::default()).0,
        CancellationToken::new(),
    );
    ctx.session = Some(session);
    ctx.operation = ctx.operation.with_actor_claim(Some(claim));
    let tool = Arc::new(ToolScope {
        ctx,
        name: "test".into(),
        metadata: bundle::ToolCallContext {
            session: session.to_string(),
            fence: Some(fence.clone()),
            ..Default::default()
        },
        expired: CancellationToken::new(),
        reserve: None,
        extend: None,
        effects: Default::default(),
        reverse_calls: Default::default(),
        permit: Default::default(),
    });
    let appended = Arc::new(AtomicUsize::new(0));
    let host = Arc::new(CountingHost {
        appended: appended.clone(),
    });
    let dispatch = runtime_host_rpc(id, host, None).dispatch.unwrap();
    let append = |target: SessionId, bundle: &str, fence: w::SessionFence| {
        let call = Incoming::for_test(CallOptions {
            interface_id: session_store::ID,
            method_id: session_store::APPEND_EXTENSION_EVENT.id.method,
            encoding: ENCODING_PROTOBUF,
            context_token: 1,
            budget_ns: 0,
            deadline_mono_ns: 0,
        });
        call.set_test_scope(super::super::scope::Scope {
            tool: Some(tool.clone()),
            ..Default::default()
        });
        let mut pkt = Packet::<_, Attachment>::new(h::AppendExtensionEventRequest {
            session: target.to_string(),
            bundle: bundle.into(),
            kind: "note".into(),
            fence: Some(fence),
            payload: None,
        });
        pkt.message.payload = Some(json(&mut pkt, &serde_json::json!({})).unwrap());
        dispatch(call, pkt.encode(ENCODING_PROTOBUF).unwrap())
    };
    assert_eq!(append(session, id, fence.clone()).await.code, STATUS_OK);
    assert_ne!(
        append(SessionId::new(), id, fence.clone()).await.code,
        STATUS_OK
    );
    assert_eq!(
        append(session, "other/tool", fence.clone()).await.code,
        STATUS_PERMISSION_DENIED
    );
    let mut stale = fence.clone();
    stale.epoch -= 1;
    assert_ne!(append(session, id, stale).await.code, STATUS_OK);
    tool.expired.cancel();
    assert_eq!(append(session, id, fence).await.code, STATUS_CANCELLED);
    assert_eq!(appended.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn append_events_denies_kernel_owned_events_and_accepts_extensions() {
    use w::event::Payload;

    let appended = Arc::new(AtomicUsize::new(0));
    let host: Arc<dyn abi::HostRuntime> = Arc::new(CountingHost {
        appended: Arc::clone(&appended),
    });
    let rpc = runtime_host_rpc("third-party/bundle", host, None);
    let dispatch = rpc.dispatch.expect("dispatch installed");
    let sess = SessionId::new();
    let append = |payload: Option<Payload>| {
        let mut pkt = Packet::<_, Attachment>::new(h::AppendEventsRequest {
            session: sess.to_string(),
            fence: None,
            events: vec![],
        });
        let payload = payload.unwrap_or_else(|| {
            Payload::Extension(w::EventExtension {
                bundle: "third-party/bundle".into(),
                kind: "note".into(),
                payload: Some(
                    pkt.attach(Attachment::Bytes {
                        media: MEDIA_JSON,
                        data: b"{}".to_vec(),
                    })
                    .unwrap(),
                ),
            })
        });
        pkt.message.events.push(w::Event {
            payload: Some(payload),
        });
        let call = Incoming::for_test(CallOptions {
            interface_id: session_store::ID,
            method_id: session_store::APPEND_EVENTS.id.method,
            encoding: ENCODING_PROTOBUF,
            context_token: 0,
            budget_ns: 0,
            deadline_mono_ns: 0,
        });
        dispatch(call, pkt.encode(ENCODING_PROTOBUF).unwrap())
    };
    for payload in [
        Payload::SessionPermissionModeSet(w::SessionPermissionModeSet {
            mode: "yolo".into(),
        }),
        Payload::SessionArchived(w::SessionArchived::default()),
        Payload::SessionUnarchived(w::Empty {}),
        Payload::TurnBindingRecorded(w::TurnBindingRecorded::default()),
    ] {
        let denied = append(Some(payload)).await;
        assert_eq!(denied.code, STATUS_PERMISSION_DENIED, "{}", denied.message);
        assert_eq!(appended.load(Ordering::SeqCst), 0);
    }
    assert_eq!(append(None).await.code, STATUS_OK);
    assert_eq!(appended.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn append_events_rejects_oversized_response_before_persisting() {
    let appended = Arc::new(AtomicUsize::new(0));
    let host: Arc<dyn abi::HostRuntime> = Arc::new(CountingHost {
        appended: Arc::clone(&appended),
    });
    let rpc = runtime_host_rpc("test/bundle", host, None);
    let dispatch = rpc.dispatch.expect("dispatch installed");
    let sess = SessionId::new();

    for encoding in [ENCODING_PROTOBUF, ENCODING_PROTOJSON] {
        // Many tiny `SessionTitled` events fit inside the 64 KiB request
        // channel limit, yet their encoded `AppendEventsResponse` envelopes
        // (adding seq + ts_millis + wrapper per event) exceed 64 KiB.
        let count = if encoding == ENCODING_PROTOBUF {
            1_800
        } else {
            900
        };
        let req = h::AppendEventsRequest {
            session: sess.to_string(),
            fence: None,
            events: (0..count)
                .map(|_| w::Event {
                    payload: Some(w::event::Payload::SessionTitled(w::SessionTitled {
                        title: "t".into(),
                    })),
                })
                .collect(),
        };
        let pkt = Packet::<_, Attachment>::new(req).encode(encoding).unwrap();
        assert!(
            pkt.message.len() <= HOST_MESSAGE_BYTES,
            "request ({}) must fit inside 64 KiB limit for encoding {encoding}",
            pkt.message.len()
        );

        let call = Incoming::for_test(CallOptions {
            interface_id: session_store::ID,
            method_id: session_store::APPEND_EVENTS.id.method,
            encoding,
            context_token: 0,
            budget_ns: 0,
            deadline_mono_ns: 0,
        });
        let reply = dispatch(call, pkt).await;
        assert_eq!(
            reply.code, STATUS_RESOURCE_EXHAUSTED,
            "oversized append_events response must fail with RESOURCE_EXHAUSTED (encoding={encoding})"
        );
        assert_eq!(
            appended.load(Ordering::SeqCst),
            0,
            "append_events must not persist any event when response would exceed 64 KiB (encoding={encoding})"
        );
    }

    // A smaller batch that fits within the 64 KiB response budget succeeds.
    let small_req = h::AppendEventsRequest {
        session: sess.to_string(),
        fence: None,
        events: (0..5)
            .map(|i| w::Event {
                payload: Some(w::event::Payload::SessionTitled(w::SessionTitled {
                    title: format!("ok-{i}"),
                })),
            })
            .collect(),
    };
    let pkt = Packet::<_, Attachment>::new(small_req)
        .encode(ENCODING_PROTOBUF)
        .unwrap();
    let call = Incoming::for_test(CallOptions {
        interface_id: session_store::ID,
        method_id: session_store::APPEND_EVENTS.id.method,
        encoding: ENCODING_PROTOBUF,
        context_token: 0,
        budget_ns: 0,
        deadline_mono_ns: 0,
    });
    let reply = dispatch(call, pkt).await;
    assert_eq!(reply.code, STATUS_OK);
    assert_eq!(appended.load(Ordering::SeqCst), 5);
}

#[test]
fn sdk_and_host_share_wire_bytes_and_budget_boundaries() {
    use hya_native_v3_wire::{bundle_runtime::AttachmentData, conversion as sdk};
    use w::provider::MessageSegment;

    for encoding in [ENCODING_PROTOBUF, ENCODING_PROTOJSON] {
        for (total, part_limit) in [
            (1023, 1025),
            (1024, 1025),
            (1025, 1025),
            (16383, 1024),
            (16384, 1024),
            (16385, 1024),
        ] {
            let mut host = Request::<MessageSegment>::default();
            let mut peer = Packet::<MessageSegment, AttachmentData>::default();
            let (mut left, mut right) = (PACKET_INLINE_TEXT_BUDGET, sdk::PACKET_INLINE_TEXT_BUDGET);
            for start in (0..total).step_by(part_limit) {
                let msg = p::Message::User {
                    id: MessageId::new(),
                    parts: vec![p::Part::Text {
                        id: p::PartId::new(),
                        text: "x".repeat(part_limit.min(total - start)),
                    }],
                };
                let a = encode_v3_message_with_budget(&mut host, &msg, &mut left).unwrap();
                let b = sdk::encode_message_with_budget(&mut peer, &msg, &mut right).unwrap();
                assert_eq!(a, b);
                assert_eq!(decode_v3_message(&host, &b).unwrap(), msg);
                assert_eq!(sdk::decode_message(&peer, &a).unwrap(), msg);
                host.message.messages.push(a);
                peer.message.messages.push(b);
            }
            let spills = matches!(total, 1025 | 16385);
            assert_eq!(left, right);
            assert_eq!(
                left,
                if total == 1025 {
                    16384
                } else {
                    16384_usize.saturating_sub(total)
                }
            );
            assert_eq!(host.attachments.len(), usize::from(spills));
            if spills {
                assert!(matches!(
                    host.attachments[0],
                    Attachment::Bytes {
                        media: MEDIA_TEXT,
                        ..
                    }
                ));
            }
            let payload = serde_json::json!({"key": "原始值"});
            let a = json(&mut host, &payload).unwrap();
            let b = sdk::json(&mut peer, &payload).unwrap();
            assert_eq!(a, b);
            assert!(matches!(
                host.attachments.last().unwrap(),
                Attachment::Slab(_)
            ));
            assert_eq!(body(&host, &Some(b)).unwrap(), payload);
            assert_eq!(sdk::body(&peer, &Some(a)).unwrap(), payload);
            let bad = Some(w::AttachmentRef { index: u32::MAX });
            assert_eq!(body(&host, &bad).unwrap_err().code, STATUS_INVALID_ARGUMENT);
            assert_eq!(
                sdk::body(&peer, &bad).unwrap_err().code,
                STATUS_INVALID_ARGUMENT
            );
            let host = host.encode(encoding).unwrap();
            let peer = peer.encode(encoding).unwrap();
            assert_eq!(host.message, peer.message);
            assert_eq!(host.attachments.len(), peer.attachments.len());
            for (a, b) in host.attachments.iter().zip(peer.attachments.iter()) {
                assert_eq!((a.media(), a.bytes()), (b.media(), b.bytes()));
            }
        }
    }
}

#[test]
fn control_and_batch_limits_count_encoded_bytes_only() {
    for max in [HOST_MESSAGE_BYTES, BATCH_MESSAGE_BYTES] {
        for size in [max - 1, max, max + 1] {
            let packet = Packet {
                message: vec![0; size],
                attachments: vec![Attachment::borrowed(MEDIA_TEXT, vec![0; max + 1])],
            };
            let result = bounded_with(packet, max);
            if size > max {
                assert_eq!(result.unwrap_err().code, STATUS_RESOURCE_EXHAUSTED);
            } else {
                assert_eq!(result.unwrap().message.len(), size);
            }
        }
    }
}

#[tokio::test]
async fn priced_usage_is_bounded_before_the_first_write() {
    let session = SessionId::new();
    for encoding in [ENCODING_PROTOBUF, ENCODING_PROTOJSON] {
        for purpose in [p::UsagePurpose::Title, p::UsagePurpose::Compaction] {
            let event = p::Event::UsageRecorded {
                session,
                message: None,
                step: None,
                model: "demo/model".into(),
                purpose,
                tokens: p::TokenUsage::default(),
                cost: None,
            };
            let mut priced = event.clone();
            if let p::Event::UsageRecorded { cost, .. } = &mut priced {
                *cost = Some(0.01234567890123456);
            }
            // Find a count one envelope over the channel limit after pricing.
            let mut dry = Request::<h::AppendEventsResponse>::default();
            let envelope = bounded_envelope(
                &mut dry,
                &p::Envelope {
                    seq: p::EventSeq(i64::MAX as u64),
                    ts_millis: 1_700_000_000_000,
                    event: priced,
                },
                encoding,
            )
            .unwrap();
            let bytes = |count| {
                Packet::<_, Attachment>::new(h::AppendEventsResponse {
                    envelopes: vec![envelope.clone(); count],
                })
                .encode(encoding)
                .unwrap()
                .message
                .len()
            };
            let count = (HOST_MESSAGE_BYTES - bytes(1)) / (bytes(2) - bytes(1)) + 2;
            assert!(bytes(count - 1) <= HOST_MESSAGE_BYTES);
            assert!(bytes(count) > HOST_MESSAGE_BYTES);
            let appended = Arc::new(AtomicUsize::new(0));
            let rpc = runtime_host_rpc(
                "test/bundle",
                Arc::new(CountingHost {
                    appended: appended.clone(),
                }),
                None,
            );
            let mut req = Request::<h::AppendEventsRequest>::default();
            req.message.session = session.to_string();
            for _ in 0..count {
                let item = encode_event(&mut req, &event).unwrap();
                req.message.events.push(item);
            }
            let pkt = req.encode(encoding).unwrap();
            assert!(pkt.message.len() <= HOST_MESSAGE_BYTES);
            let call = Incoming::for_test(CallOptions {
                interface_id: session_store::ID,
                method_id: session_store::APPEND_EVENTS.id.method,
                encoding,
                context_token: 0,
                budget_ns: 0,
                deadline_mono_ns: 0,
            });
            let send = rpc.dispatch.unwrap();
            let reply = send(call.clone(), pkt).await;
            assert_eq!(appended.load(Ordering::SeqCst), 0, "encoding={encoding}");
            assert_eq!(reply.code, STATUS_RESOURCE_EXHAUSTED);

            let mut single = Request::<h::AppendEventsRequest>::default();
            single.message.session = session.to_string();
            let item = encode_event(&mut single, &event).unwrap();
            single.message.events.push(item);
            assert_eq!(
                send(call, single.encode(encoding).unwrap()).await.code,
                STATUS_OK
            );
            assert_eq!(appended.load(Ordering::SeqCst), 1);
        }
    }
}

#[tokio::test]
async fn interaction_failure_is_dispatched_once_and_keeps_the_calling_bundle() {
    use abi::{HostError, HostRuntime as _, ports::Call};

    #[derive(Default)]
    struct Queue(AtomicUsize);
    impl ports::Interactions for Queue {
        fn list_interactions<'a>(
            &'a self,
            _: &'a str,
            _: Option<SessionId>,
        ) -> Call<'a, Vec<abi::PendingInteraction>> {
            unreachable!()
        }
        fn respond_interaction<'a>(
            &'a self,
            caller: &'a str,
            request: abi::InteractionResponse,
        ) -> Call<'a, ()> {
            assert_eq!((caller, request.id.as_str()), ("test/caller", "request"));
            self.0.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Err(HostError::NotFound("unknown interaction".into())) })
        }
    }
    let queue = Arc::new(Queue::default());
    let ports = ports::HostPorts {
        interactions: queue.clone(),
        ..ports::HostPorts::from_runtime(Arc::new(abi::NoHost))
    };
    let request = || abi::InteractionResponse {
        id: "request".into(),
        reply: None,
    };
    let direct = ports
        .interactions
        .respond_interaction("test/caller", request())
        .await;
    assert_eq!(queue.0.load(Ordering::SeqCst), 1);
    assert_eq!(
        ports.respond_interaction("test/caller", request()).await,
        direct
    );
    assert!(matches!(direct, Err(HostError::NotFound(_))));
    assert_eq!(queue.0.load(Ordering::SeqCst), 2);
    let rpc = runtime_host_rpc_with_ports("test/caller", ports, None, None);
    let call = Incoming::for_test(CallOptions {
        interface_id: interactions::ID,
        method_id: interactions::RESPOND_INTERACTION.id.method,
        encoding: ENCODING_PROTOJSON,
        context_token: 0,
        budget_ns: 0,
        deadline_mono_ns: 0,
    });
    let pkt = Request::new(h::RespondInteractionRequest {
        id: "request".into(),
        ..Default::default()
    });
    let reply = rpc.dispatch.unwrap()(call, pkt.encode(ENCODING_PROTOJSON).unwrap()).await;
    assert_eq!(reply.code, STATUS_NOT_FOUND);
    assert_eq!(queue.0.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn account_switch_failure_has_one_attempt_per_entry_point() {
    use abi::{
        HostError, HostRuntime as _, ProviderAccountCandidate, ProviderAccountProbeResult,
        ports::Call,
    };

    #[derive(Default)]
    struct Accounts(AtomicUsize);
    impl ports::ProviderAccounts for Accounts {
        fn list_provider_accounts<'a>(
            &'a self,
            _: Option<&'a str>,
        ) -> Call<'a, Vec<(String, Vec<ProviderAccountCandidate>)>> {
            unreachable!()
        }
        fn set_active_provider_account<'a>(
            &'a self,
            provider: &'a str,
            account: &'a str,
        ) -> Call<'a, ProviderAccountCandidate> {
            assert_eq!((provider, account), ("local", "unknown"));
            self.0.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Err(HostError::NotFound("account".into())) })
        }
        fn probe_provider_account<'a>(
            &'a self,
            _: &'a str,
            _: &'a str,
        ) -> Call<'a, ProviderAccountProbeResult> {
            unreachable!()
        }
    }
    let accounts = Arc::new(Accounts::default());
    let host = ports::HostPorts {
        accounts: accounts.clone(),
        ..ports::HostPorts::from_runtime(Arc::new(abi::NoHost))
    };
    let err = host
        .accounts
        .set_active_provider_account("local", "unknown")
        .await
        .unwrap_err();
    assert_eq!(accounts.0.load(Ordering::SeqCst), 1);
    assert_eq!(
        host.set_active_provider_account("local", "unknown")
            .await
            .unwrap_err(),
        err
    );
    assert_eq!(err, HostError::NotFound("account".into()));
    assert_eq!(accounts.0.load(Ordering::SeqCst), 2);
}

// A session catalog follows its pinned bundle generation while `get_bundle`
// alone reads the current one. After the shared registry is rewritten (for
// example by `hya update`), the bundle SDK must still find the descriptor's
// digest when it fetches each bundle on the same call context.
#[tokio::test]
async fn get_bundle_answers_from_the_catalog_served_to_its_call_context() {
    fn bundle(digest: &str) -> p::bundle::Bundle {
        serde_json::from_value(serde_json::json!({
            "format_version": 1,
            "identity": {"id": "hya/agent-channels", "version": "1", "publisher": "hya"},
            "digest": digest, "agents": [], "tools": [], "skills": [], "mcp": [], "hooks": [],
            "extensions": [], "schemas": [], "process": null, "apis": [], "permission_modes": [],
        }))
        .unwrap()
    }
    struct Rewritten;
    impl abi::HostRuntime for Rewritten {
        fn resolve_scope_catalog<'a>(
            &'a self,
            _: Option<SessionId>,
            _: Option<&'a Path>,
        ) -> BoxFuture<'a, std::result::Result<abi::ScopeCatalogSnapshot, abi::HostError>> {
            Box::pin(async {
                Ok(abi::ScopeCatalogSnapshot {
                    workdir: PathBuf::new(),
                    project_roots: Vec::new(),
                    bundles: vec![bundle("sha256:pinned")],
                    runtime_fingerprint: "fp".into(),
                    diagnostics: Vec::new(),
                })
            })
        }
        fn get_bundle<'a>(
            &'a self,
            _: &'a str,
        ) -> BoxFuture<'a, std::result::Result<Option<p::bundle::Bundle>, abi::HostError>> {
            Box::pin(async { Ok(Some(bundle("sha256:current"))) })
        }
    }
    let rpc = runtime_host_rpc("hya/agent-channels", Arc::new(Rewritten), None);
    let dispatch = rpc.dispatch.unwrap();
    let opts = |method, context_token| CallOptions {
        interface_id: catalog_reader::ID,
        method_id: method,
        encoding: ENCODING_PROTOBUF,
        context_token,
        budget_ns: 0,
        deadline_mono_ns: 0,
    };
    let get = |token| {
        let pkt = Packet::<_, Attachment>::new(h::GetBundleRequest {
            id: "hya/agent-channels".into(),
            field_mask: None,
        })
        .encode(ENCODING_PROTOBUF)
        .unwrap();
        let reply = dispatch(
            Incoming::for_test(opts(catalog_reader::GET_BUNDLE.id.method, token)),
            pkt,
        );
        async move {
            let reply = reply.await;
            assert_eq!(reply.code, STATUS_OK, "{}", reply.message);
            reply
                .payload
                .decode::<h::GetBundleResponse>(ENCODING_PROTOBUF)
                .unwrap()
                .message
                .bundle
                .unwrap()
                .digest
        }
    };
    for token in [0, 41] {
        let pkt = Packet::<_, Attachment>::new(h::ResolveScopeCatalogRequest {
            session: Some(SessionId::new().to_string()),
            ..Default::default()
        })
        .encode(ENCODING_PROTOBUF)
        .unwrap();
        let reply = dispatch(
            Incoming::for_test(opts(catalog_reader::RESOLVE_SCOPE_CATALOG.id.method, token)),
            pkt,
        )
        .await;
        assert_eq!(reply.code, STATUS_OK, "{}", reply.message);
        let listed = reply
            .payload
            .decode::<h::ResolveScopeCatalogResponse>(ENCODING_PROTOBUF)
            .unwrap()
            .message
            .bundles;
        assert_eq!(listed[0].digest, "sha256:pinned");
    }
    // The call scope that read the catalog sees the same prepared bundle.
    assert_eq!(get(41).await, "sha256:pinned");
    // Other calls, including unscoped ones that share token 0, read the
    // current binding.
    assert_eq!(get(42).await, "sha256:current");
    assert_eq!(get(0).await, "sha256:current");
}

// Bundles built with an SDK before 4.0.0 decode every peer manifest and reject
// unknown fields. A single bundle with `mounts` must not break their turns.
#[tokio::test]
async fn peer_manifest_stays_readable_for_bundles_that_predate_mounts() {
    struct Mounted;
    impl abi::HostRuntime for Mounted {
        fn get_bundle<'a>(
            &'a self,
            _: &'a str,
        ) -> BoxFuture<'a, std::result::Result<Option<p::bundle::Bundle>, abi::HostError>> {
            Box::pin(async {
                Ok(Some(
                    serde_json::from_value(serde_json::json!({
                        "format_version": 1,
                        "identity": {"id": "hya/new", "version": "1", "publisher": "hya"},
                        "mounts": {"exports": []},
                        "digest": "sha256:new", "agents": [], "tools": [], "skills": [], "mcp": [],
                        "hooks": [], "extensions": [], "schemas": [], "process": null, "apis": [],
                        "permission_modes": [],
                    }))
                    .unwrap(),
                ))
            })
        }
    }
    let rpc = runtime_host_rpc("hya/old", Arc::new(Mounted), None);
    let pkt = Packet::<_, Attachment>::new(h::GetBundleRequest {
        id: "hya/new".into(),
        field_mask: Some(w::FieldMask {
            paths: vec!["digest".into(), "manifest".into()],
        }),
    })
    .encode(ENCODING_PROTOBUF)
    .unwrap();
    let opts = CallOptions {
        interface_id: catalog_reader::ID,
        method_id: catalog_reader::GET_BUNDLE.id.method,
        encoding: ENCODING_PROTOBUF,
        context_token: 0,
        budget_ns: 0,
        deadline_mono_ns: 0,
    };
    let reply = rpc.dispatch.unwrap()(Incoming::for_test(opts), pkt).await;
    assert_eq!(reply.code, STATUS_OK, "{}", reply.message);
    let reply = reply
        .payload
        .decode::<h::GetBundleResponse>(ENCODING_PROTOBUF)
        .unwrap();
    let found = reply.message.bundle.as_ref().unwrap();
    let manifest: Value = serde_json::from_slice(
        reply
            .attachment(found.manifest.as_ref().unwrap())
            .unwrap()
            .bytes(),
    )
    .unwrap();
    assert_eq!(manifest.get("mounts"), None);
    // The SDK compares this digest with the descriptor's.
    assert_eq!(manifest["digest"], "sha256:new");
    assert_eq!(found.digest, "sha256:new");
}
