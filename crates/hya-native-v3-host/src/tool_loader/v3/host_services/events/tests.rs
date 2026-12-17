use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};

#[tokio::test]
async fn bundle_event_subscription_never_sees_compaction_progress() {
    use crate::tool::rewrite::CompactionHooks;

    use crate::engine::{AgentCatalog, EventBus, RuntimeRegistry, SessionEngine};
    use crate::tool::{PermissionPlane, PermissionPolicy, ToolRegistry};

    let agents = AgentCatalog::new(Arc::new(crate::bundle::BundleCatalog::default())).unwrap();
    let engine = SessionEngine::new(
        hya_store::store::SessionStore::connect_memory()
            .await
            .unwrap(),
        Arc::new(hya_model::provider::ProviderRouter::new()),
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
