//! The legacy hooks deliberately return different outcomes from the directory.
use super::*;
use hya_bundle_loop_contract::{self as contract, Contract, PLANNER, SHOULD_STOP, VERIFIER};
use hya_bus::dispatch::host::capability_directory as directory;
use hya_bus::status::{
    STATUS_DATA_LOSS, STATUS_FAILED_PRECONDITION, STATUS_NOT_FOUND, STATUS_PERMISSION_DENIED,
    STATUS_RESOURCE_EXHAUSTED,
};

fn provider(route: Contract, id: &str) -> h::CapabilityMatch {
    h::CapabilityMatch {
        provider: id.into(),
        spec: Some(hya_bus::bus::Spec {
            namespace: contract::NAMESPACE.into(),
            operation: route.operation.into(),
            major: contract::MAJOR,
            revision: contract::REVISION,
            schema_sha256: route.schema_sha256.to_vec(),
        }),
    }
}

fn discover(host: &TestHost, route: Contract) -> Result<(), CallError> {
    host.script(
        directory::DISCOVER,
        Ok(Packet::new(h::DiscoverCapabilitiesResponse {
            matches: vec![provider(route, "test/a")],
            selected_index: Some(0),
        })),
    )
}

fn respond(host: &TestHost, route: Contract, payload: Vec<u8>) -> Result<(), CallError> {
    host.script(
        directory::INVOKE,
        Ok(Packet::new(h::InvokeCapabilityResponse {
            served_by: Some(provider(route, "test/a")),
            payload,
            prepared_events: Vec::new(),
        })),
    )
}

