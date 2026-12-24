#![allow(clippy::unwrap_used, clippy::expect_used)]

use hya_bus::dispatch::bundle::{hook, service};
use hya_bus::test_host::TestHost;
use hya_bus::wire::{self as w, bundle as b, handshake::ConduitGrant};
use hya_bus::{BundleAuthor, CallError, Packet, SessionId};

use crate::{OBSERVATIONS, SessionTitle, TITLE_SERVICE};

#[tokio::test]
async fn session_title_stops_its_conduit_reader() -> Result<(), CallError> {
    let bundle = SessionTitle::new();
    let host = TestHost::new("hya/session-title");
    let context = host.context();
    let conduit = context.open_conduit(hya_bus::conduit::ConduitConfig {
        direction: hya_bus_transport::media::HOST_TO_BUNDLE,
        delivery_class: hya_bus_transport::media::DELIVERY_LOSSLESS_ORDERED,
        record_kind: hya_bus_transport::media::CONDUIT_RECORD_DATA,
        session_byte_cap: 65536,
        global_byte_cap: 131072,
        session_record_cap: 32,
        global_record_cap: 64,
    })?;
    bundle.negotiate(&hya_bus::NegotiateContext {
        conduits: vec![ConduitGrant {
            name: OBSERVATIONS.into(),
            conduit: Some(w::ConduitRef {
                id: conduit.id(),
                ..Default::default()
            }),
        }],
        ..Default::default()
    })?;
    let status = || {
        Packet::new(b::ExportRef {
            handle: TITLE_SERVICE,
        })
    };
    service::Handler::start(&bundle, &context, status()).await?;
    assert!(
        service::Handler::health(&bundle, &context, status())
            .await?
            .message
            .healthy
    );

    let session = SessionId::new().to_string();
    hook::Handler::intercept(
        &bundle,
        &context,
        Packet::new(b::InterceptRequest {
            session: Some(session.clone()),
            point: b::HookPoint::SessionRestore as i32,
            ..Default::default()
        }),
    )
    .await?;
    assert!(
        !service::Handler::cancel_session(
            &bundle,
            &context,
            Packet::new(b::ServiceSession {
                handle: TITLE_SERVICE,
                session,
            })
        )
        .await?
        .message
        .signalled
    );
    service::Handler::stop(
        &bundle,
        &context,
        Packet::new(b::StopRequest {
            handle: TITLE_SERVICE,
            cause: None,
        }),
    )
    .await?;
    assert!(
        !service::Handler::health(&bundle, &context, status())
            .await?
            .message
            .healthy
    );
    Ok(())
}

use hya_bus::conduit::{ConduitBatch, ConduitRecord};
use hya_bus::dispatch::host::{busy_leases, catalog_reader, model_caller, session_store};
use hya_bus::status::{STATUS_CANCELLED, STATUS_NOT_FOUND, STATUS_UNAVAILABLE};
use hya_bus::wire::{
    host as h,
    stream::{HookObservation, ModelChunk, model_chunk::Update},
};
use hya_bus::{Envelope, Event, EventSeq, MessageId, ModelRef, PartId, Role, UsagePurpose};
use hya_bus_transport::media as ffi;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

struct TitleHarness {
    host: TestHost,
    bundle: SessionTitle,
    conduit: u64,
}

impl TitleHarness {
    async fn new() -> Result<Self, CallError> {
        let host = TestHost::new("hya/session-title");
        let bundle = SessionTitle::new();
        let conduit = host
            .open_conduit(hya_bus::conduit::ConduitConfig {
                direction: ffi::HOST_TO_BUNDLE,
                delivery_class: ffi::DELIVERY_LOSSLESS_ORDERED,
                record_kind: ffi::CONDUIT_RECORD_DATA,
                session_byte_cap: 16_384,
                global_byte_cap: 32_768,
                session_record_cap: 16,
                global_record_cap: 32,
            })?
            .id();
        bundle.negotiate(&hya_bus::NegotiateContext {
            conduits: vec![ConduitGrant {
                name: OBSERVATIONS.into(),
                conduit: Some(w::ConduitRef {
                    id: conduit,
                    ..Default::default()
                }),
            }],
            ..Default::default()
        })?;
        service::Handler::start(&bundle, &host.context(), Packet::default()).await?;
        Ok(Self {
            host,
            bundle,
            conduit,
        })
    }

