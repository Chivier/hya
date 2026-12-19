//! The default verifier is the bundle's own agent, and later rounds restate
//! the target.
use super::*;
use std::sync::Mutex;

/// Scripts the next child session's final reply, or its failure to run.
pub(super) fn reviewer_reply(
    host: &TestHost,
    reply: Result<String, CallError>,
) -> Result<(), CallError> {
    host.script(
        turn_runner::SPAWN_SESSION_AND_RUN,
        reply.map(|text| {
            Packet::new(h::TurnOutcome {
                session: SessionId::new().to_string(),
                output_text: text,
                ..Default::default()
            })
        }),
    )
}

fn planner_reply(host: &TestHost, directive: &str) -> Result<(), CallError> {
    host.script(
        model_caller::COMPLETE,
        Ok(Packet::new(CompleteResponse {
            text: json!({"directive": directive, "continuity_brief": "branch is clean"})
                .to_string(),
            ..Default::default()
        })),
    )
}

async fn run_driver(host: &TestHost, budget: u32) -> Result<String, CallError> {
    let driver = NativeLoopDriver::new(Arc::new(LoopService::new()));
    let args = json!({"target": "answer.txt holds 42", "budget": budget});
    let result = driver
        .run(&host.context(), loop_args(SessionId::new(), args)?)
        .await?;
    assert_eq!(result.message.exit_code, 0, "{:?}", result.message);
    Ok(result.message.stdout)
}

