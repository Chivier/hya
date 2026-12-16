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
async fn failed_uri_effect_keeps_only_the_earlier_local_write() {
    use crate::tool::{PermissionModel, PermissionPlane, PermissionPolicy, ToolCtx};

    let dir = tempfile::tempdir().unwrap();
    let wd = dir.path().canonicalize().unwrap();
    let captured = Arc::new(std::sync::Mutex::new(Vec::new()));
    let scope = ToolScope {
        ctx: ToolCtx::new(
            wd.clone(),
            PermissionPlane::new(PermissionPolicy::with_mode(PermissionModel::Bypass)).0,
            CancellationToken::new(),
        ),
        name: "test".into(),
        metadata: Default::default(),
        expired: CancellationToken::new(),
        reserve: None,
        extend: Some(Arc::new({
            let captured = captured.clone();
            move |targets, write| {
                assert!(write);
                for target in targets {
                    let path = PathBuf::from(target);
                    if path.is_absolute() {
                        assert!(!path.exists());
                        captured.lock().unwrap().push(path);
                    }
                }
                Box::pin(async { Ok(()) })
            }
        })),
        effects: Default::default(),
        reverse_calls: Default::default(),
        permit: Default::default(),
    };
    let call = Incoming::for_test(CallOptions::default());
    let mut req = Request::default();
    let mut reply = Request::default();
    let first = text_att(&mut req, "partial".into()).unwrap();
    let second = json(&mut req, &serde_json::json!({})).unwrap();
    for (uri, content) in [("local://first", first), ("local://second", second)] {
        let effect = h::tool_effect::Effect::WriteUri(h::UriWriteEffect {
            uri: uri.into(),
            content: Some(content),
        });
        let result = apply_effect(&call, &scope, &mut req, &mut reply, Some(effect)).await;
        if uri == "local://first" {
            result.unwrap();
        } else {
            assert_eq!(result.unwrap_err().code, STATUS_INVALID_ARGUMENT);
        }
    }
    let first = wd.join(".hya/local/first");
    assert_eq!(std::fs::read_to_string(&first).unwrap(), "partial");
    assert_eq!(*captured.lock().unwrap(), [first]);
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
    let fence = super::super::exports::wire_actor_claim(claim, id);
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
        call.set_test_scope(super::super::control::Scope {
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

#[tokio::test]
async fn bundle_event_subscription_never_sees_compaction_progress() {
    use crate::tool::rewrite::CompactionHooks;

    use crate::engine::{AgentCatalog, EventBus, RuntimeRegistry, SessionEngine};
    use crate::tool::{PermissionPlane, PermissionPolicy, ToolRegistry};

    let agents = AgentCatalog::new(Arc::new(crate::bundle::BundleCatalog::default())).unwrap();
    let engine = SessionEngine::new(
        crate::store::SessionStore::connect_memory().await.unwrap(),
        Arc::new(hya_tools::provider::ProviderRouter::new()),
        Arc::new(RuntimeRegistry::new(
            ToolRegistry::default(),
            Arc::new(agents),
        )),
        PermissionPlane::new(PermissionPolicy::default()).0,
        EventBus::default(),
    );
    let session = SessionId::new();
    // `event_bus.subscribe` without `event_kinds`, fed as the backend feeds it.
    let filter = Arc::new(Filter {
        sessions: HashSet::from([session]),
        kinds: HashSet::new(),
        owners: HashSet::new(),
    });
    let interest = Arc::clone(&filter);
    let receiver = engine
        .bus()
        .subscribe_filtered(Arc::new(move |e| interest.matches(e)));
    let mut obs = Observations {
        receiver,
        filter,
        replay: None,
        catching_up: false,
        delivery: DELIVERY_LOSSLESS_ORDERED,
        sessions: ports::HostPorts::from_runtime(Arc::new(abi::NoHost)).sessions,
    };
    let mut stream = engine.bus().subscribe_session_arc(session);

    // One compaction: its start frame, then its end frame.
    drop(CompactionHooks::before(&engine, session, 0, false).await);
    engine.publish_envelopes(vec![p::Envelope {
        seq: p::EventSeq(1),
        ts_millis: 0,
        event: p::Event::SessionTitled {
            session,
            title: "after compaction".into(),
        },
    }]);

    let mut frames = 0;
    while stream.try_recv().is_ok() {
        frames += 1;
    }
    assert_eq!(frames, 3, "host stream: start, end, and the event");
    let items = obs.next().await.unwrap();
    assert_eq!(items.len(), 1, "bundle feed: only the event");
    assert!(matches!(items[0].event, p::Event::SessionTitled { .. }));
    self::ok_with(|out: &mut Request<stream::ObserverEvent>| {
        out.message.envelope = Some(bounded_envelope(out, &items[0], ENCODING_PROTOBUF)?);
        Ok(())
    })
    .expect("the subscription can encode everything it receives");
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
                    seq: p::EventSeq(u64::MAX),
                    ts_millis: i64::MIN,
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
            let count = HOST_MESSAGE_BYTES / (bytes(2) - bytes(1)) + 1;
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
            let reply = rpc.dispatch.unwrap()(call, pkt).await;
            assert_eq!(appended.load(Ordering::SeqCst), 0, "encoding={encoding}");
            assert_eq!(reply.code, STATUS_RESOURCE_EXHAUSTED);
            assert!(precheck_append_events_response(&[event], encoding).is_ok());
        }
    }
}

#[tokio::test]
async fn replay_advances_over_a_filtered_page_and_deduplicates_live_events() {
    use abi::{HostError, HostRuntime as _, ports::Call};
    use std::sync::Mutex;

    struct Pages {
        session: SessionId,
        cursors: Mutex<Vec<u64>>,
        exists: AtomicUsize,
    }
    fn title(session: SessionId, seq: u64) -> p::Envelope {
        p::Envelope {
            seq: p::EventSeq(seq),
            ts_millis: 0,
            event: p::Event::SessionTitled {
                session,
                title: seq.to_string(),
            },
        }
    }
    impl ports::SessionRead for Pages {
        fn read_events(
            &self,
            session: SessionId,
            after: Option<p::EventSeq>,
            limit: Option<usize>,
        ) -> Call<'_, Vec<p::Envelope>> {
            assert_eq!(session, self.session);
            assert_eq!(limit, Some(32));
            let after = after.unwrap().0;
            self.cursors.lock().unwrap().push(after);
            Box::pin(async move {
                match after {
                    0 => Ok((1..=32)
                        .map(|seq| p::Envelope {
                            event: p::Event::SessionArchived {
                                session,
                                archived: 1.into(),
                            },
                            ..title(session, seq)
                        })
                        .collect()),
                    32 => Ok(vec![title(session, 33)]),
                    _ => Err(HostError::InvalidInput("unexpected replay cursor".into())),
                }
            })
        }
        fn session_exists(&self, _: SessionId) -> Call<'_, bool> {
            self.exists.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Err(HostError::Storage("read failed".into())) })
        }
        fn read_projection(&self, _: SessionId) -> Call<'_, Arc<p::Projection>> {
            unreachable!()
        }
        fn session_metadata(&self, _: SessionId) -> Call<'_, Option<abi::SessionSummaryMeta>> {
            unreachable!()
        }
        fn find_sessions_with_extension<'a>(
            &'a self,
            _: &'a str,
            _: &'a str,
        ) -> Call<'a, Vec<SessionId>> {
            unreachable!()
        }
        fn project_changes(
            &self,
            _: p::ProjectId,
            _: i64,
            _: usize,
            _: Option<SessionId>,
        ) -> Call<'_, p::ProjectChanges> {
            unreachable!()
        }
        fn allowed_workspace_roots(&self) -> Call<'_, Vec<PathBuf>> {
            unreachable!()
        }
    }

    let session = SessionId::new();
    let pages = Arc::new(Pages {
        session,
        cursors: Mutex::default(),
        exists: AtomicUsize::new(0),
    });
    let ports = ports::HostPorts {
        sessions: pages.clone(),
        ..ports::HostPorts::from_runtime(Arc::new(abi::NoHost))
    };
    let direct = ports.sessions.session_exists(session).await;
    assert_eq!(pages.exists.load(Ordering::SeqCst), 1);
    assert_eq!(ports.session_exists(session).await, direct);
    assert_eq!(direct, Err(HostError::Storage("read failed".into())));
    assert_eq!(pages.exists.load(Ordering::SeqCst), 2);

    let (tx, receiver) = tokio::sync::broadcast::channel(8);
    for seq in [32, 33, 34] {
        tx.send(title(session, seq)).unwrap();
    }
    let mut obs = Observations {
        receiver,
        sessions: ports.sessions,
        filter: Arc::new(Filter {
            sessions: HashSet::from([session]),
            owners: HashSet::new(),
            kinds: HashSet::from(["session_titled".into()]),
        }),
        replay: Some((session, 0)),
        catching_up: true,
        delivery: DELIVERY_LOSSLESS_ORDERED,
    };
    for seq in [33, 34] {
        let events = tokio::time::timeout(std::time::Duration::from_secs(2), obs.next())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(events, [title(session, seq)]);
        assert_eq!(obs.replay, Some((session, seq)));
    }
    assert_eq!(*pages.cursors.lock().unwrap(), [0, 32]);
    drop(tx);
    assert!(obs.next().await.unwrap().is_empty());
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
