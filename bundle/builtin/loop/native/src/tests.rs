#![allow(clippy::unwrap_used, clippy::panic)]

use super::*;
use async_trait::async_trait;
use hya_bundle_iteration_driver::DriverRunOutcome;
use hya_bus::dispatch::host::{capability_directory, model_caller};
use hya_bus::test_host::TestHost;
use hya_bus::wire::host::CompleteResponse;
use hya_bus::{CallError, ModelRef, Packet};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

#[cfg(hya_bus)]
mod bus;
mod review;

fn legacy_host() -> TestHost {
    let host = TestHost::new(LOOP_BUNDLE_ID);
    #[cfg(hya_bus)]
    let host = {
        let mut legacy = host;
        legacy.remove_interface(hya_bus::dispatch::host::capability_directory::ID);
        legacy
    };
    host
}

fn model_host(reply: Result<String, CallError>) -> TestHost {
    let host = TestHost::new("hya/loop");
    host.script(
        model_caller::COMPLETE,
        reply.map(|text| {
            Packet::new(CompleteResponse {
                text,
                ..Default::default()
            })
        }),
    )
    .unwrap();
    host
}

fn verdict(score: u8, satisfied: bool, gaps: &[&str]) -> VerifierVerdict {
    VerifierVerdict {
        score,
        satisfied,
        evidence_quality: if satisfied {
            EvidenceQuality::Verified
        } else {
            EvidenceQuality::ClaimOnly
        },
        critical_gaps: gaps.iter().map(|s| (*s).into()).collect(),
        iteration_summary: format!("score {score}"),
        reason: "r".into(),
    }
}

fn predicate(command: &str, mode: PredicateMode) -> LoopPredicate {
    LoopPredicate {
        command: command.into(),
        mode,
        timeout: Duration::from_secs(5),
        workdir: std::env::temp_dir(),
    }
}

struct ScriptedLoop {
    verdicts: Vec<VerifierVerdict>,
    dirs: Vec<(String, bool)>,
    v_calls: Arc<AtomicUsize>,
    p_calls: Arc<AtomicUsize>,
}

impl ScriptedLoop {
    fn constant(satisfied: bool) -> Arc<Self> {
        Arc::new(Self {
            verdicts: vec![VerifierVerdict {
                score: 100,
                satisfied,
                evidence_quality: EvidenceQuality::Verified,
                critical_gaps: vec![],
                iteration_summary: "scripted".into(),
                reason: "scripted".into(),
            }],
            dirs: vec![("continue".into(), false)],
            v_calls: Arc::new(AtomicUsize::new(0)),
            p_calls: Arc::new(AtomicUsize::new(0)),
        })
    }
}

#[async_trait]
impl LoopVerifier for ScriptedLoop {
    async fn grade(
        &self,
        _: &str,
        _: &str,
        _: &CancellationToken,
    ) -> Result<VerifierVerdict, CallError> {
        let i = self.v_calls.fetch_add(1, Ordering::SeqCst);
        Ok(self
            .verdicts
            .get(i)
            .or_else(|| self.verdicts.last())
            .cloned()
            .unwrap())
    }
}

#[async_trait]
impl LoopPlanner for ScriptedLoop {
    async fn plan_next(
        &self,
        _: &str,
        _: &[String],
        _: &VerifierVerdict,
        _: &str,
        _: &CancellationToken,
    ) -> Result<PlannerOutput, CallError> {
        let i = self.p_calls.fetch_add(1, Ordering::Relaxed);
        let (directive, strategy_change) = self
            .dirs
            .get(i)
            .or_else(|| self.dirs.last())
            .cloned()
            .unwrap();
        Ok(PlannerOutput {
            directive,
            continuity_brief: "brief".into(),
            planner_notes: "notes".into(),
            strategy_change,
            change_note: String::new(),
        })
    }
}

struct CountingExecutor(Arc<AtomicUsize>);

