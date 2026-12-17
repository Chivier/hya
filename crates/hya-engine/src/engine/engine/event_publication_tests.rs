//! Publication order is observed through a fully assembled engine.
use super::{fixture::engine, host_runtime::StagedEvent};
use crate::engine::store_bridge::ToolResultBatch;
use hya_domain::domain::{Event, SessionId};
use std::sync::Arc;
use tokio::sync::oneshot;

#[tokio::test]
#[allow(clippy::unwrap_used)]
async fn staged_results_publish_between_artifact_and_receipt_then_unlock() {
    use hya_domain::domain::{MessageId, PartId, ToolCallId};
    use tokio::sync::Mutex;

    for valid in [false, true] {
        let engine = engine().await;
        let session = SessionId::new();
        let other = SessionId::new();
        let completion = Arc::new(Mutex::new(()));
        let log = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut live = engine.bus().subscribe();
        let mut early = engine.bus().subscribe();
        let result = ToolResultBatch {
            events: vec![Event::ToolResult {
                session,
                message: MessageId::new(),
                part: PartId::new(),
                call: ToolCallId::new(),
                output: serde_json::json!("done"),
                time_ms: 1,
                authorization: None,
            }],
            blobs: vec![("snapshot".into(), vec![1])],
            staged: Vec::new(),
        };
        let artifact = {
            let log = Arc::clone(&log);
            let completion = Arc::clone(&completion);
            Box::new(move || {
                assert!(early.try_recv().is_err());
                assert!(completion.try_lock().is_err());
                log.lock().unwrap().push("artifact");
            })
        };
        let receipt = {
            let log = Arc::clone(&log);
            let completion = Arc::clone(&completion);
            Box::new(move || {
                assert!(completion.try_lock().is_err());
                let mut log = log.lock().unwrap();
                assert!(matches!(
                    live.try_recv().unwrap().event,
                    Event::ToolResult { .. }
                ));
                assert!(
                    matches!(live.try_recv().unwrap().event, Event::Extension {session, ..} if session==other)
                );
                assert!(live.try_recv().is_err());
                log.push("published");
                log.push("receipt");
                // A lost receipt consumer cannot undo the committed tool result.
                let (tx, rx) = oneshot::channel();
                drop(rx);
                assert!(tx.send(()).is_err());
            })
        };
        let staged = StagedEvent {
            event: crate::events::extension(
                other,
                if valid { "test/owner" } else { "" }.into(),
                "stage".into(),
                serde_json::Value::Null,
            ),
            on_commit: Some(receipt),
        };
        let outcome = engine
            .emit_tool_result_with_staged(
                None,
                session,
                result,
                vec![staged],
                Some(artifact),
                Arc::clone(&completion).lock_owned().await,
            )
            .await;
        assert_eq!(outcome.is_ok(), valid, "{outcome:?}");
        assert!(completion.try_lock().is_ok());
        let expected: &[&str] = if valid {
            &["artifact", "published", "receipt"]
        } else {
            &[]
        };
        assert_eq!(log.lock().unwrap().as_slice(), expected);
        for s in [session, other] {
            assert_eq!(engine.replay(s).await.unwrap().len(), usize::from(valid));
        }
        assert_eq!(
            engine.store().file_blob(session, "snapshot").await.unwrap(),
            valid.then_some(vec![1])
        );
    }
}

#[allow(clippy::unwrap_used)]
#[tokio::test]
async fn publish_reads_current_captures_while_scope_refresh_prepares_replacement() {
    use super::{hook_captures::SessionHookMap, stream_round::TurnEmit};
    use crate::core_kernel::kernel::Emit;
    use crate::engine::hooks::HookChain;
    use std::time::Duration;

    let (engine, session, current) = (
        engine().await,
        SessionId::new(),
        Arc::new(HookChain::default()),
    );
    let ((editing, ready), (resume, waiting), captures) = (
        tokio::sync::oneshot::channel(),
        std::sync::mpsc::sync_channel(1),
        Arc::clone(&engine.session_bundle_hooks),
    );
    let initial = Arc::clone(&current);
    let refresh = tokio::task::spawn_blocking(move || {
        captures.refresh_fixture(session, initial, || {
            editing.send(()).unwrap();
            waiting.recv_timeout(Duration::from_secs(5)).unwrap();
        });
    });
    ready.await.unwrap();
    let (mut bus, event, emit) = (
        engine.bus().subscribe(),
        Event::SessionTitled {
            session,
            title: "during refresh".into(),
        },
        TurnEmit::new(&engine, None, session),
    );
    emit.live(event.clone());
    assert_eq!(bus.try_recv().unwrap().event, event);
    let warmed = SessionHookMap::capture_lock_count();
    emit.live(event.clone());
    assert_eq!(SessionHookMap::capture_lock_count(), warmed);
    assert!(Arc::ptr_eq(
        &engine.captured_session_hooks(session).unwrap().0,
        &current
    ));
    resume.send(()).unwrap();
    refresh.await.unwrap();
    let warmed = SessionHookMap::capture_lock_count();
    emit.live(event.clone());
    assert_eq!(SessionHookMap::capture_lock_count(), warmed + 1);
    emit.live(event);
    assert_eq!(SessionHookMap::capture_lock_count(), warmed + 1);
    assert!(engine.captured_session_hooks(session).is_none());
}
