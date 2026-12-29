//! Compaction and fork behavior across the kernel, durable log and engine bus.
#![allow(clippy::unwrap_used, clippy::expect_used)]
use super::{fixture::engine, handle::SessionEngine};
use crate::core_kernel::kernel::{
    before_round, request::compacted_messages, rewrite_fixture::*, rewrite_now,
    round::system_message_events,
};
use crate::engine::bus::BusFrame;
use crate::tool::rewrite::{
    ModelHost, RewriteCtx, Rewriter, SessionLog, Summary, ToolError, Transcript,
};
use futures::future::BoxFuture;
use hya_domain::domain::{
    AgentName, CompactionStrategy, Event, EventSeq, Message, MessageId, ModelRef, Part, PartId,
    Projection, Role, SessionId, TokenUsage, UsagePurpose,
    context::COMPACT_CONTEXT_MARKER,
    context_tokens::{TokenAccounting, TokenAccountingMode},
};
use std::sync::{Arc, Mutex};

struct StoredLog<'a>(&'a SessionEngine);
impl SessionLog for StoredLog<'_> {
    fn projection<'a>(
        &'a self,
        session: SessionId,
    ) -> BoxFuture<'a, Result<Arc<Projection>, ToolError>> {
        Box::pin(async move { Ok(self.0.read_projection_shared(session).await.unwrap()) })
    }

    fn append<'a>(
        &'a self,
        session: SessionId,
        events: Vec<Event>,
    ) -> BoxFuture<'a, Result<(), ToolError>> {
        Box::pin(async move {
            let rows = self.0.store().append_events(session, events).await.unwrap();
            self.0.publish_envelopes(rows);
            Ok(())
        })
    }
}

#[tokio::test]
async fn slow_summary_respects_turn_cancellation_and_the_run_budget() {
    use super::turn::rewrite_host::{HostErrors, TurnModels};
    use crate::provider::{
        Capabilities, CompletionRequest, EventStream, Provider, ProviderError, ProviderRouter,
    };
    use crate::provider_test_support::{FakeProvider, FakeStep};
    use crate::tool::deadline::RunContext;
    use futures::{StreamExt as _, stream};
    use std::time::Duration;
    use tokio_util::sync::CancellationToken;

    struct SlowSummary(TokenUsage);
    #[async_trait::async_trait]
    impl Provider for SlowSummary {
        fn id(&self) -> &str {
            "slow"
        }
        fn capabilities(&self, _: &ModelRef) -> Option<Capabilities> {
            Some(Capabilities::default())
        }
        async fn stream(
            &self,
            _: CompletionRequest,
            session: SessionId,
            message: MessageId,
        ) -> Result<EventStream, ProviderError> {
            let steps = [
                FakeStep::Text("handoff".into()),
                FakeStep::Usage(self.0),
                FakeStep::Finish(hya_domain::domain::FinishReason::Stop),
            ];
            let events = FakeProvider::materialize(&steps, session, message);
            Ok(stream::once(async move {
                tokio::time::sleep(Duration::from_secs(146)).await;
                stream::iter(events.into_iter().map(Ok))
            })
            .flatten()
            .boxed())
        }
    }

    let engine = engine().await;
    tokio::time::pause();
    let usage = TokenUsage {
        output: 14,
        ..Default::default()
    };
    let router = ProviderRouter::new().with(Arc::new(SlowSummary(usage)));
    let model = ModelRef::new("slow/model");
    let route = router.route(&model);
    let cancel = CancellationToken::new();
    let models = TurnModels {
        engine: &engine,
        depth: 0,
        router: &router,
        resolved: Some((&model, route.as_deref())),
        cancel: Some(&cancel),
        errors: &HostErrors::default(),
    };
    let summarize = || models.summarize_window(&model, "system", "history");
    for budget in [None, Some(Duration::from_secs(800))] {
        let summary = RunContext::new(budget).scope(summarize()).await.unwrap();
        assert_eq!(summary, (Some("handoff".into()), Some(usage)));
    }

    for (budget, wait) in [(40, 10), (16, 0)] {
        let limited = RunContext::new(Some(Duration::from_secs(budget)));
        let start = tokio::time::Instant::now();
        assert_eq!(limited.scope(summarize()).await.unwrap(), (None, None));
        assert_eq!(start.elapsed().as_secs(), wait);
    }

    let mut pending = summarize();
    assert!(futures::poll!(&mut pending).is_pending());
    cancel.cancel();
    assert!(matches!(
        futures::poll!(&mut pending),
        std::task::Poll::Ready(Ok((None, None)))
    ));
}