#[async_trait]
impl IterationExecutor for CountingExecutor {
    async fn run_iteration(&self, _: &str, _: &CancellationToken) -> Result<String, CallError> {
        self.0.fetch_add(1, Ordering::Relaxed);
        Ok(String::new())
    }
}

struct StaticStopHook {
    reason: Option<String>,
    calls: AtomicUsize,
}

#[async_trait]
impl LoopShouldStopHook for StaticStopHook {
    async fn should_stop(&self, _: &str, _: &str) -> Option<String> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.reason.clone()
    }
}

async fn drive_case(
    verdicts: Vec<VerifierVerdict>,
    dirs: Vec<(&str, bool)>,
    config: LoopConfig,
) -> (DriverRunOutcome, usize, usize, usize) {
    let ec = Arc::new(AtomicUsize::new(0));
    let sl = Arc::new(ScriptedLoop {
        verdicts,
        dirs: dirs.into_iter().map(|(d, s)| (d.into(), s)).collect(),
        v_calls: Arc::new(AtomicUsize::new(0)),
        p_calls: Arc::new(AtomicUsize::new(0)),
    });
    let out = drive_loop(
        &CountingExecutor(ec.clone()),
        sl.clone(),
        sl.clone(),
        "target".into(),
        config,
        CancellationToken::new(),
        None,
    )
    .await
    .unwrap();
    (
        out,
        sl.v_calls.load(Ordering::Relaxed),
        sl.p_calls.load(Ordering::Relaxed),
        ec.load(Ordering::Relaxed),
    )
}

fn gate_with_hook(
    verifier: Arc<ScriptedLoop>,
    hook: Option<Arc<dyn LoopShouldStopHook>>,
    pred: Option<LoopPredicate>,
) -> LoopGate<'static> {
    LoopGate::new(
        "target".into(),
        verifier,
        ScriptedLoop::constant(false),
        LoopConfig {
            predicate: pred,
            ..LoopConfig::default()
        },
    )
    .with_should_stop_hook(hook)
}