fn script_hook(host: &TestHost, output: Value) -> Result<(), CallError> {
    let payload = serde_json::to_vec(&json!({ "output": output })).unwrap();
    host.script(
        directory::INVOKE,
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

#[test]
fn directory_is_optional() {
    let desc = Loop::new().describe();
    assert_eq!(desc.optional, [hya_bus::bus::requirement_v2()]);
    assert!(!desc.requires.contains(&hya_bus::bus::requirement_v2()));
}

#[tokio::test]
async fn verify_and_plan_use_independent_contracts_and_rediscover() -> Result<(), CallError> {
    let host = TestHost::new(LOOP_BUNDLE_ID);
    let ctx = host.context();
    let stub = ScriptedLoop::constant(true);
    let session = SessionId::new();
    let verify = HookLoopVerifier::new(&ctx, session, stub.clone());
    let plan = HookLoopPlanner::new(&ctx, session, stub.clone());
    let token = CancellationToken::new();

    let reply = contract::Verdict {
        score: 36,
        satisfied: false,
        evidence_quality: "claim_only".into(),
        critical_gaps: vec!["missing".into()],
        iteration_summary: "summary".into(),
        reason: "not yet".into(),
    };
    discover(&host, VERIFIER)?;
    respond(&host, VERIFIER, reply.encode().unwrap())?;
    let last = verify.grade("target", "candidate", &token).await?;
    assert_eq!(last.score, 36);
    assert!(!last.satisfied);
    assert_eq!(last.evidence_quality, EvidenceQuality::ClaimOnly);
    assert_eq!(last.critical_gaps, ["missing"]);
    assert_eq!(last.iteration_summary, "summary");
    assert_eq!(last.reason, "not yet");
    let directive = contract::Directive {
        directive: "investigate".into(),
        continuity_brief: "brief".into(),
        planner_notes: "context".into(),
        strategy_change: true,
        change_note: "new".into(),
    };
    discover(&host, PLANNER)?;
    respond(&host, PLANNER, directive.encode().unwrap())?;
    let history = ["summary".to_string()];
    let call = || plan.plan_next("target", &history, &last, "notes", &token);
    let step = call().await?;
    assert_eq!(step.directive, "investigate");
    assert_eq!(step.continuity_brief, "brief");
    assert_eq!(step.planner_notes, "context");
    assert!(step.strategy_change);
    assert_eq!(step.change_note, "new");

    host.script(directory::DISCOVER, Err(STATUS_NOT_FOUND.into()))?;
    script_hook(&host, json!({"directive":"legacy"}))?;
    assert_eq!(call().await?.directive, "legacy");
    assert_eq!(stub.v_calls.load(Ordering::Relaxed), 0);
    assert_eq!(stub.p_calls.load(Ordering::Relaxed), 0);
    Ok(())
}

#[tokio::test]
async fn no_replay_after_selection_or_denial() -> Result<(), CallError> {
    let host = TestHost::new(LOOP_BUNDLE_ID);
    let ctx = host.context();
    let stub = ScriptedLoop::constant(true);
    let session = SessionId::new();
    let verify = HookLoopVerifier::new(&ctx, session, stub.clone());
    let plan = HookLoopPlanner::new(&ctx, session, stub.clone());
    let token = CancellationToken::new();
    let call = || verify.grade("target", "record", &token);
    host.script(directory::DISCOVER, Err(STATUS_PERMISSION_DENIED.into()))?;
    assert_eq!(call().await.unwrap_err().code, STATUS_PERMISSION_DENIED);
    host.script(
        directory::DISCOVER,
        Ok(Packet::new(h::DiscoverCapabilitiesResponse {
            matches: vec![provider(VERIFIER, "test/a"), provider(VERIFIER, "test/b")],
            selected_index: None,
        })),
    )?;
    assert_eq!(call().await.unwrap_err().code, STATUS_FAILED_PRECONDITION);
    for status in [STATUS_CANCELLED, STATUS_NOT_FOUND, STATUS_UNAVAILABLE] {
        discover(&host, VERIFIER)?;
        host.script(directory::INVOKE, Err(status.into()))?;
        assert_eq!(call().await.unwrap_err().code, status);
    }
    discover(&host, VERIFIER)?;
    respond(&host, VERIFIER, vec![0xff])?;
    assert_eq!(call().await.unwrap_err().code, STATUS_DATA_LOSS);
    discover(&host, PLANNER)?;
    respond(&host, VERIFIER, vec![])?;
    let last = verdict(51, false, &[]);
    assert_eq!(
        plan.plan_next("target", &[], &last, "", &token)
            .await
            .unwrap_err()
            .code,
        STATUS_DATA_LOSS
    );
    assert_eq!(stub.v_calls.load(Ordering::Relaxed), 0);
    assert_eq!(stub.p_calls.load(Ordering::Relaxed), 0);
    Ok(())
}

#[tokio::test]
async fn size_limit_is_applied_after_selection_and_cancellation_precedes_work()
-> Result<(), CallError> {
    let host = TestHost::new(LOOP_BUNDLE_ID);
    let ctx = host.context();
    let stub = ScriptedLoop::constant(true);
    let session = SessionId::new();
    let verify = HookLoopVerifier::new(&ctx, session, stub.clone());
    let plan = HookLoopPlanner::new(&ctx, session, stub.clone());
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    let token = CancellationToken::new();
    let large = "x".repeat(contract::MAX_PAYLOAD);
    let last = verdict(70, false, &[]);
    discover(&host, VERIFIER)?;
    discover(&host, PLANNER)?;
    host.script(directory::DISCOVER, Err(STATUS_NOT_FOUND.into()))?;
    assert_eq!(
        verify
            .grade("target", "", &cancelled)
            .await
            .unwrap_err()
            .code,
        STATUS_CANCELLED
    );
    assert_eq!(
        plan.plan_next("target", &[], &last, "", &cancelled)
            .await
            .unwrap_err()
            .code,
        STATUS_CANCELLED
    );
    assert_eq!(
        verify
            .grade("target", &large, &token)
            .await
            .unwrap_err()
            .code,
        STATUS_RESOURCE_EXHAUSTED
    );
    assert_eq!(
        plan.plan_next("target", &[], &last, &large, &token)
            .await
            .unwrap_err()
            .code,
        STATUS_RESOURCE_EXHAUSTED
    );
    assert!(verify.grade("target", &large, &token).await?.satisfied);
    assert_eq!(stub.v_calls.load(Ordering::Relaxed), 1);
    Ok(())
}

#[tokio::test]
async fn stop_consult_fails_open_without_replaying_a_hook() -> Result<(), CallError> {
    let host = TestHost::new(LOOP_BUNDLE_ID);
    let ctx = host.context();
    let stop = RuntimeShouldStopHook::new(&ctx, SessionId::new());
    let call = || stop.should_stop("target", "evidence");
    for (flag, reason, expected) in [
        (true, "stop", Some("stop")),
        (true, "", Some("no reason given")),
        (false, "", None),
    ] {
        discover(&host, SHOULD_STOP)?;
        let reply = contract::Stop {
            stop: flag,
            reason: reason.into(),
        };
        respond(&host, SHOULD_STOP, reply.encode().unwrap())?;
        assert_eq!(call().await.as_deref(), expected);
    }
    discover(&host, SHOULD_STOP)?;
    host.script(directory::INVOKE, Err(STATUS_NOT_FOUND.into()))?;
    assert_eq!(call().await, None);
    discover(&host, SHOULD_STOP)?;
    respond(&host, SHOULD_STOP, vec![2])?;
    assert_eq!(call().await, None);
    host.script(directory::DISCOVER, Err(STATUS_NOT_FOUND.into()))?;
    script_hook(&host, json!({"stop":true,"reason":"legacy"}))?;
    assert_eq!(call().await.as_deref(), Some("legacy"));
    Ok(())
}

#[tokio::test]
async fn an_out_of_range_hook_score_is_not_a_verdict() -> Result<(), CallError> {
    let host = TestHost::new(LOOP_BUNDLE_ID);
    let ctx = host.context();
    let stub = ScriptedLoop::constant(false);
    let session = SessionId::new();
    let verify = HookLoopVerifier::new(&ctx, session, stub.clone());
    let plan = HookLoopPlanner::new(&ctx, session, stub.clone());
    let token = CancellationToken::new();
    host.script(directory::DISCOVER, Err(STATUS_NOT_FOUND.into()))?;
    script_hook(
        &host,
        json!({"score":150, "satisfied":false, "evidence_quality":"claim_only", "critical_gaps":["g"]}),
    )?;
    let last = verify.grade("target", "record", &token).await?;
    assert_eq!(stub.v_calls.load(Ordering::Relaxed), 1);
    assert!(last.score <= 100);

    // A granted planner receives the verdict under its 0..=100 contract.
    discover(&host, PLANNER)?;
    let directive = contract::Directive {
        directive: "investigate".into(),
        continuity_brief: String::new(),
        planner_notes: String::new(),
        strategy_change: false,
        change_note: String::new(),
    };
    respond(&host, PLANNER, directive.encode().unwrap())?;
    let step = plan.plan_next("target", &[], &last, "", &token).await?;
    assert_eq!(step.directive, "investigate");
    Ok(())
}

// A retired caller generation is refused at discovery before any route is
// selected, so the hook path still serves the run.
#[tokio::test]
async fn unavailable_discovery_keeps_the_legacy_path() -> Result<(), CallError> {
    let host = TestHost::new(LOOP_BUNDLE_ID);
    let ctx = host.context();
    let stub = ScriptedLoop::constant(false);
    let session = SessionId::new();
    let verify = HookLoopVerifier::new(&ctx, session, stub.clone());
    let plan = HookLoopPlanner::new(&ctx, session, stub.clone());
    let stop = RuntimeShouldStopHook::new(&ctx, session);
    let token = CancellationToken::new();

    host.script(directory::DISCOVER, Err(STATUS_UNAVAILABLE.into()))?;
    script_hook(
        &host,
        json!({"score":90, "satisfied":true, "evidence_quality":"verified", "critical_gaps":[]}),
    )?;
    let last = verify.grade("target", "record", &token).await?;
    assert_eq!(last.score, 90);
    host.script(directory::DISCOVER, Err(STATUS_UNAVAILABLE.into()))?;
    script_hook(&host, json!({"directive":"legacy"}))?;
    let step = plan.plan_next("target", &[], &last, "", &token).await?;
    assert_eq!(step.directive, "legacy");
    host.script(directory::DISCOVER, Err(STATUS_UNAVAILABLE.into()))?;
    script_hook(&host, json!({"stop":true,"reason":"legacy"}))?;
    assert_eq!(
        stop.should_stop("target", "record").await.as_deref(),
        Some("legacy")
    );
    assert_eq!(stub.v_calls.load(Ordering::Relaxed), 0);
    assert_eq!(stub.p_calls.load(Ordering::Relaxed), 0);
    Ok(())
}

#[tokio::test]
async fn service_uses_mount_hooks_without_exact_discovery() -> Result<(), CallError> {
    let host = TestHost::new(LOOP_BUNDLE_ID);
    let ctx = host.context();
    let stub = ScriptedLoop::constant(false);
    let session = SessionId::new();
    let token = CancellationToken::new();
    let mut verify = HookLoopVerifier::new(&ctx, session, stub.clone());
    let mut plan = HookLoopPlanner::new(&ctx, session, stub.clone());
    let mut stop = RuntimeShouldStopHook::new(&ctx, session);
    verify.session_bound = false;
    plan.session_bound = false;
    stop.session_bound = false;

    // Leave a denial queued for the next session-bound consult.
    host.script(directory::DISCOVER, Err(STATUS_PERMISSION_DENIED.into()))?;
    script_hook(&host, json!({"stop":true,"reason":"service"}))?;
    assert_eq!(
        stop.should_stop("target", "record").await.as_deref(),
        Some("service")
    );
    script_hook(
        &host,
        json!({"score":90,"satisfied":true,"evidence_quality":"verified","critical_gaps":[]}),
    )?;
    let last = verify.grade("target", "record", &token).await?;
    assert_eq!(last.score, 90);
    script_hook(&host, json!({"directive":"service"}))?;
    let step = plan.plan_next("target", &[], &last, "", &token).await?;
    assert_eq!(step.directive, "service");

    verify.session_bound = true;
    assert_eq!(
        verify
            .grade("target", "record", &token)
            .await
            .unwrap_err()
            .code,
        STATUS_PERMISSION_DENIED
    );
    assert_eq!(stub.v_calls.load(Ordering::Relaxed), 0);
    assert_eq!(stub.p_calls.load(Ordering::Relaxed), 0);
    Ok(())
}