struct StalledSummarizer;
impl ModelHost for StalledSummarizer {
    fn compact_window<'a>(
        &'a self,
        _: &'a ModelRef,
        _: &'a [Message],
    ) -> BoxFuture<'a, Result<Option<String>, ToolError>> {
        Box::pin(std::future::pending())
    }
    fn summarize_window<'a>(
        &'a self,
        _: &'a ModelRef,
        _: &'a str,
        _: &'a str,
    ) -> BoxFuture<'a, Result<Summary, ToolError>> {
        Box::pin(std::future::pending())
    }
}

struct FailingLog<'a>(StoredLog<'a>);
impl SessionLog for FailingLog<'_> {
    fn projection<'a>(
        &'a self,
        session: SessionId,
    ) -> BoxFuture<'a, Result<Arc<Projection>, ToolError>> {
        self.0.projection(session)
    }

    fn append<'a>(&'a self, _: SessionId, _: Vec<Event>) -> BoxFuture<'a, Result<(), ToolError>> {
        Box::pin(async { Err(ToolError::Other("append failed".into())) })
    }
}

#[tokio::test]
async fn aborted_or_failed_manual_compaction_still_ends_progress_for_stream_clients() {
    let engine = engine().await;
    let model = ModelRef::new("p/m");
    let transcript = MemTranscript(model.clone());
    for aborted in [true, false] {
        let session = SessionId::new();
        let mut events = vec![Event::SessionCreated {
            session,
            parent: None,
            agent: AgentName::new("main"),
            model: model.clone(),
            workdir: "/w".into(),
            project: None,
            kind: Default::default(),
        }];
        let message = seed_two_turns_with(session, |e| events.push(e)).1;
        let seeded = StoredLog(&engine);
        seeded.append(session, events).await.unwrap();
        let proj = seeded.projection(session).await.unwrap();
        let failing = FailingLog(StoredLog(&engine));
        let (stalled, summarizer) = (StalledSummarizer, FakeSummarizer(None));
        let models: &dyn ModelHost = if aborted { &stalled } else { &summarizer };
        let cx = RewriteCtx {
            window: Some(model_window(100, false)),
            models: Some(models),
            hooks: Some(&engine),
            ..context(session, message, &model, &proj, &failing, &transcript)
        };
        // A stream client other than the caller of the compaction.
        let mut stream = engine.bus().subscribe_session_arc(session);
        let run = rewrite_now(cx, &[]);
        if aborted {
            // The caller went away while the summarizer was running.
            let timeout = std::time::Duration::from_millis(50);
            assert!(tokio::time::timeout(timeout, run).await.is_err());
        } else {
            assert!(run.await.is_err());
        }

        let mut seen = Vec::new();
        while let Ok(row) = stream.try_recv() {
            if let BusFrame::Compaction(progress) = &row.frame {
                assert_eq!((progress.session, progress.manual), (session, true));
                seen.push(progress.active);
            }
        }
        assert_eq!(seen, [true, false], "aborted: {aborted}");
    }
}