#[tokio::test]
async fn agent_loop_verifier_and_model_planner_parsing_and_degradation_matrix() {
    let model = Some(ModelRef::new("fake/verifier"));
    struct VerifierCase {
        reply: Result<String, CallError>,
        satisfied: bool,
        score: u8,
        quality: EvidenceQuality,
        gaps: &'static [&'static str],
        summary: &'static str,
        reason_needle: &'static str,
    }
    let cases = [
        VerifierCase {
            reply: Ok(r#"{"score": 87, "satisfied": true, "evidence_quality": "verified", "critical_gaps": [], "iteration_summary": "tests green", "reason": "all criteria met"}"#.into()),
            satisfied: true,
            score: 87,
            quality: EvidenceQuality::Verified,
            gaps: &[],
            summary: "tests green",
            reason_needle: "all criteria met",
        },
        VerifierCase {
            reply: Ok("```json\n{\"score\": 40, \"satisfied\": false, \"evidence_quality\": \"claim_only\", \"critical_gaps\": [\"no tests\"], \"reason\": \"unfinished\"}\n```".into()),
            satisfied: false,
            score: 40,
            quality: EvidenceQuality::ClaimOnly,
            gaps: &["no tests"],
            summary: "",
            reason_needle: "unfinished",
        },
        VerifierCase {
            reply: Ok(r#"{"score": 150, "satisfied": true, "evidence_quality": "verified"}"#.into()),
            satisfied: false,
            score: 0,
            quality: EvidenceQuality::Missing,
            gaps: &[],
            summary: "",
            reason_needle: VERIFIER_NO_VERDICT_REASON,
        },
        VerifierCase {
            reply: Ok("I think it looks done!".into()),
            satisfied: false,
            score: 0,
            quality: EvidenceQuality::Missing,
            gaps: &[],
            summary: "",
            reason_needle: VERIFIER_NO_VERDICT_REASON,
        },
        VerifierCase {
            reply: Err(hya_bus::status::STATUS_UNAVAILABLE.into()),
            satisfied: false,
            score: 0,
            quality: EvidenceQuality::Missing,
            gaps: &[],
            summary: "",
            reason_needle: VERIFIER_FAILED_REASON,
        },
    ];
    for c in cases {
        let rt = TestHost::new(LOOP_BUNDLE_ID);
        review::reviewer_reply(&rt, c.reply).unwrap();
        let got = AgentLoopVerifier::new(&rt.context(), SessionId::new(), model.clone(), None)
            .grade(
                "target",
                "[User] do it\n[Assistant] work",
                &CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(
            (got.satisfied, got.score, got.evidence_quality),
            (c.satisfied, c.score, c.quality)
        );
        assert_eq!(
            got.critical_gaps,
            c.gaps.iter().map(|s| (*s).to_string()).collect::<Vec<_>>()
        );
        if !c.summary.is_empty() {
            assert_eq!(got.iteration_summary, c.summary);
        }
        assert!(
            got.reason.contains(c.reason_needle),
            "reason: {}",
            got.reason
        );
    }

    let v = VerifierVerdict {
        score: 10,
        satisfied: false,
        evidence_quality: EvidenceQuality::Missing,
        critical_gaps: vec!["everything".into()],
        iteration_summary: "started".into(),
        reason: "not yet".into(),
    };
    let good_rt = model_host(Ok(
        r#"{"directive": "write the failing test", "continuity_brief": "branch is clean", "planner_notes": "focus on parser", "strategy_change": true}"#.into(),
    ));
    let plan = ModelLoopPlanner::new(&good_rt.context(), model.clone())
        .plan_next("target", &[], &v, "", &CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(
        (
            plan.directive.as_str(),
            plan.continuity_brief.as_str(),
            plan.planner_notes.as_str(),
            plan.strategy_change
        ),
        (
            "write the failing test",
            "branch is clean",
            "focus on parser",
            true
        )
    );

    let bad_rt = model_host(Ok("just keep going".into()));
    let fb = ModelLoopPlanner::new(&bad_rt.context(), model)
        .plan_next("target", &[], &v, "prior notes", &CancellationToken::new())
        .await
        .unwrap();
    assert!(!fb.directive.is_empty() && !fb.strategy_change && fb.planner_notes.is_empty());
}

#[tokio::test]
async fn loop_gate_should_stop_hook_and_broken_predicate_precedence() {
    let v1 = ScriptedLoop::constant(true);
    let h1 = Arc::new(StaticStopHook {
        reason: Some("worker says done".into()),
        calls: AtomicUsize::new(0),
    });
    match gate_with_hook(v1.clone(), Some(h1.clone()), None)
        .judge("[User] do it\n[Assistant] work", &CancellationToken::new())
        .await
        .unwrap()
    {
        GateOutcome::Stop { reason } => {
            assert_eq!(reason, "hya/loop:should_stop: worker says done")
        }
        _ => panic!("expected hook stop"),
    }
    assert_eq!(
        (
            h1.calls.load(Ordering::SeqCst),
            v1.v_calls.load(Ordering::SeqCst)
        ),
        (1, 0)
    );

    for hook in [
        Some(Arc::new(StaticStopHook {
            reason: None,
            calls: AtomicUsize::new(0),
        }) as Arc<dyn LoopShouldStopHook>),
        None,
    ] {
        let v = ScriptedLoop::constant(true);
        match gate_with_hook(v.clone(), hook, None)
            .judge("[User] do it\n[Assistant] work", &CancellationToken::new())
            .await
            .unwrap()
        {
            GateOutcome::Stop { reason } => assert_eq!(reason, "satisfied: score 100"),
            _ => panic!("expected satisfied stop"),
        }
        assert_eq!(v.v_calls.load(Ordering::SeqCst), 1);
    }

    let hook = Arc::new(StaticStopHook {
        reason: Some("worker says done".into()),
        calls: AtomicUsize::new(0),
    });
    let broken = LoopPredicate::new("exit 127", PredicateMode::Until, std::env::temp_dir());
    match gate_with_hook(ScriptedLoop::constant(false), Some(hook), Some(broken))
        .judge("[User] do it\n[Assistant] work", &CancellationToken::new())
        .await
        .unwrap()
    {
        GateOutcome::InvalidCondition { reason } => {
            assert!(reason.starts_with("broken condition"), "{reason}")
        }
        _ => panic!("expected broken-condition invalid outcome"),
    }
}

#[tokio::test]
async fn loop_gate_iterates_until_satisfied_and_skips_planner_on_terminal_success() {
    let (out, vc, pc, ec) = drive_case(
        vec![
            verdict(40, false, &["a"]),
            verdict(76, false, &["b"]),
            verdict(93, true, &[]),
        ],
        vec![("d1", false), ("d2", false), ("d3", false)],
        LoopConfig::default(),
    )
    .await;
    assert!(matches!(
        out,
        DriverRunOutcome::Achieved { iterations: 3, .. }
    ));
    assert_eq!((vc, pc, ec), (3, 2, 3));

    let (imm, _, pc2, _) = drive_case(
        vec![verdict(95, true, &[])],
        vec![("d", false)],
        LoopConfig::default(),
    )
    .await;
    assert!(matches!(
        imm,
        DriverRunOutcome::Achieved { iterations: 1, .. }
    ));
    assert_eq!(pc2, 0);
}

#[tokio::test]
async fn loop_gate_budget_exhaustion_exact_budget_and_validation_bounds() {
    let dirs = vec![("d1", false), ("d2", false), ("d3", false)];
    let (exhausted, _, _, _) = drive_case(
        vec![verdict(50, false, &[])],
        dirs.clone(),
        LoopConfig {
            budget: 3,
            max_no_progress: 0,
            ..LoopConfig::default()
        },
    )
    .await;
    assert_eq!(
        exhausted,
        DriverRunOutcome::BudgetLimited {
            iterations: 3,
            which: "max_iterations".into(),
        }
    );

    let (exact, _, _, ec) = drive_case(
        vec![verdict(95, true, &[])],
        dirs,
        LoopConfig {
            budget: 3,
            stop_when_satisfied: false,
            max_no_progress: 0,
            ..LoopConfig::default()
        },
    )
    .await;
    assert_eq!(
        exact,
        DriverRunOutcome::BudgetLimited {
            iterations: 3,
            which: "max_iterations".into(),
        }
    );
    assert_eq!(ec, 4);

    assert!(
        validate_budget(&LoopConfig {
            budget: 101,
            ..LoopConfig::default()
        })
        .is_err()
    );
    assert!(
        validate_budget(&LoopConfig {
            budget: 0,
            ..LoopConfig::default()
        })
        .is_err()
    );
    assert!(
        validate_budget(&LoopConfig {
            budget: 10,
            ..LoopConfig::default()
        })
        .is_ok()
    );
    assert_eq!((clamp_budget(0), clamp_budget(7)), (1, 7));
    assert_eq!(clamp_budget(500), HARD_MAX_ITERATIONS);
}

#[tokio::test]
async fn loop_gate_stall_guards_detect_no_progress_and_repeated_directive() {
    let (np, _, _, _) = drive_case(
        vec![verdict(50, false, &["x"])],
        vec![("d1", false), ("d2", false)],
        LoopConfig::default(),
    )
    .await;
    assert_eq!(np, DriverRunOutcome::Stalled { iterations: 3 });

    let (rep, _, _, _) = drive_case(
        vec![verdict(50, false, &["g"])],
        vec![("same", false)],
        LoopConfig {
            budget: 10,
            max_no_progress: 0,
            ..LoopConfig::default()
        },
    )
    .await;
    assert_eq!(rep, DriverRunOutcome::Stalled { iterations: 2 });
}

#[tokio::test]
async fn loop_gate_cancellation_interrupts_predicate_wait() {
    let cancel = CancellationToken::new();
    let sl = Arc::new(ScriptedLoop {
        verdicts: vec![verdict(0, false, &[])],
        dirs: vec![("next".into(), false)],
        v_calls: Arc::new(AtomicUsize::new(0)),
        p_calls: Arc::new(AtomicUsize::new(0)),
    });
    let cfg = LoopConfig {
        predicate: Some(LoopPredicate::new(
            "exec sleep 2",
            PredicateMode::Until,
            std::env::temp_dir(),
        )),
        ..LoopConfig::default()
    };
    let exec = CountingExecutor(Arc::new(AtomicUsize::new(0)));
    let run = drive_loop(
        &exec,
        sl.clone(),
        sl,
        "target".into(),
        cfg,
        cancel.clone(),
        None,
    );
    let trigger = async {
        tokio::task::yield_now().await;
        cancel.cancel();
    };
    let (outcome, ()) = tokio::join!(run, trigger);
    assert_eq!(outcome.unwrap(), DriverRunOutcome::Cancelled);
}

// ---------------------------------------------------------------------------
// 4. Deterministic predicates
// ---------------------------------------------------------------------------

#[tokio::test]
async fn loop_predicate_gate_table_until_while_broken_and_timeout() {
    enum Expect {
        Stop(&'static str),
        Continue,
        Invalid(&'static str),
    }

    for (cmd, mode, verifier_sat, expected) in [
        ("true", PredicateMode::Until, true, Expect::Stop("until")),
        ("false", PredicateMode::Until, true, Expect::Continue),
        ("false", PredicateMode::While, true, Expect::Stop("while")),
        (
            "exit 127",
            PredicateMode::Until,
            false,
            Expect::Invalid("broken condition"),
        ),
    ] {
        let gate = gate_with_hook(
            ScriptedLoop::constant(verifier_sat),
            None,
            Some(predicate(cmd, mode)),
        );
        let out = gate
            .judge("transcript", &CancellationToken::new())
            .await
            .unwrap();
        match (expected, out) {
            (Expect::Stop(n), GateOutcome::Stop { reason }) => {
                assert!(reason.contains(n), "{cmd}: {reason}")
            }
            (Expect::Continue, GateOutcome::Continue { .. }) => {}
            (Expect::Invalid(n), GateOutcome::InvalidCondition { reason }) => {
                assert!(reason.contains(n), "{cmd}: {reason}")
            }
            _ => panic!("unexpected gate outcome for `{cmd}`"),
        }
    }

    let mut timed = predicate("exec sleep 1", PredicateMode::Until);
    timed.timeout = Duration::from_millis(50);
    match gate_with_hook(ScriptedLoop::constant(false), None, Some(timed))
        .judge("transcript", &CancellationToken::new())
        .await
        .unwrap()
    {
        GateOutcome::InvalidCondition { reason } => {
            assert!(reason.contains("broken condition"), "{reason}")
        }
        _ => panic!("expected invalid condition on timeout"),
    }
}

#[tokio::test]
async fn loop_predicate_unit_evaluation_outcomes() {
    assert!(matches!(
        predicate("true", PredicateMode::Until).evaluate().await,
        LoopPredicateOutcome::Satisfied { .. }
    ));
    assert!(matches!(
        predicate("false", PredicateMode::Until).evaluate().await,
        LoopPredicateOutcome::Continue
    ));
    match predicate("exit 42", PredicateMode::Until).evaluate().await {
        LoopPredicateOutcome::Broken { detail } => assert!(detail.contains("42"), "{detail}"),
        other => panic!("expected broken, got {other:?}"),
    }
}

use hya_bus::SessionId;
use hya_bus::conversion::{decode_body, json as attach_json};
use hya_bus::dispatch::{
    bundle::{driver::Handler as _, service::Handler as _},
    host::{session_store, turn_runner},
};
use hya_bus::status::{
    STATUS_CANCELLED, STATUS_INVALID_ARGUMENT, STATUS_NOT_FOUND, STATUS_UNAVAILABLE,
};
use hya_bus::wire::{self as w, bundle as b, host as h};
use serde_json::{Value, json};

fn script_worker(host: &TestHost, child: SessionId) -> Result<(), CallError> {
    host.script(
        turn_runner::SPAWN_SESSION_AND_RUN,
        Ok(Packet::new(h::TurnOutcome {
            session: child.to_string(),
            ..Default::default()
        })),
    )?;
    host.script(
        session_store::READ_PROJECTION,
        Ok(Packet::new(h::ReadProjectionResponse {
            projection: Some(h::ProjectionView {
                messages: vec![h::ProjectedMessage {
                    message: Some(w::Message {
                        role: w::MessageRole::Assistant as i32,
                        parts: vec![w::MessagePart {
                            content: Some(w::message_part::Content::Text("worker evidence".into())),
                            ..Default::default()
                        }],
                        ..Default::default()
                    }),
                    ..Default::default()
                }],
                ..Default::default()
            }),
        })),
    )
}

fn loop_args(
    session: SessionId,
    args: Value,
) -> Result<Packet<b::RunRequest, hya_bus::AttachmentData>, CallError> {
    let mut request = Packet::new(b::RunRequest {
        session: session.to_string(),
        agent: Some("hya-main".into()),
        workdir: std::env::temp_dir().as_os_str().as_encoded_bytes().to_vec(),
        ..Default::default()
    });
    request.message.args = Some(attach_json(&mut request, &args)?);
    Ok(request)
}

fn script_bus_hook(host: &TestHost, output: Value) -> Result<(), CallError> {
    host.script(capability_directory::DISCOVER, Err(STATUS_NOT_FOUND.into()))?;
    let payload = serde_json::to_vec(&json!({ "output": output })).unwrap();
    host.script(
        capability_directory::INVOKE,
        Ok(Packet::new(h::InvokeCapabilityResponse {
            served_by: Some(h::CapabilityMatch {
                provider: "test/hook".into(),
                spec: None,
            }),
            payload,
            prepared_events: Vec::new(),
        })),
    )
}

#[tokio::test]
async fn hook_evaluators_take_priority_and_failures_use_fallback() -> Result<(), CallError> {
    let host = TestHost::new(LOOP_BUNDLE_ID);
    let session = SessionId::new();
    let fallback = ScriptedLoop::constant(true);
    script_bus_hook(
        &host,
        json!({
            "score":91, "satisfied":true, "evidence_quality":"verified",
            "critical_gaps":[], "iteration_summary":"hook", "reason":"hook verdict"
        }),
    )?;
    script_bus_hook(
        &host,
        json!({"directive":"hook next step","continuity_brief":"hook"}),
    )?;
    let context = host.context();
    let verifier = HookLoopVerifier::new(&context, session, fallback.clone());
    let planner = HookLoopPlanner::new(&context, session, fallback.clone());
    let cancel = CancellationToken::new();
    let verdict = verifier.grade("target", "transcript", &cancel).await?;
    assert_eq!(verdict.reason, "hook verdict");
    assert_eq!(fallback.v_calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        planner
            .plan_next("target", &[], &verdict, "", &cancel)
            .await?
            .directive,
        "hook next step"
    );
    assert_eq!(fallback.p_calls.load(Ordering::SeqCst), 0);

    host.script(capability_directory::DISCOVER, Err(STATUS_NOT_FOUND.into()))?;
    host.script(capability_directory::INVOKE, Err(STATUS_UNAVAILABLE.into()))?;
    assert!(
        verifier
            .grade("target", "transcript", &cancel)
            .await?
            .satisfied
    );
    assert_eq!(fallback.v_calls.load(Ordering::SeqCst), 1);
    script_bus_hook(&host, json!({"directive":false}))?;
    assert_eq!(
        planner
            .plan_next("target", &[], &verdict, "", &cancel)
            .await?
            .directive,
        "continue"
    );
    assert_eq!(fallback.p_calls.load(Ordering::SeqCst), 1);
    Ok(())
}

#[tokio::test]
async fn agent_loop_verifier_and_model_planner_propagate_cancellation() -> Result<(), CallError> {
    let host = model_host(Err(STATUS_CANCELLED.into()));
    review::reviewer_reply(&host, Err(STATUS_CANCELLED.into()))?;
    let context = host.context();
    let cancel = CancellationToken::new();
    let v = AgentLoopVerifier::new(&context, SessionId::new(), None, None);
    let p = ModelLoopPlanner::new(&context, None);
    assert_eq!(
        v.grade("target", "", &cancel).await.unwrap_err().code,
        STATUS_CANCELLED
    );
    assert_eq!(
        p.plan_next("target", &[], &verdict(0, false, &[]), "", &cancel)
            .await
            .unwrap_err()
            .code,
        STATUS_CANCELLED
    );
    cancel.cancel();
    assert_eq!(
        v.grade("target", "", &cancel).await.unwrap_err().code,
        STATUS_CANCELLED
    );
    assert_eq!(
        p.plan_next("target", &[], &verdict(0, false, &[]), "", &cancel)
            .await
            .unwrap_err()
            .code,
        STATUS_CANCELLED
    );
    Ok(())
}

#[tokio::test]
async fn native_loop_driver_runs_a_child_and_reports_service_health() -> Result<(), CallError> {
    let host = TestHost::new(LOOP_BUNDLE_ID);
    // Both the stop consult and the verifier observe an empty directory.
    #[cfg(hya_bus)]
    for _ in 0..2 {
        host.script(
            hya_bus::dispatch::host::capability_directory::DISCOVER,
            Err(hya_bus::status::STATUS_NOT_FOUND.into()),
        )?;
    }
    let context = host.context();
    let service = Arc::new(LoopService::new());
    assert!(
        !service
            .health(&context, Packet::default())
            .await?
            .message
            .healthy
    );
    service.start(&context, Packet::default()).await?;
    script_worker(&host, SessionId::new())?;
    review::reviewer_reply(
        &host,
        Ok(
            r#"{"score":99,"satisfied":true,"evidence_quality":"verified","reason":"evidence"}"#
                .into(),
        ),
    )?;
    let driver = NativeLoopDriver::new(service.clone());
    let result = driver
        .run(
            &context,
            loop_args(SessionId::new(), json!({"target":"verify"}))?,
        )
        .await?;
    assert_eq!(result.message.exit_code, 0);
    assert!(
        result
            .message
            .stdout
            .contains(r#"Achieved { iterations: 1, reason: "satisfied: score 99" }"#),
        "{:?}",
        result.message
    );
    let health = service.health(&context, Packet::default()).await?;
    let details: Value = decode_body(&health, &health.message.details)?.unwrap();
    assert!(health.message.healthy);
    assert_eq!(details, json!({"active_runs":0, "completed_runs":1}));
    service.stop(&context, Packet::default()).await?;
    assert!(
        !service
            .health(&context, Packet::default())
            .await?
            .message
            .healthy
    );
    Ok(())
}

#[tokio::test]
async fn native_loop_driver_honors_stop_hook_and_rejects_conflicting_flags() -> Result<(), CallError>
{
    let host = TestHost::new(LOOP_BUNDLE_ID);
    let context = host.context();
    let service = Arc::new(LoopService::new());
    let driver = NativeLoopDriver::new(service.clone());
    let sid = SessionId::new();
    let error = driver
        .run(
            &context,
            loop_args(sid, json!({"target":"demo","while":"true","until":"true"}))?,
        )
        .await
        .unwrap_err();
    assert_eq!(error.code, STATUS_INVALID_ARGUMENT);
    assert_eq!(service.completed_runs(), 0);
    script_bus_hook(&host, json!({"stop":true,"reason":"stop point"}))?;
    script_worker(&host, SessionId::new())?;
    let result = driver
        .run(&context, loop_args(sid, json!({"target":"demo"}))?)
        .await?;
    assert!(result.message.stdout.contains("stop point"));
    assert_eq!(result.message.exit_code, 0);
    assert_eq!(service.completed_runs(), 1);
    Ok(())
}

#[tokio::test]
async fn broken_cli_predicate_is_reported_as_a_nonzero_exit() -> Result<(), CallError> {
    let host = TestHost::new("hya/loop");
    let context = host.context();
    let driver = NativeLoopDriver::new(Arc::new(LoopService::new()));
    script_worker(&host, SessionId::new())?;
    let result = driver
        .run(
            &context,
            loop_args(SessionId::new(), json!({"target":"demo","until":"exit 2"}))?,
        )
        .await?;
    assert_eq!(result.message.exit_code, 1);
    assert!(result.message.stdout.contains("InvalidCondition"));
    assert!(
        result.message.stderr.contains("exit"),
        "{:?}",
        result.message
    );
    Ok(())
}

#[tokio::test]
async fn should_stop_hook_failures_and_invalid_replies_do_not_end_the_loop() -> Result<(), CallError>
{
    let host = TestHost::new(LOOP_BUNDLE_ID);
    let context = host.context();
    let hook = RuntimeShouldStopHook::new(&context, SessionId::new());
    script_bus_hook(&host, json!({"stop":"not a boolean"}))?;
    assert_eq!(hook.should_stop("target", "transcript").await, None);
    host.script(capability_directory::DISCOVER, Err(STATUS_NOT_FOUND.into()))?;
    host.script(capability_directory::INVOKE, Err(STATUS_UNAVAILABLE.into()))?;
    assert_eq!(hook.should_stop("target", "transcript").await, None);
    script_bus_hook(&host, json!({"stop":true}))?;
    assert_eq!(
        hook.should_stop("target", "transcript").await,
        Some("no reason given".into())
    );
    Ok(())
}

#[tokio::test]
async fn prepared_loop_prompt_overrides_defaults_only_for_the_matching_skill()
-> Result<(), CallError> {
    use hya_bus::dispatch::host::catalog_reader;
    let host = TestHost::new("hya/loop");
    for _ in 0..2 {
        let mut reply = Packet::new(h::GetBundleResponse::default());
        let manifest = attach_json(
            &mut reply,
            &json!({
                "format_version": 5, "identity":{"id":"hya/loop","version":"0.2.0","publisher":"hya"},
                "digest":"fixture",
                "agents":[], "tools":[], "mcp":[], "hooks":[], "extensions":[], "schemas":[], "apis":[],
                "permission_modes":[],
                "skills":[{"local_id":"loop-verifier-prompt","stable_id":"bundle:hya/loop/skill/loop-verifier-prompt",
                    "source_path":"skills/loop-verifier-prompt/SKILL.md", "digest":"fixture","aliases":[],
                    "content":"---\nname: loop-verifier-prompt\n---\nInvestigate critical gaps.\n"}],
            }),
        )?;
        reply.message.bundle = Some(h::BundleDescriptor {
            id: "hya/loop".into(),
            manifest: Some(manifest),
            ..Default::default()
        });
        host.script(catalog_reader::GET_BUNDLE, Ok(reply))?;
    }
    let context = host.context();
    use crate::driver::resolve_skill_prompt;
    assert_eq!(
        resolve_skill_prompt(
            &context,
            "loop-verifier-prompt",
            DEFAULT_LOOP_VERIFIER_RUBRIC
        )
        .await,
        "Investigate critical gaps."
    );
    assert_eq!(
        resolve_skill_prompt(&context, "loop-planner-prompt", DEFAULT_LOOP_PLANNER_SYSTEM).await,
        DEFAULT_LOOP_PLANNER_SYSTEM
    );
    Ok(())
}
