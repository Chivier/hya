#![allow(clippy::unwrap_used)]
use super::*;
use async_trait::async_trait;
use hya_bundle_iteration_driver::DriverRunOutcome;
use hya_bus::{
    CallError,
    status::{STATUS_CANCELLED, STATUS_UNAVAILABLE},
};
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio_util::sync::CancellationToken;

struct WrapFailureExecutor {
    calls: AtomicUsize,
    cancel_on_wrap: bool,
}

#[async_trait]
impl IterationExecutor for WrapFailureExecutor {
    async fn run_iteration(
        &self,
        _directive: &str,
        _cancel: &CancellationToken,
    ) -> Result<String, CallError> {
        let n = self.calls.fetch_add(1, Ordering::Relaxed);
        if n == 0 {
            Ok("first round".to_string())
        } else if self.cancel_on_wrap {
            Err(STATUS_CANCELLED.into())
        } else {
            Err(STATUS_UNAVAILABLE.into())
        }
    }
}

struct AlwaysContinueGate;

#[async_trait]
impl IterationGate for AlwaysContinueGate {
    async fn judge(
        &self,
        _transcript: &str,
        _cancel: &CancellationToken,
    ) -> Result<GateOutcome, CallError> {
        Ok(GateOutcome::Continue {
            directive: "keep going".into(),
        })
    }
}

#[test]
fn goal_contract_validation_accepts_freeform_and_validates_structured_sections() {
    assert!(validate_goal_condition("make the tests pass").is_ok());
    assert!(
        validate_goal_condition("## Objective\nShip it.\n## Boundaries\nrepo only.\n").is_err()
    );
    assert!(
            validate_goal_condition(
                "## Objective\nShip it.\n## Success criteria\nall green.\n## Verification\nrun the suite somehow.\n## Boundaries\nrepo only.\n## Stop conditions\ntwo failures.\n"
            )
            .is_err()
        );
    assert!(
            validate_goal_condition(
                "## Objective\nShip it.\n## Success criteria\nall green.\n## Verification\n`cargo test`\n## Boundaries\nrepo only.\n## Stop conditions\ntwo failures.\n"
            )
            .is_ok()
        );
}

#[tokio::test]
async fn wrap_up_failure_propagates_error_and_preserves_cancellation() {
    let caps = SafetyCaps {
        max_iterations: 1,
        ..SafetyCaps::default()
    };
    let err_res = IterationDriver::new(caps)
        .run(
            &WrapFailureExecutor {
                calls: AtomicUsize::new(0),
                cancel_on_wrap: false,
            },
            &AlwaysContinueGate,
            "work".into(),
            CancellationToken::new(),
        )
        .await;
    assert!(
        matches!(err_res, Err(ref err) if err.code == STATUS_UNAVAILABLE),
        "{err_res:?}"
    );

    let cancel_res = IterationDriver::new(caps)
        .run(
            &WrapFailureExecutor {
                calls: AtomicUsize::new(0),
                cancel_on_wrap: true,
            },
            &AlwaysContinueGate,
            "work".into(),
            CancellationToken::new(),
        )
        .await;
    assert_eq!(cancel_res.unwrap(), DriverRunOutcome::Cancelled);
}

#[tokio::test]
async fn goal_driver_runs_the_host_turn_then_judges_the_transcript() -> Result<(), CallError> {
    use hya_bus::conversion::json as attach_json;
    use hya_bus::dispatch::{
        bundle::driver::Handler,
        host::{model_caller, session_store, turn_runner},
    };
    use hya_bus::test_host::TestHost;
    use hya_bus::wire::{self as w, bundle as b, host as h};
    use hya_bus::{Packet, SessionId};

    let host = TestHost::new(BUNDLE_ID);
    // `prepare` probes `hya.hook/hya/goal:evaluate` via `CapabilityDirectory::Discover`,
    // and `via_bus::evaluate` probes the `hya.goal/evaluate` contract.
    host.script(
        capability_directory::DISCOVER,
        Err(hya_bus::status::STATUS_NOT_FOUND.into()),
    )?;
    #[cfg(hya_bus)]
    host.script(
        capability_directory::DISCOVER,
        Err(hya_bus::status::STATUS_NOT_FOUND.into()),
    )?;
    let session = SessionId::new().to_string();
    host.script(
        turn_runner::RUN_TURN,
        Ok(Packet::new(h::TurnOutcome {
            session: session.clone(),
            output_text: "done".into(),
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
                            content: Some(w::message_part::Content::Text("done".into())),
                            ..Default::default()
                        }],
                        ..Default::default()
                    }),
                    ..Default::default()
                }],
                ..Default::default()
            }),
        })),
    )?;
    host.script(
        model_caller::COMPLETE,
        Ok(Packet::new(h::CompleteResponse {
            text: r#"{"met":true,"reason":"verified"}"#.into(),
            ..Default::default()
        })),
    )?;
    let mut request = Packet::new(b::RunRequest {
        session,
        ..Default::default()
    });
    request.message.args = Some(attach_json(
        &mut request,
        &serde_json::json!({"prompt":"test"}),
    )?);
    let reply = NativeGoalDriver::default()
        .run(&host.context(), request)
        .await?;
    assert!(
        reply
            .message
            .stdout
            .contains(r#"Achieved { iterations: 1, reason: "verified" }"#)
    );
    Ok(())
}