    fn session(&self) -> SessionId {
        let session = SessionId::new();
        self.host.seed(session, Vec::new());
        session
    }

    fn meta(
        &self,
        session: SessionId,
        title: Option<&str>,
        parent: Option<SessionId>,
    ) -> Result<(), CallError> {
        self.host.script(
            session_store::SESSION_METADATA,
            Ok(Packet::new(h::SessionMetadataResponse {
                metadata: Some(h::SessionSummary {
                    session: session.to_string(),
                    parent: parent.map(|id| id.to_string()),
                    title: title.map(str::to_owned),
                    ..Default::default()
                }),
            })),
        )
    }

    fn prompt(&self, count: usize) -> Result<(), CallError> {
        self.host.script(
            session_store::READ_PROJECTION,
            Ok(Packet::new(h::ReadProjectionResponse {
                projection: Some(h::ProjectionView {
                    messages: (0..count)
                        .map(|_| h::ProjectedMessage {
                            message: Some(w::Message {
                                message_id: MessageId::new().to_string(),
                                role: w::MessageRole::User as i32,
                                parts: vec![w::MessagePart {
                                    part_id: PartId::new().to_string(),
                                    content: Some(w::message_part::Content::Text(
                                        "Fix the parser".into(),
                                    )),
                                }],
                                ..Default::default()
                            }),
                            ..Default::default()
                        })
                        .collect(),
                    ..Default::default()
                }),
            })),
        )
    }

    /// Script the reads a title job makes before its model call. No busy
    /// lease is scripted: the test host fails unscripted `BusyLeases` calls.
    fn title_reads(&self, session: SessionId) -> Result<(), CallError> {
        self.meta(session, None, None)?;
        self.prompt(1)?;
        self.host.script(
            catalog_reader::AGENT_CALL_OPTIONS,
            Ok(Packet::new(h::AgentCallOptionsResponse::default())),
        )
    }

    fn title_call(
        &self,
        session: SessionId,
        response: Result<h::CompleteResponse, CallError>,
        end_title: Option<&str>,
    ) -> Result<(), CallError> {
        self.title_reads(session)?;
        if let Ok(response) = response.as_ref()
            && !response.text.trim().is_empty()
        {
            self.meta(session, end_title, None)?;
        }
        self.host
            .script(model_caller::COMPLETE, response.map(Packet::new))
    }

    async fn observe(&self, events: &[Event]) -> Result<(), CallError> {
        let mut batch = ConduitBatch::new();
        for (index, event) in events.iter().enumerate() {
            let seq = index as u64 + 1;
            let payload = serde_json::to_vec(&Envelope {
                seq: EventSeq(seq),
                ts_millis: 0,
                event: event.clone(),
            })
            .unwrap_or_else(|err| panic!("failed to encode observation {seq}: {err}"));
            batch.push_back(ConduitRecord {
                kind: ffi::CONDUIT_RECORD_DATA,
                session_id: 1,
                seq,
                payload: Packet::<_, hya_bus::AttachmentData>::new(HookObservation {
                    handle: 2,
                    hook_point_id: "event.observe".into(),
                    session: event.session().map(|id| id.to_string()),
                    payload_json: payload,
                })
                .encode(ffi::ENCODING_PROTOBUF)?
                .message,
                ..Default::default()
            });
        }
        self.host.send_stream(self.conduit, &mut batch).await?;
        Ok(())
    }

    fn titles(&self, session: SessionId) -> Vec<String> {
        self.host
            .events(session)
            .into_iter()
            .filter_map(|row| match row.event {
                Event::SessionTitled { title, .. } => Some(title),
                _ => None,
            })
            .collect()
    }