#[tokio::test]
async fn compaction_progress_is_live_and_brackets_automatic_manual_and_native_rewrites() {
    use tokio::sync::broadcast::error::TryRecvError;

    let engine = engine().await;
    let log = StoredLog(&engine);
    let model = ModelRef::new("p/m");
    let transcript = MemTranscript(model.clone());
    let summarizer = FakeSummarizer(Some("fake summary".into()));
    for (manual, native, empty) in [
        (false, false, false),
        (true, false, false),
        (true, true, false),
        (true, false, true),
    ] {
        let session = SessionId::new();
        let mut events = vec![Event::SessionCreated {
            session,
            parent: None,
            agent: AgentName::new("main"),
            model: model.clone(),
            workdir: "/w".into(),
            project: None,
            kind: Default::default(),
        }];
        let message = if empty {
            let message = MessageId::new();
            events.push(crate::events::started(session, message, Role::Assistant));
            message
        } else {
            seed_two_turns_with(session, |e| events.push(e)).1
        };
        let seed_count = events.len();
        log.append(session, events).await.unwrap();
        let proj = log.projection(session).await.unwrap();
        let cx = RewriteCtx {
            window: Some(model_window(100, false)),
            models: Some(&summarizer),
            hooks: Some(&engine),
            ..context(session, message, &model, &proj, &log, &transcript)
        };
        let mut stream = engine.bus().subscribe_session_arc(session);
        let mut durable = engine.bus().subscribe();
        let bundle: Vec<Arc<dyn Rewriter>> = if native {
            vec![Arc::new(NativeRewriter)]
        } else {
            Vec::new()
        };
        let changed = if manual {
            rewrite_now(cx, &bundle).await
        } else {
            before_round(cx, &bundle).await
        };
        assert_eq!(changed.unwrap(), !empty);

        let mut seen = Vec::new();
        while let Ok(row) = stream.try_recv() {
            match &row.frame {
                BusFrame::Compaction(progress) => {
                    assert_eq!(progress.session, session);
                    assert_eq!(progress.manual, manual);
                    seen.push(if progress.active { "start" } else { "end" });
                }
                BusFrame::Event(env) => {
                    if let Event::ContextCompacted { strategy, .. } = &env.event {
                        assert_eq!(
                            *strategy,
                            if native {
                                CompactionStrategy::Native
                            } else {
                                CompactionStrategy::Rewrite
                            }
                        );
                        assert_ne!(env.seq, EventSeq(0));
                        seen.push("applied");
                    }
                }
            }
        }
        let expected: &[_] = if empty {
            &["start", "end"]
        } else {
            &["start", "applied", "end"]
        };
        assert_eq!(seen, expected);
        let mut durable_count = 0;
        loop {
            match durable.try_recv() {
                Ok(row) => {
                    assert_ne!(row.seq, EventSeq(0));
                    durable_count += 1;
                }
                Err(TryRecvError::Empty) => break,
                Err(err) => panic!("reading durable bus: {err}"),
            }
        }
        let rows = engine.replay(session).await.unwrap();
        assert_eq!(rows.len(), seed_count + durable_count);
        let after = log.projection(session).await.unwrap();
        assert_eq!(
            serde_json::to_value(&*after).unwrap(),
            serde_json::to_value(Projection::from_events(&rows)).unwrap()
        );
        if empty {
            assert_eq!(after.last_seq, proj.last_seq);
        } else {
            let marker = compacted_messages(&after).first().unwrap();
            assert_eq!(summary(marker).as_deref(), Some("fake summary"));
        }
    }
}

#[tokio::test]
async fn fork_compaction_and_step_cut_preserve_only_valid_provider_usage() {
    use hya_domain::domain::{FinishReason, context_tokens::TokenSource};

    let engine = engine().await;

    // 1. Fork of compacted session drops stale pre-compaction usage and preserves fresh usage.
    {
        let session = SessionId::new();
        let log = MemLog(Mutex::new(Projection::default()));
        let model = ModelRef::new("p/m");
        log.push_user(session, "old prompt".into());
        let folded = log.snap().session.messages[0].id;
        let reply = |input| {
            let (message, part) = (MessageId::new(), PartId::new());
            for event in [
                Event::MessageStarted {
                    session,
                    message,
                    role: Role::Assistant,
                    agent: None,
                    model: Some(model.clone()),
                },
                crate::events::text_start(session, message, part),
                crate::events::text_delta(session, message, part, "short reply".into()),
                Event::MessageFinished {
                    session,
                    message,
                    role: Role::Assistant,
                    finish: FinishReason::Stop,
                    tokens: Some(TokenUsage {
                        input,
                        ..TokenUsage::default()
                    }),
                    cause: None,
                },
            ] {
                log.push(event);
            }
            message
        };
        let retained = reply(8_500);
        let marker = MessageId::new();
        for event in system_message_events(
            session,
            marker,
            format!("{COMPACT_CONTEXT_MARKER}{}", "earlier work ".repeat(130)),
        ) {
            log.push(event);
        }
        log.push(Event::ContextCompacted {
            session,
            message: marker,
            strategy: CompactionStrategy::Rewrite,
            from_message: folded,
            to_message: folded,
            folded_count: 1,
            input_tokens_est: 8_500,
            threshold: 8_000,
            step_cut: None,
        });
        let fresh = reply(500);
        let source = log.snap();
        let transcript = MemTranscript(model.clone());
        let accounting = TokenAccounting::new(TokenAccountingMode::Provider);
        let source_messages = transcript.messages(&source).await.unwrap();
        let source_estimate = accounting.estimate(&source_messages[..2]);
        assert!((200..350).contains(&source_estimate), "{source_estimate}");
        assert_eq!(compacted_messages(&source)[1].id, retained);

        for (before, expected, token_source) in [
            (Some(fresh), source_estimate, TokenSource::Estimate),
            (None, 500, TokenSource::Provider),
        ] {
            let fork = SessionId::new();
            engine
                .copy_messages_to_session(fork, &source, before)
                .await
                .unwrap();
            let forked = engine.read_projection(fork).await.unwrap();
            let cx = RewriteCtx {
                window: Some(model_window(10_000, true)),
                token_accounting: TokenAccountingMode::Provider,
                ..context(fork, retained, &model, &forked, &log, &transcript)
            };
            let pressure = pressure(&cx).await;
            assert_eq!(pressure.used, expected as u64);
            assert!(!pressure.over());
            assert!(recorded_usage(&forked).is_none());
            let messages = transcript.messages(&forked).await.unwrap();
            let usage = accounting.tokens_in_use(&messages, true);
            assert_eq!((usage.tokens, usage.source), (expected, token_source));

            let copied = compacted_messages(&forked);
            assert!(copied[1].tokens.is_none());
            if before.is_none() {
                assert!(copied[2].context_seq > copied[0].context_seq);
            }
        }
    }

    // 2. Mid-turn harness compaction cases (with/without round usage, and step-folded parts).
    for (record_rounds, step_fold) in [(true, false), (false, false), (true, true)] {
        assert_fork_usage_after_harness_compaction(&engine, record_rounds, step_fold).await;
    }

    // 3. Step-cut window drops later usage unless a full compaction resets the window.
    for full_compaction in [false, true] {
        assert_fork_usage_in_step_cut_window(&engine, full_compaction).await;
    }
}