#[tokio::test]
async fn the_verifier_agent_is_started_and_its_verdict_decides_stop_or_continue()
-> Result<(), CallError> {
    // No bus route and no hook: the default verifier decides. The model
    // caller is scripted for the planner only, so a verdict can only come
    // from the verifier agent's child session.
    let host = legacy_host();
    script_worker(&host, SessionId::new())?;
    reviewer_reply(
        &host,
        Ok(
            "answer.txt holds 41.\n```json\n{\"score\": 30, \"satisfied\": false, \
            \"evidence_quality\": \"verified\", \"critical_gaps\": [\"answer.txt holds 41\"], \
            \"iteration_summary\": \"wrote 41\", \"reason\": \"wrong value\"}\n```"
                .into(),
        ),
    )?;
    planner_reply(&host, "write 42 into answer.txt")?;
    script_worker(&host, SessionId::new())?;
    reviewer_reply(
        &host,
        Ok(
            "I read {answer.txt}: it holds 42.\n{\"score\": 96, \"satisfied\": true, \
            \"evidence_quality\": \"verified\", \"critical_gaps\": [], \
            \"iteration_summary\": \"wrote 42\", \"reason\": \"cat answer.txt prints 42\"}"
                .into(),
        ),
    )?;
    let stdout = run_driver(&host, 5).await?;
    assert!(
        stdout.contains(r#"Achieved { iterations: 2, reason: "satisfied: score 96" }"#),
        "{stdout}"
    );
    Ok(())
}

#[tokio::test]
async fn a_failed_or_unparseable_review_is_not_satisfied() -> Result<(), CallError> {
    let cancel = CancellationToken::new();
    let session = SessionId::new();

    // The agent cannot start.
    let host = legacy_host();
    reviewer_reply(
        &host,
        Err(hya_bundle_native_v3::error(STATUS_UNAVAILABLE, "no agent")),
    )?;
    let context = host.context();
    let verifier = AgentLoopVerifier::new(&context, session, None, None);
    let failed = verifier.grade("target", "I am done", &cancel).await?;
    assert!(!failed.satisfied && failed.score == 0);
    assert_eq!(failed.evidence_quality, EvidenceQuality::Missing);
    assert!(
        failed.reason.starts_with(VERIFIER_FAILED_REASON) && failed.reason.contains("no agent"),
        "{}",
        failed.reason
    );

    // The child session ran and reported an error, with a verdict-shaped text.
    host.script(
        turn_runner::SPAWN_SESSION_AND_RUN,
        Ok(Packet::new(h::TurnOutcome {
            session: SessionId::new().to_string(),
            output_text: r#"{"score": 100, "satisfied": true, "evidence_quality": "verified"}"#
                .into(),
            error: Some("turn aborted".into()),
            ..Default::default()
        })),
    )?;
    let errored = verifier.grade("target", "I am done", &cancel).await?;
    assert!(!errored.satisfied && errored.reason.ends_with("turn aborted"));

    // The agent ended without a verdict.
    for reply in [
        "Looks fine to me.",
        r#"Claim: {"score": 99, "satisfied": true, "evidence_quality": "verified"}. No evidence."#,
        "",
        "{\"score\": 100, \"satisfied\": tru",
    ] {
        reviewer_reply(&host, Ok(reply.into()))?;
        let silent = verifier.grade("target", "I am done", &cancel).await?;
        assert!(!silent.satisfied && silent.score == 0, "{reply}");
        assert_eq!(silent.reason, VERIFIER_NO_VERDICT_REASON);
    }

    // In a run, such rounds never achieve the target and no model judge is
    // asked: the model caller has replies for the planner only, and a
    // satisfied verdict from it would end the run as achieved.
    let host = legacy_host();
    script_worker(&host, SessionId::new())?;
    reviewer_reply(&host, Err(STATUS_UNAVAILABLE.into()))?;
    planner_reply(&host, "step one")?;
    script_worker(&host, SessionId::new())?;
    reviewer_reply(&host, Ok("All good, trust me.".into()))?;
    planner_reply(&host, "step two")?;
    // The wrap-up pass after the budget is spent.
    script_worker(&host, SessionId::new())?;
    let stdout = run_driver(&host, 2).await?;
    assert!(
        stdout.contains(r#"BudgetLimited { iterations: 2, which: "max_iterations" }"#),
        "{stdout}"
    );
    Ok(())
}

#[tokio::test]
async fn a_verdict_sent_out_of_line_is_read() -> Result<(), CallError> {
    // The host sends a reply over 1 KiB as an attachment, not as output_text.
    let host = legacy_host();
    let mut reply = Packet::new(h::TurnOutcome {
        session: SessionId::new().to_string(),
        ..Default::default()
    });
    let text = format!(
        "{}\n{}",
        "I ran make check and read answer.txt. ".repeat(40),
        r#"{"score": 96, "satisfied": true, "evidence_quality": "verified", "critical_gaps": [], "iteration_summary": "wrote 42", "reason": "cat answer.txt prints 42"}"#
    );
    assert!(text.len() > 1024);
    reply.message.output_body = Some(reply.attach(hya_bus::AttachmentData {
        media: 0,
        bytes: text.into_bytes(),
    })?);
    host.script(turn_runner::SPAWN_SESSION_AND_RUN, Ok(reply))?;
    let context = host.context();
    let verifier = AgentLoopVerifier::new(&context, SessionId::new(), None, None);
    let cancel = CancellationToken::new();
    let verdict = verifier
        .grade("answer.txt holds 42", "done", &cancel)
        .await?;
    assert!(
        verdict.satisfied && verdict.score == 96,
        "{}",
        verdict.reason
    );

    // A turn cut short by its output limit gives no verdict, whatever it ends with.
    host.script(
        turn_runner::SPAWN_SESSION_AND_RUN,
        Ok(Packet::new(h::TurnOutcome {
            session: SessionId::new().to_string(),
            output_text: r#"{"score": 100, "satisfied": true}"#.into(),
            finish_reason: hya_bus::wire::FinishReason::Length as i32,
            ..Default::default()
        })),
    )?;
    let truncated = verifier.grade("target", "done", &cancel).await?;
    assert_eq!(truncated.reason, VERIFIER_NO_VERDICT_REASON);
    Ok(())
}

struct RecordingExecutor(Mutex<Vec<String>>);

#[async_trait]
impl IterationExecutor for RecordingExecutor {
    async fn run_iteration(
        &self,
        directive: &str,
        _: &CancellationToken,
    ) -> Result<String, CallError> {
        self.0.lock().unwrap().push(directive.into());
        Ok(String::new())
    }
}

#[tokio::test]
async fn later_round_directives_restate_the_target() {
    let target = "answer.txt holds 42\nand `make check` passes";
    let scripted = Arc::new(ScriptedLoop {
        verdicts: vec![verdict(40, false, &["a"]), verdict(95, true, &[])],
        dirs: vec![("fix the value".into(), false)],
        v_calls: Arc::new(AtomicUsize::new(0)),
        p_calls: Arc::new(AtomicUsize::new(0)),
    });
    let executor = RecordingExecutor(Mutex::new(Vec::new()));
    let outcome = drive_loop(
        &executor,
        scripted.clone(),
        scripted,
        target.into(),
        LoopConfig::default(),
        CancellationToken::new(),
        None,
    )
    .await
    .unwrap();
    assert!(matches!(
        outcome,
        DriverRunOutcome::Achieved { iterations: 2, .. }
    ));
    let directives = executor.0.lock().unwrap();
    assert_eq!(directives[0], target);
    // Round 2 carries the target verbatim, then the planner's step and brief.
    let round_two = &directives[1];
    let at = |needle: &str| {
        round_two
            .find(needle)
            .unwrap_or_else(|| panic!("{round_two}"))
    };
    assert!(round_two.starts_with(&format!("## TARGET\n{target}\n")));
    assert!(at("## THIS ROUND\nfix the value") > at(target));
    assert!(at("## CONTEXT\nbrief") > at("## THIS ROUND"));
}

#[test]
fn the_bundle_ships_the_verifier_agent_it_names() {
    // The name in code must match the packaged agent definition.
    let root = concat!(env!("CARGO_MANIFEST_DIR"), "/..");
    let path = format!("agents/{VERIFIER_AGENT}.md");
    let agent = std::fs::read_to_string(format!("{root}/{path}")).unwrap();
    assert!(agent.contains(&format!("\nid: {VERIFIER_AGENT}\n")));
    assert!(agent.contains("\nprivate: true\n"));
    let manifest = std::fs::read_to_string(format!("{root}/bundle.yaml")).unwrap();
    assert!(manifest.contains(&format!("agents:\n  - path: {path}\n")));
    // The verdict shape the agent is told to end with is the one the parser reads.
    for field in [
        "score",
        "satisfied",
        "evidence_quality",
        "critical_gaps",
        "iteration_summary",
        "reason",
    ] {
        assert!(agent.contains(&format!("\"{field}\"")), "{field}");
    }
}