    async fn wait_for_title(&self, session: SessionId) {
        tokio::time::timeout(Duration::from_secs(2), async {
            while self.titles(session).is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for title of session {session}"));
    }

    async fn stop(&self) -> Result<(), CallError> {
        service::Handler::stop(&self.bundle, &self.host.context(), Packet::default()).await?;
        Ok(())
    }
}

fn started(session: SessionId) -> Event {
    Event::MessageStarted {
        session,
        message: MessageId::new(),
        role: Role::Assistant,
        agent: None,
        model: Some(ModelRef::new("test/model")),
    }
}

fn result(text: &str) -> Result<h::CompleteResponse, CallError> {
    Ok(h::CompleteResponse {
        text: text.into(),
        ..Default::default()
    })
}

#[tokio::test]
async fn titles_root_session_once_on_first_model_turn_and_debounces_duplicate_observations()
-> Result<(), CallError> {
    let harness = TitleHarness::new().await?;
    let session = harness.session();
    harness.title_call(session, result("  Fix the parser\nextra line"), None)?;
    harness
        .observe(&[started(session), started(session), started(session)])
        .await?;
    harness.wait_for_title(session).await;
    harness.stop().await?;
    assert_eq!(harness.titles(session), ["Fix the parser"]);
    Ok(())
}

#[tokio::test]
async fn manual_rename_during_call_wins() -> Result<(), CallError> {
    let harness = TitleHarness::new().await?;
    let manual = harness.session();
    let next = harness.session();
    // Return the user's new title when the worker revisits metadata after inference.
    harness.title_call(manual, result("automatic"), Some("Chosen by the user"))?;
    harness.title_call(next, result("Next title"), None)?;
    harness.observe(&[started(manual), started(next)]).await?;
    harness.wait_for_title(next).await;
    harness.stop().await?;
    assert!(harness.titles(manual).is_empty());
    assert_eq!(harness.titles(next), ["Next title"]);
    Ok(())
}

#[tokio::test]
async fn restore_turn_and_headless_exec_do_not_trigger_title_generation() -> Result<(), CallError> {
    let harness = TitleHarness::new().await?;
    let restored = harness.session();
    let headless = harness.session();
    for (session, point, input) in [
        (restored, b::HookPoint::SessionRestore, None),
        (
            headless,
            b::HookPoint::HeadlessRun,
            Some(b::intercept_request::Input::Headless(b::HeadlessInput {
                phase: b::HeadlessPhase::Start as i32,
                ..Default::default()
            })),
        ),
    ] {
        hook::Handler::intercept(
            &harness.bundle,
            &harness.host.context(),
            Packet::new(b::InterceptRequest {
                session: Some(session.to_string()),
                point: point as i32,
                input,
                ..Default::default()
            }),
        )
        .await?;
    }
    let interactive = harness.session();
    harness.title_call(interactive, result("Interactive"), None)?;
    harness
        .observe(&[started(restored), started(headless), started(interactive)])
        .await?;
    harness.wait_for_title(interactive).await;
    harness.stop().await?;
    assert!(harness.titles(restored).is_empty());
    assert!(harness.titles(headless).is_empty());
    assert_eq!(harness.titles(interactive), ["Interactive"]);
    Ok(())
}

#[tokio::test]
async fn records_title_usage_before_persisting_the_title() -> Result<(), CallError> {
    let harness = TitleHarness::new().await?;
    let session = harness.session();
    harness.title_call(
        session,
        Ok(h::CompleteResponse {
            text: "Title".into(),
            usage: Some(w::TokenUsage {
                input: 101,
                output: 2,
                ..Default::default()
            }),
            ..Default::default()
        }),
        None,
    )?;
    harness.observe(&[started(session)]).await?;
    harness.wait_for_title(session).await;
    harness.stop().await?;
    let log = harness.host.events(session);
    assert!(
        matches!(log[0].event, Event::UsageRecorded { purpose: UsagePurpose::Title, ref tokens, .. } if tokens.input == 101 && tokens.output == 2)
    );
    assert!(matches!(log[1].event, Event::SessionTitled { .. }));
    Ok(())
}

async fn partial_usage(code: u32) -> Result<(), CallError> {
    use crate::{model_stream::TitleReply, service::finish_title};
    let host = TestHost::new("hya/session-title");
    let session = SessionId::new();
    host.seed(session, vec![]);
    let mut reply = TitleReply::default();
    reply.push(Packet::new(ModelChunk {
        update: Some(Update::TextDelta("An unfinished".into())),
    }))?;
    reply.push(Packet::new(ModelChunk {
        update: Some(Update::Usage(w::TokenUsage {
            input: 40,
            output: 3,
            ..Default::default()
        })),
    }))?;
    let token = CancellationToken::new();
    if code == STATUS_CANCELLED {
        token.cancel();
    }
    let Err(error) = finish_title(
        &host.context(),
        session,
        ModelRef::new("test/title"),
        &token,
        reply,
        Err(code.into()),
    )
    .await
    else {
        panic!("title completion unexpectedly succeeded for error code {code}");
    };
    assert_eq!(error.code, code);
    let log = host.events(session);
    assert_eq!(log.len(), 1);
    assert!(
        matches!(log[0].event, Event::UsageRecorded { purpose: UsagePurpose::Title, ref tokens, .. }
        if tokens.input == 40 && tokens.output == 3)
    );
    Ok(())
}

#[tokio::test]
async fn records_partial_usage_even_when_title_stream_errors() -> Result<(), CallError> {
    partial_usage(STATUS_UNAVAILABLE).await
}

#[tokio::test]
async fn records_partial_usage_even_when_title_stream_is_cancelled() -> Result<(), CallError> {
    partial_usage(STATUS_CANCELLED).await
}

#[tokio::test]
async fn empty_or_failed_reply_leaves_default_title_and_is_not_retried() -> Result<(), CallError> {
    let harness = TitleHarness::new().await?;
    let empty = harness.session();
    let failed = harness.session();
    let next = harness.session();
    harness.title_call(empty, result(" \n "), None)?;
    harness.title_call(failed, Err(STATUS_UNAVAILABLE.into()), None)?;
    harness.title_call(next, result("Next title"), None)?;
    harness
        .observe(&[
            started(empty),
            started(failed),
            started(empty),
            started(failed),
            started(next),
        ])
        .await?;
    harness.wait_for_title(next).await;
    harness.stop().await?;
    assert!(harness.titles(empty).is_empty());
    assert!(harness.titles(failed).is_empty());
    Ok(())
}

#[tokio::test]
async fn no_title_agent_means_no_model_call() -> Result<(), CallError> {
    let harness = TitleHarness::new().await?;
    let unavailable = harness.session();
    let next = harness.session();
    harness.meta(unavailable, None, None)?;
    harness.prompt(1)?;
    harness.host.script(
        catalog_reader::AGENT_CALL_OPTIONS,
        Err(STATUS_NOT_FOUND.into()),
    )?;
    harness.title_call(next, result("Only next"), None)?;
    harness
        .observe(&[started(unavailable), started(next)])
        .await?;
    harness.wait_for_title(next).await;
    harness.stop().await?;
    assert!(harness.titles(unavailable).is_empty());
    Ok(())
}

#[tokio::test]
async fn skips_child_shell_first_and_manually_titled_sessions() -> Result<(), CallError> {
    let harness = TitleHarness::new().await?;
    let child = harness.session();
    let shell = harness.session();
    let manual = harness.session();
    let next = harness.session();
    harness.meta(child, None, Some(next))?;
    harness.meta(manual, Some("Manual title"), None)?;
    harness.title_call(next, result("Model title"), None)?;
    harness
        .observe(&[
            started(child),
            Event::MessageStarted {
                session: shell,
                message: MessageId::new(),
                role: Role::Assistant,
                agent: None,
                model: None,
            },
            started(manual),
            started(next),
        ])
        .await?;
    harness.wait_for_title(next).await;
    harness.stop().await?;
    for skipped in [child, shell, manual] {
        assert!(harness.titles(skipped).is_empty());
    }
    Ok(())
}

#[tokio::test]
async fn title_jobs_for_two_sessions_share_a_batch_but_keep_distinct_results()
-> Result<(), CallError> {
    let harness = TitleHarness::new().await?;
    let one = harness.session();
    let two = harness.session();
    harness.title_call(one, result("First title"), None)?;
    harness.title_call(two, result("Second title"), None)?;
    harness
        .observe(&[started(one), started(two), started(one), started(two)])
        .await?;
    harness.wait_for_title(one).await;
    harness.wait_for_title(two).await;
    harness.stop().await?;
    assert_eq!(harness.titles(one), ["First title"]);
    assert_eq!(harness.titles(two), ["Second title"]);
    Ok(())
}

#[tokio::test]
async fn cancelling_a_session_before_its_observation_suppresses_the_job() -> Result<(), CallError> {
    let harness = TitleHarness::new().await?;
    let cancelled = harness.session();
    let interactive = harness.session();
    let session = b::ServiceSession {
        handle: TITLE_SERVICE,
        session: cancelled.to_string(),
    };
    let context = harness.host.context();
    let cancelled_reply =
        service::Handler::cancel_session(&harness.bundle, &context, Packet::new(session.clone()))
            .await?;
    assert!(!cancelled_reply.message.signalled);
    service::Handler::wait_session_idle(&harness.bundle, &context, Packet::new(session)).await?;
    harness.title_call(interactive, result("Only interactive"), None)?;
    harness
        .observe(&[started(cancelled), started(interactive)])
        .await?;
    harness.wait_for_title(interactive).await;
    harness.stop().await?;
    assert!(harness.titles(cancelled).is_empty());
    assert_eq!(harness.titles(interactive), ["Only interactive"]);
    Ok(())
}

#[tokio::test]
async fn child_session_created_event_skips_projection_read() -> Result<(), CallError> {
    let harness = TitleHarness::new().await?;
    let root = harness.session();
    let child = harness.session();
    harness.title_call(root, result("Root title"), None)?;
    harness
        .observe(&[
            Event::SessionCreated {
                session: child,
                parent: Some(root),
                agent: hya_bus::AgentName::new("child"),
                model: ModelRef::new("test/model"),
                workdir: "/project".into(),
                project: None,
                kind: hya_bus::SessionKind::Project,
            },
            started(child),
            started(root),
        ])
        .await?;
    harness.wait_for_title(root).await;
    harness.stop().await?;
    assert!(harness.titles(child).is_empty());
    assert_eq!(harness.titles(root), ["Root title"]);
    Ok(())
}

#[tokio::test]
async fn a_second_user_prompt_makes_the_title_job_ineligible() -> Result<(), CallError> {
    let harness = TitleHarness::new().await?;
    let multi = harness.session();
    let next = harness.session();
    harness.meta(multi, None, None)?;
    harness.prompt(2)?;
    harness.title_call(next, result("Next"), None)?;
    harness.observe(&[started(multi), started(next)]).await?;
    harness.wait_for_title(next).await;
    harness.stop().await?;
    assert!(harness.titles(multi).is_empty());
    assert_eq!(harness.titles(next), ["Next"]);
    Ok(())
}

fn service_session(session: SessionId) -> Packet<b::ServiceSession, hya_bus::AttachmentData> {
    Packet::new(b::ServiceSession {
        handle: TITLE_SERVICE,
        session: session.to_string(),
    })
}

impl TitleHarness {
    fn stall_model(&self, deadline: Option<Duration>) {
        let mut model = self.bundle.service.test_model.lock().unwrap();
        model.stall = true;
        model.deadline = deadline;
    }

    async fn wait_pending(&self, session: SessionId) {
        tokio::time::timeout(Duration::from_secs(2), async {
            while !self.bundle.service.is_pending(session) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    }

    async fn wait_idle(&self, session: SessionId) -> Result<(), CallError> {
        tokio::time::timeout(
            Duration::from_secs(2),
            service::Handler::wait_session_idle(
                &self.bundle,
                &self.host.context(),
                service_session(session),
            ),
        )
        .await
        .expect("title job should settle")?;
        Ok(())
    }
}

#[tokio::test]
async fn title_job_does_not_take_a_busy_lease() -> Result<(), CallError> {
    // A lease would make the host hold the user's turn open until the title
    // call ends and refuse the next prompt meanwhile.
    let harness = TitleHarness::new().await?;
    let session = harness.session();
    harness
        .host
        .script(busy_leases::ACQUIRE, Err(STATUS_UNAVAILABLE.into()))?;
    harness.title_call(session, result("Leaseless title"), None)?;
    harness.observe(&[started(session)]).await?;
    harness.wait_for_title(session).await;
    harness.stop().await?;
    assert_eq!(harness.titles(session), ["Leaseless title"]);
    Ok(())
}

#[tokio::test]
async fn stalled_title_call_gives_up_at_its_deadline() -> Result<(), CallError> {
    let harness = TitleHarness::new().await?;
    let session = harness.session();
    harness.stall_model(Some(Duration::from_millis(50)));
    harness.title_reads(session)?;
    harness.observe(&[started(session)]).await?;
    harness.wait_pending(session).await;
    harness.wait_idle(session).await?;
    // The session is settled: a later turn does not retry the title.
    harness.observe(&[started(session)]).await?;
    tokio::task::yield_now().await;
    assert!(!harness.bundle.service.is_pending(session));
    harness.stop().await?;
    assert!(harness.titles(session).is_empty());
    Ok(())
}

#[tokio::test]
async fn cancel_session_stops_an_in_flight_title_call() -> Result<(), CallError> {
    let harness = TitleHarness::new().await?;
    let session = harness.session();
    // The default deadline is far beyond the test timeout: only cancellation
    // can end this call.
    harness.stall_model(None);
    harness.title_reads(session)?;
    harness.observe(&[started(session)]).await?;
    harness.wait_pending(session).await;
    let reply = service::Handler::cancel_session(
        &harness.bundle,
        &harness.host.context(),
        service_session(session),
    )
    .await?;
    assert!(reply.message.signalled);
    harness.wait_idle(session).await?;
    harness.stop().await?;
    assert!(harness.titles(session).is_empty());
    Ok(())
}

#[tokio::test]
async fn session_deleted_during_the_call_is_not_titled() -> Result<(), CallError> {
    let harness = TitleHarness::new().await?;
    let session = harness.session();
    harness.title_reads(session)?;
    harness.host.script(
        model_caller::COMPLETE,
        Ok(Packet::new(h::CompleteResponse {
            text: "Too late".into(),
            usage: Some(w::TokenUsage {
                input: 5,
                output: 1,
                ..Default::default()
            }),
            ..Default::default()
        })),
    )?;
    // The re-check before the write finds no session.
    harness.host.script(
        session_store::SESSION_METADATA,
        Ok(Packet::new(h::SessionMetadataResponse { metadata: None })),
    )?;
    harness.observe(&[started(session)]).await?;
    // The usage record precedes the re-check.
    tokio::time::timeout(Duration::from_secs(2), async {
        while harness.host.events(session).is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    harness.wait_idle(session).await?;
    harness.stop().await?;
    assert!(harness.titles(session).is_empty());
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn deadline_cancels_the_call_and_keeps_its_terminal_usage() {
    use crate::service::within_deadline;
    use hya_bus::status::STATUS_DEADLINE_EXCEEDED;
    let (job, deadline) = (
        CancellationToken::new(),
        tokio::time::Instant::now() + Duration::from_secs(30),
    );
    let call_token = job.child_token();
    let mut usage = None;
    let error = within_deadline(deadline, &call_token, &job, async {
        call_token.cancelled().await;
        usage = Some(7);
        Err(STATUS_CANCELLED.into())
    })
    .await
    .unwrap_err();
    assert_eq!(error.code, STATUS_DEADLINE_EXCEEDED);
    assert_eq!(usage, Some(7));
    assert!(!job.is_cancelled());

    // A call that ignores cancellation is dropped after the grace period.
    let call_token = job.child_token();
    let error = within_deadline(
        tokio::time::Instant::now(),
        &call_token,
        &job,
        std::future::pending(),
    )
    .await
    .unwrap_err();
    assert_eq!(error.code, STATUS_DEADLINE_EXCEEDED);

    // A call that ends in time keeps its own result.
    let call_token = job.child_token();
    within_deadline(deadline, &call_token, &job, async { Ok(()) })
        .await
        .unwrap();
}

/// The host binds a native service only when the manifest's
/// `required_interfaces` and `describe().requires` agree. A mismatch silently
/// disables automatic titles, and `hya bundle verify` does not report it.
#[test]
fn describe_requires_matches_manifest_required_interfaces() {
    const IDS: [(&str, u32); 4] = [
        ("SessionStore", 1),
        ("ModelCaller", 4),
        ("CatalogReader", 6),
        ("BusyLeases", 10),
    ];
    let mut described: Vec<u32> = <SessionTitle as BundleAuthor>::new()
        .describe()
        .requires
        .iter()
        .map(|req| {
            let name = req.interface.trim_start_matches("hya.native.v3.host.");
            IDS.iter()
                .find(|(known, _)| *known == name)
                .unwrap_or_else(|| panic!("unmapped interface {name}"))
                .1
        })
        .collect();
    let mut declared: Vec<u32> = include_str!("../../bundle.yaml")
        .lines()
        .filter_map(|line| line.split("interface_id:").nth(1))
        .map(|rest| {
            rest.trim()
                .split(',')
                .next()
                .unwrap_or("")
                .trim()
                .parse()
                .unwrap()
        })
        .collect();
    described.sort_unstable();
    declared.sort_unstable();
    assert_eq!(described, declared);
}