async fn assert_fork_usage_in_step_cut_window(engine: &SessionEngine, full_compaction: bool) {
    use hya_domain::domain::{FinishReason, context_tokens::TokenSource};

    let session = SessionId::new();
    let log = MemLog(Mutex::new(Projection::default()));
    let model = ModelRef::new("p/m");
    let start_turn = || {
        log.push_user(session, "next request".into());
        let message = MessageId::new();
        log.push(Event::MessageStarted {
            session,
            message,
            role: Role::Assistant,
            agent: None,
            model: Some(model.clone()),
        });
        message
    };
    let text = |message, delta| {
        let part = PartId::new();
        log.push(crate::events::text_start(session, message, part));
        log.push(crate::events::text_delta(session, message, part, delta));
        log.push(crate::events::text_end(session, message, part));
    };
    let compact = |message| {
        let events = compact_events(&log.snap(), session, message);
        for event in events {
            log.push(event);
        }
    };
    let finish = |message, input| {
        text(message, "short reply".into());
        let tokens = TokenUsage {
            input,
            ..TokenUsage::default()
        };
        log.push(Event::UsageRecorded {
            session,
            message: Some(message),
            step: None,
            model: model.clone(),
            cost: None,
            purpose: UsagePurpose::Turn,
            tokens,
        });
        log.push(Event::MessageFinished {
            session,
            message,
            role: Role::Assistant,
            finish: FinishReason::Stop,
            tokens: Some(tokens),
            cause: None,
        });
    };

    let folded = start_turn();
    let folded_text = "folded step output from the earlier tool call here\n".repeat(1_000);
    text(folded, folded_text.clone());
    log.push(crate::events::step_started(session, folded, 1));
    compact(folded);
    finish(folded, 500);
    finish(start_turn(), 600);
    if full_compaction {
        let fresh = start_turn();
        compact(fresh);
        finish(fresh, 600);
    }

    let source = log.snap();
    assert!(
        source
            .session
            .messages
            .iter()
            .any(|m| m.id == folded && m.folded_parts == 1)
    );
    assert_eq!(recorded_usage(&source).unwrap(), 600);
    let fork = SessionId::new();
    engine
        .copy_messages_to_session(fork, &source, None)
        .await
        .unwrap();
    let forked = engine.read_projection(fork).await.unwrap();
    let transcript = MemTranscript(model.clone());
    let cx = RewriteCtx {
        window: Some(model_window(10_000, true)),
        token_accounting: TokenAccountingMode::Provider,
        ..context(
            fork,
            forked.session.messages.last().unwrap().id,
            &model,
            &forked,
            &log,
            &transcript,
        )
    };
    let messages = transcript.messages(&forked).await.unwrap();
    let resends_folded = messages.iter().any(|message| {
        matches!(message, Message::Assistant { parts, .. } if parts.iter().any(
            |part| matches!(part, Part::Text { text, .. } if text == &folded_text)
        ))
    });
    assert_eq!(resends_folded, !full_compaction);
    let accounting = TokenAccounting::new(TokenAccountingMode::Provider);
    let usage = accounting.tokens_in_use(&messages, true);
    let pressure = pressure(&cx).await;
    if full_compaction {
        assert_eq!(usage.source, TokenSource::Provider);
        assert_eq!(pressure.used, 600);
        assert!(!pressure.over());
    } else {
        assert!(
            pressure.over(),
            "fork resends 1,000 folded lines with {usage:?}, {pressure:?}, over={}",
            pressure.over()
        );
        assert_eq!(usage.source, TokenSource::Estimate);
        assert_eq!(pressure.used, accounting.estimate(&messages) as u64);
        assert!(
            compacted_messages(&forked)
                .iter()
                .filter(|m| m.role == Role::Assistant)
                .all(|m| m.tokens.is_none())
        );
    }
}