use hya_bus::dispatch::host::{capability_directory, model_caller, session_store, turn_runner};
use hya_bus::test_host::TestHost;
use hya_bus::wire::{self as w, host as h};
use hya_bus::{Packet, SessionId};
use serde_json::json;
use std::sync::Arc;

fn worker_round(host: &TestHost, session: SessionId, text: &str) -> Result<(), CallError> {
    host.script(
        turn_runner::RUN_TURN,
        Ok(Packet::new(h::TurnOutcome {
            session: session.to_string(),
            output_text: text.into(),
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
                            content: Some(w::message_part::Content::Text(text.into())),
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

fn model_reply(host: &TestHost, text: &str) -> Result<(), CallError> {
    host.script(
        model_caller::COMPLETE,
        Ok(Packet::new(h::CompleteResponse {
            text: text.into(),
            ..Default::default()
        })),
    )
}

fn script_hook_reply(host: &TestHost, output: serde_json::Value) -> Result<(), CallError> {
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
async fn plugin_evaluator_hook_outranks_model_and_falls_back_on_malformed_or_error()
-> Result<(), CallError> {
    let host = TestHost::new(BUNDLE_ID);
    script_hook_reply(&host, json!({"met": true, "reason": "hook evidence"}))?;
    model_reply(&host, r#"{"met":true,"reason":"model evidence"}"#)?;
    let context = host.context();
    let evaluator = PluginGoalEvaluator::new(&context, None)
        .with_fallback(Arc::new(ModelGoalEvaluator::new(&context, None)));
    let cancel = CancellationToken::new();
    assert_eq!(
        evaluator
            .evaluate("goal", "evidence", &cancel)
            .await?
            .reason,
        "hook evidence"
    );

    script_hook_reply(&host, json!({"met":"not a boolean"}))?;
    assert_eq!(
        evaluator
            .evaluate("goal", "evidence", &cancel)
            .await?
            .reason,
        "model evidence"
    );

    host.script(capability_directory::INVOKE, Err(STATUS_UNAVAILABLE.into()))?;
    model_reply(&host, r#"{"met":false,"reason":"no evidence"}"#)?;
    assert_eq!(
        evaluator.evaluate("goal", "evidence", &cancel).await?,
        Verdict {
            met: false,
            reason: "no evidence".into()
        }
    );
    Ok(())
}

#[tokio::test]
async fn plugin_errors_without_a_fallback_are_not_success_and_cancellation_propagates()
-> Result<(), CallError> {
    let host = TestHost::new(BUNDLE_ID);
    host.script(capability_directory::INVOKE, Err(STATUS_UNAVAILABLE.into()))?;
    host.script(capability_directory::INVOKE, Err(STATUS_CANCELLED.into()))?;
    let context = host.context();
    let evaluator = PluginGoalEvaluator::new(&context, None);
    let cancel = CancellationToken::new();
    assert_eq!(
        evaluator.evaluate("goal", "", &cancel).await?,
        Verdict {
            met: false,
            reason: PLUGIN_HOOK_ERROR_REASON.into()
        }
    );
    assert_eq!(
        evaluator
            .evaluate("goal", "", &cancel)
            .await
            .unwrap_err()
            .code,
        STATUS_CANCELLED
    );
    Ok(())
}

#[tokio::test]
async fn stall_guard_pre_cancel_and_zero_iteration_cap() -> Result<(), CallError> {
    let host = TestHost::new(BUNDLE_ID);
    let session = SessionId::new();
    worker_round(&host, session, "same output")?;
    worker_round(&host, session, "same output")?;
    worker_round(&host, session, "same output")?;
    model_reply(&host, r#"{"met":false,"reason":"again"}"#)?;
    model_reply(&host, r#"{"met":false,"reason":"still again"}"#)?;
    let context = host.context();
    let evaluator = || Arc::new(ModelGoalEvaluator::new(&context, None));
    let caps = SafetyCaps {
        max_iterations: 6,
        ..SafetyCaps::default()
    };
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    assert_eq!(
        run_goal(
            &context,
            session,
            None,
            None,
            "goal".into(),
            evaluator(),
            caps,
            cancelled
        )
        .await?,
        DriverRunOutcome::Cancelled
    );
    assert!(matches!(
        run_goal(
            &context,
            session,
            None,
            None,
            "goal".into(),
            evaluator(),
            SafetyCaps {
                max_iterations: 0,
                ..caps
            },
            CancellationToken::new()
        )
        .await?,
        DriverRunOutcome::Capped { iterations: 0, .. }
    ));
    assert_eq!(
        run_goal(
            &context,
            session,
            None,
            None,
            "goal".into(),
            evaluator(),
            caps,
            CancellationToken::new()
        )
        .await?,
        DriverRunOutcome::Stalled { iterations: 3 }
    );
    Ok(())
}

#[tokio::test]
async fn empty_and_truncated_model_verdicts_never_report_achieved() -> Result<(), CallError> {
    let host = TestHost::new(BUNDLE_ID);
    let context = host.context();
    let evaluator = ModelGoalEvaluator::new(&context, None);
    let cancel = CancellationToken::new();
    for reply in [
        "",
        " \n",
        "{\"met\":true",
        "{\"met\":true,\"reason\":\"trunc",
    ] {
        model_reply(&host, reply)?;
        assert_eq!(
            evaluator.evaluate("goal", "evidence", &cancel).await?,
            Verdict {
                met: false,
                reason: MALFORMED_VERDICT_REASON.into()
            },
            "{reply:?}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn malformed_model_output_consumes_budget_and_wraps_up() -> Result<(), CallError> {
    let host = TestHost::new(BUNDLE_ID);
    let session = SessionId::new();
    worker_round(&host, session, "partial work")?;
    worker_round(&host, session, "wrap-up")?;
    model_reply(&host, "I cannot judge this")?;
    let context = host.context();
    let evaluator = Arc::new(ModelGoalEvaluator::new(&context, None));
    let result = run_goal(
        &context,
        session,
        None,
        None,
        "goal".into(),
        evaluator,
        SafetyCaps {
            max_iterations: 1,
            ..SafetyCaps::default()
        },
        CancellationToken::new(),
    )
    .await?;
    assert!(
        matches!(
            result,
            DriverRunOutcome::BudgetLimited { iterations: 1, .. }
        ),
        "{result:?}"
    );
    Ok(())
}

#[test]
fn cli_evaluator_model_override_outranks_bundle_config() {
    assert_eq!(
        resolve_evaluator_model(
            Some("cli/model"),
            Some("config/model"),
            Some("worker/model")
        ),
        Some("cli/model")
    );
    assert_eq!(
        resolve_evaluator_model(Some(" "), Some(" config/model "), Some("worker/model")),
        Some("config/model")
    );
    assert_eq!(
        resolve_evaluator_model(None, None, Some("worker/model")),
        Some("worker/model")
    );
}

#[tokio::test]
async fn goal_service_tracks_start_stop_and_health() -> Result<(), CallError> {
    use hya_bus::dispatch::bundle::service::Handler;
    use hya_bus::wire::bundle as b;
    let host = TestHost::new(BUNDLE_ID);
    let service = GoalDriverService::new();
    let context = host.context();
    assert!(
        !service
            .health(&context, Packet::default())
            .await?
            .message
            .healthy
    );
    service.start(&context, Packet::default()).await?;
    assert!(
        service
            .health(&context, Packet::default())
            .await?
            .message
            .healthy
    );
    service
        .stop(&context, Packet::new(b::StopRequest::default()))
        .await?;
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
async fn goal_prefers_the_prepared_evaluator_skill_without_its_frontmatter() -> Result<(), CallError>
{
    use hya_bus::dispatch::host::catalog_reader;
    let host = TestHost::new(BUNDLE_ID);
    let mut reply = Packet::new(h::GetBundleResponse::default());
    let manifest = hya_bus::conversion::json(
        &mut reply,
        &json!({
            "format_version":5, "identity":{"id":"hya/goal","version":"0.2.0","publisher":"hya"},
            "digest":"fixture",
            "agents":[], "tools":[], "mcp":[], "hooks":[], "extensions":[], "schemas":[], "apis":[],
            "permission_modes":[],
            "skills":[{"local_id":"evaluator-prompt","stable_id":"bundle:hya/goal/skill/evaluator-prompt",
                 "source_path":"skills/evaluator-prompt/SKILL.md","digest":"fixture", "aliases":[],
                 "content":"---\nname: evaluator-prompt\n---\nUse verified evidence only.\n"}],
        }),
    )?;
    reply.message.bundle = Some(h::BundleDescriptor {
        id: BUNDLE_ID.into(),
        manifest: Some(manifest),
        ..Default::default()
    });
    host.script(catalog_reader::GET_BUNDLE, Ok(reply))?;
    let context = host.context();
    assert_eq!(
        super::driver::resolve_evaluator_system_prompt(&context).await,
        "Use verified evidence only."
    );
    assert_eq!(
        super::driver::resolve_evaluator_system_prompt(&context).await,
        DEFAULT_EVALUATOR_SYSTEM_PROMPT
    );
    Ok(())
}

#[cfg(hya_bus)]
mod bus;
mod review;