async fn assert_fork_usage_after_harness_compaction(
    engine: &SessionEngine,
    record_rounds: bool,
    step_fold: bool,
) {
    use hya_domain::domain::{FinishReason, context_tokens::TokenSource};

    let session = SessionId::new();
    let log = MemLog(Mutex::new(Projection::default()));
    let (_, message) = seed_two_turns(session, &log);
    let model = ModelRef::new("p/m");
    let usage = |input| TokenUsage {
        input,
        ..TokenUsage::default()
    };
    let record = |input| {
        log.push(Event::UsageRecorded {
            session,
            message: Some(message),
            step: None,
            model: model.clone(),
            cost: None,
            purpose: UsagePurpose::Turn,
            tokens: usage(input),
        });
    };
    if record_rounds {
        record(8_500);
    }
    let folded_text = "folded step contents ".repeat(3_000);
    if step_fold {
        let part = PartId::new();
        log.push(crate::events::text_start(session, message, part));
        log.push(crate::events::text_delta(
            session,
            message,
            part,
            folded_text.clone(),
        ));
        log.push(crate::events::step_started(session, message, 1));
    }
    let transcript = MemTranscript(model.clone());
    let summarizer = FakeSummarizer(Some("handoff".into()));
    let before = log.snap();
    let cx = RewriteCtx {
        window: Some(model_window(10_000, true)),
        token_accounting: TokenAccountingMode::Provider,
        models: Some(&summarizer),
        ..context(session, message, &model, &before, &log, &transcript)
    };
    assert!(rewrite_now(cx, &[]).await.unwrap());
    let part = PartId::new();
    log.push(crate::events::text_start(session, message, part));
    log.push(crate::events::text_delta(
        session,
        message,
        part,
        "short reply".into(),
    ));
    if record_rounds {
        record(500);
    }
    log.push(Event::MessageFinished {
        session,
        message,
        role: Role::Assistant,
        finish: FinishReason::Stop,
        tokens: Some(usage(9_000)),
        cause: None,
    });

    let source = log.snap();
    let fork = SessionId::new();
    engine
        .copy_messages_to_session(fork, &source, None)
        .await
        .unwrap();
    let forked = Projection::from_events(&engine.replay(fork).await.unwrap());
    let accounting = TokenAccounting::new(TokenAccountingMode::Provider);
    let source_messages = transcript.messages(&source).await.unwrap();
    let fork_messages = transcript.messages(&forked).await.unwrap();
    let source_use = accounting.tokens_in_use(&source_messages, true);
    if record_rounds {
        assert_eq!(source_use.tokens, 500);
    } else {
        assert_eq!(source_use.source, TokenSource::Estimate);
    }
    if step_fold {
        let resent = |messages: &[Message]| {
            messages
                .iter()
                .filter_map(|message| match message {
                    Message::Assistant { parts, .. } => Some(parts),
                    _ => None,
                })
                .flatten()
                .filter(|part| matches!(part, Part::Text { text, .. } if *text == folded_text))
                .count()
        };
        assert_eq!(resent(&source_messages), 0);
        let pressure = pressure(&cx).await;
        assert!(
            resent(&fork_messages) == 0 || pressure.over(),
            "fork resends folded text below the compaction threshold: {pressure:?}"
        );
    } else {
        assert_eq!(accounting.tokens_in_use(&fork_messages, true), source_use);
    }
}
