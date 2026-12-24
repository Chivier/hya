#![allow(clippy::unwrap_used)]
use super::*;
use crate::model::{WorkflowIdentity, WorkflowRevision, WorkflowRunId, WorkflowSourceId};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
fn test_root(label: &str) -> PathBuf {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos());
    std::env::temp_dir().join(format!(
        "hya-workflow-bundle-{label}-{}-{nonce}",
        std::process::id()
    ))
}

#[test]
fn markdown_workflow_compiles_and_discovers_from_disk() {
    let root = test_root("discovery");
    let wf_dir = workflow_project_dir(&root);
    std::fs::create_dir_all(&wf_dir).unwrap();
    for name in ["z.hya.md", "a.hya.md", "legacy.yaml", "notes.md"] {
        std::fs::write(wf_dir.join(name), DEMO_WORKFLOW).unwrap();
    }
    let files = discover_workflow_files_in_root(&wf_dir);
    let names: Vec<_> = files
        .iter()
        .filter_map(|p| p.file_name().and_then(|n| n.to_str()))
        .collect();
    assert_eq!(names, ["a.hya.md", "z.hya.md"]);

    let compiled = load_workflow_file(&wf_dir.join("a.hya.md")).unwrap();
    assert_eq!(compiled.definition().name(), "demo");
    assert_eq!(workflow_dirs_for_workdir(&root)[0], wf_dir);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn request_hash_is_deterministic_and_sensitive_to_fingerprint() {
    let wf = WorkflowIdentity {
        source: WorkflowSourceId::new("project:demo.hya.md"),
        name: "demo".into(),
        revision: WorkflowRevision::from_bytes([7; 32]),
    };
    let inputs = BTreeMap::from([("topic".to_string(), "rust".to_string())]);
    let h1 = workflow_request_hash(&wf, "hya-main", &inputs, "fp-a");
    let h2 = workflow_request_hash(&wf, "hya-main", &inputs, "fp-b");
    assert_ne!(h1, h2);
    assert_eq!(h1, workflow_request_hash(&wf, "hya-main", &inputs, "fp-a"));
}

#[test]
fn run_id_from_operation_keeps_its_namespace() {
    let tool_call = hya_bus::ToolCallId::from_uuid(
        uuid::Uuid::parse_str("018f032a-3d2f-7a21-a05c-2e61fc57dced").unwrap(),
    );
    let run = WorkflowRunId::from_operation(hya_bus::OperationId::from_tool_call(tool_call));
    assert_eq!(run.to_string(), "wfrun_aca1b2cc13e959b7a9132634e71a804b");
    assert_eq!(run.to_string().parse::<WorkflowRunId>().unwrap(), run);
}

#[test]
fn own_workflow_sources_match_the_shipped_assets() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let manifest: Value =
        serde_norway::from_str(&std::fs::read_to_string(root.join("bundle.yaml")).unwrap())
            .unwrap();
    let shipped = manifest["assets"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|asset| {
            let path = asset["path"].as_str()?;
            path.starts_with("workflows/").then(|| {
                let id = asset["id"].as_str().unwrap().to_string();
                (id, std::fs::read_to_string(root.join(path)).unwrap())
            })
        })
        .collect::<Vec<_>>();
    let own = crate::OWN_WORKFLOWS
        .iter()
        .map(|(id, source)| ((*id).to_string(), (*source).to_string()))
        .collect::<Vec<_>>();
    assert_eq!(own, shipped);
}

const DEMO_WORKFLOW: &str = r#"---
kind: Workflow
name: demo
description: Two-stage demo workflow.
inputs:
  topic: Topic to process.
nodes:
  plan:
    agent: planner
    directive: "Plan {{input.topic}}"
  execute:
    agent: worker
    directive: "Execute {{input.topic}}"
---
flowchart TD
  plan --> execute
"#;

use crate::api::WorkflowBundleApiHandler;
use crate::events::WorkflowEvent;
use crate::model::{
    WorkflowCommand, WorkflowCommandResult, WorkflowProjection, WorkflowRouteFailureClass,
    WorkflowRunProjection, WorkflowRunStatus, WorkflowStageStatus,
};
use crate::reducer::extension_event_parts;
use crate::service::{WorkflowInvocation, WorkflowService};
use hya_bus::conversion::{decode_body, json as attachment};
use hya_bus::dispatch::{
    bundle::bundle_api::Handler,
    host::{busy_leases, catalog_reader, session_store},
};
use hya_bus::test_host::TestHost;
use hya_bus::wire::{self as w, bundle as b, host as h};
use hya_bus::{CallError, MemberId, OwnerRunId, Packet, SessionId};
use serde_json::json;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

struct WorkflowHarness {
    host: TestHost,
    service: Arc<WorkflowService>,
    session: SessionId,
    root: PathBuf,
}

impl WorkflowHarness {
    fn new(label: &str, source: &str) -> Self {
        let root = test_root(label);
        let dir = workflow_project_dir(&root);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("demo.hya.md"), source).unwrap();
        let host = TestHost::new(WORKFLOW_BUNDLE_ID);
        let session = SessionId::new();
        host.seed(session, Vec::new());
        Self {
            root,
            host,
            session,
            service: Arc::new(WorkflowService::new()),
        }
    }

    fn scope(&self, diagnostics: Vec<String>) -> Result<(), CallError> {
        let root = self.root.as_os_str().as_encoded_bytes().to_vec();
        self.host.script(
            catalog_reader::RESOLVE_SCOPE_CATALOG,
            Ok(Packet::new(h::ResolveScopeCatalogResponse {
                workdir: root.clone(),
                project_roots: vec![root],
                runtime_fingerprint: "test-fingerprint".into(),
                diagnostics,
                ..Default::default()
            })),
        )
    }

    fn snapshot(&self, value: Option<&WorkflowProjection>) -> Result<(), CallError> {
        let mut packet = Packet::<h::ReadProjectionResponse, hya_bus::AttachmentData>::default();
        let mut projection = h::ProjectionView {
            session: Some(h::SessionSummary {
                session: self.session.to_string(),
                agent: Some("hya-main".into()),
                workdir: Some(self.root.as_os_str().as_encoded_bytes().to_vec()),
                ..Default::default()
            }),
            ..Default::default()
        };
        if let Some(value) = value {
            projection.extensions.push(h::ExtensionState {
                bundle: WORKFLOW_BUNDLE_ID.into(),
                value: Some(attachment(&mut packet, value)?),
            });
        }
        packet.message.projection = Some(projection);
        self.host.script(session_store::READ_PROJECTION, Ok(packet))
    }

    fn recovery_sessions(&self, sessions: Vec<String>) -> Result<(), CallError> {
        self.host.script(
            session_store::FIND_SESSIONS_WITH_EXTENSION,
            Ok(Packet::new(h::FindSessionsWithExtensionResponse {
                sessions,
                next_cursor: Vec::new(),
            })),
        )
    }

    fn peer(&self, _method: w::HttpMethod, _path: &str, status: u32, body: Value) {
        script_peer_status(&self.host, status as u16, body).unwrap();
    }

    fn controller_stages(
        &self,
        stages: usize,
        route_failure: bool,
        response_status: &str,
        release_activity: (u16, Value),
    ) {
        let member = SessionId::new();
        let stage_reply = json!({
            "session": member,
            "handle": "main/child",
            "member": MemberId::new(),
            "status": response_status,
            "output_text": "worker evidence",
            "route_outcomes": if route_failure {
                json!([{"step":0,"candidate_index":1,"model":"fake/fallback","reasoning":"medium","failure_class":"server"}])
            } else {
                json!([])
            }
        });
        script_peer_status(&self.host, 200, json!({})).unwrap();
        script_peer_status(&self.host, 200, json!({"id":"activity"})).unwrap();
        for _ in 0..stages {
            for _ in 0..3 {
                script_peer_status(&self.host, 200, stage_reply.clone()).unwrap();
            }
        }
        if response_status != "done" {
            for _ in 0..stages {
                script_peer_status(&self.host, 200, json!({})).unwrap();
            }
        }
        script_peer_status(&self.host, release_activity.0, release_activity.1).unwrap();
    }

    fn controller(&self, route_failure: bool, response_status: &str) {
        self.controller_stages(2, route_failure, response_status, (200, json!({})));
    }

    fn authorize(&self, count: usize) -> Result<(), CallError> {
        for _ in 0..count {
            self.host
                .script(catalog_reader::AUTHORIZE_AGENT_RUN, Ok(Packet::default()))?;
        }
        Ok(())
    }

    fn fixture_scope(&self) -> Result<(), CallError> {
        self.snapshot(None)?;
        self.scope(vec![])?;
        Ok(())
    }

    fn terminal(&self, id: WorkflowRunId, status: WorkflowRunStatus) -> Result<(), CallError> {
        self.snapshot(Some(&WorkflowProjection {
            run: Some(WorkflowRunProjection {
                id,
                status,
                workflow: test_identity(),
                request_hash: "fixture".into(),
                owner: OwnerRunId::new(),
                stages: vec![],
                error: None,
            }),
            ..Default::default()
        }))
    }

    fn events(&self) -> Vec<WorkflowEvent> {
        self.host
            .events(self.session)
            .iter()
            .filter_map(|record| WorkflowEvent::from_event(&record.event))
            .collect()
    }

    async fn run(
        &self,
        id: WorkflowRunId,
        topic: &str,
    ) -> Result<WorkflowCommandResult, WorkflowControlError> {
        self.service
            .execute(
                &self.host.context(),
                self.session,
                WorkflowInvocation::default(),
                WorkflowCommand::Run {
                    name: Some("demo".into()),
                    expected_revision: None,
                    inputs: BTreeMap::from([("topic".into(), topic.into())]),
                    run: Some(id),
                },
                CancellationToken::new(),
            )
            .await
    }

    async fn cli(
        &self,
        command: &str,
        session: Option<SessionId>,
        args: Value,
    ) -> Result<Value, CallError> {
        let mut request = Packet::new(b::HandleRequest {
            api: command.into(),
            session: session.map(|id| id.to_string()),
            ..Default::default()
        });
        request.message.body = Some(attachment(
            &mut request,
            &json!({"cwd":self.root,"args":args}),
        )?);
        let api = WorkflowBundleApiHandler::new(self.service.clone());
        let reply = api.handle(&self.host.context(), request).await?;
        assert_eq!(reply.message.status, 200);
        Ok(decode_body(&reply, &reply.message.body)?.unwrap())
    }
}

impl Drop for WorkflowHarness {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn test_identity() -> WorkflowIdentity {
    WorkflowIdentity {
        source: WorkflowSourceId::new("project:demo.hya.md"),
        name: "demo".into(),
        revision: WorkflowRevision::from_bytes([1; 32]),
    }
}

#[tokio::test]
async fn service_executes_dag_persists_route_outcomes_and_replays_idempotently()
-> Result<(), CallError> {
    let f = WorkflowHarness::new("dag-exec", DEMO_WORKFLOW);
    f.controller(true, "done");
    f.recovery_sessions(vec![])?;
    f.service.start(&f.host.context()).await?;
    let run = WorkflowRunId::new();
    f.fixture_scope()?;
    f.terminal(run, WorkflowRunStatus::Completed)?;
    f.authorize(2)?;
    f.host.script(
        busy_leases::ACQUIRE,
        Ok(Packet::new(h::AcquireResponse { lease: 1 })),
    )?;
    f.host.script(busy_leases::RELEASE, Ok(Packet::default()))?;

    let first = f.run(run, "rust").await.unwrap();
    assert!(
        matches!(first, WorkflowCommandResult::Run { result } if !result.replayed && result.run.status == WorkflowRunStatus::Completed)
    );
    let rows = f.host.events(f.session);
    let stored = historical_run(&rows, run).unwrap();
    assert_eq!(stored.status, WorkflowRunStatus::Completed);
    assert_eq!(stored.stages.len(), 2);
    assert!(
        stored
            .stages
            .iter()
            .all(|stage| stage.status == WorkflowStageStatus::Completed)
    );
    assert_eq!(
        stored.stages[0].route_outcomes[0].failure_class,
        WorkflowRouteFailureClass::Server
    );
    let order: Vec<_> = f
        .events()
        .into_iter()
        .filter_map(|event| match event {
            WorkflowEvent::WorkflowStageStarted { stage, .. } => Some(format!("start {stage}")),
            WorkflowEvent::WorkflowStageFinished { stage, .. } => Some(format!("finish {stage}")),
            _ => None,
        })
        .collect();
    assert_eq!(
        order,
        [
            "start plan",
            "finish plan",
            "start execute",
            "finish execute"
        ]
    );

    f.fixture_scope()?;
    let second = f.run(run, "rust").await.unwrap();
    assert!(
        matches!(second, WorkflowCommandResult::Run { result } if result.replayed && result.run == stored)
    );
    f.fixture_scope()?;
    assert!(matches!(
        f.run(run, "different").await.unwrap_err(),
        WorkflowControlError::OperationConflict { .. }
    ));
    assert_eq!(f.host.events(f.session), rows);
    f.service.stop().await?;
    Ok(())
}

#[tokio::test]
async fn service_recovers_stale_running_workflow_on_restart() -> Result<(), CallError> {
    let f = WorkflowHarness::new("restart", DEMO_WORKFLOW);
    let run = WorkflowRunId::new();
    let stale = OwnerRunId::new();
    let (session, bundle, kind, payload) =
        extension_event_parts(WorkflowEvent::WorkflowRunStarted {
            session: f.session,
            run,
            workflow: test_identity(),
            request_hash: "recorded-hash".into(),
            owner: stale,
            stages: vec![],
        })
        .unwrap();
    crate::rpc::append_workflow(&f.host.context(), session, bundle, kind, payload, None).await?;
    let state = WorkflowProjection {
        run: historical_run(&f.host.events(f.session), run),
        ..Default::default()
    };
    assert_eq!(
        state.run.as_ref().unwrap().status,
        WorkflowRunStatus::Running
    );
    f.recovery_sessions(vec![session.to_string()])?;
    let mut reply = Packet::new(h::ReadExtensionStateResponse::default());
    reply.message.value = Some(attachment(&mut reply, &state)?);
    f.host
        .script(session_store::READ_EXTENSION_STATE, Ok(reply))?;
    f.service.start(&f.host.context()).await?;
    let restored = historical_run(&f.host.events(f.session), run).unwrap();
    assert_eq!(restored.status, WorkflowRunStatus::Interrupted);
    assert_eq!(restored.error.as_deref(), Some("backend startup recovery"));
    f.service.stop().await?;
    Ok(())
}

#[tokio::test]
async fn cli_endpoints_print_what_hya_workflow_printed() -> Result<(), CallError> {
    let f = WorkflowHarness::new("cli", DEMO_WORKFLOW);
    f.scope(vec![])?;
    let list = f.cli("cli_list", None, json!({})).await?;
    assert!(list["stdout"].as_str().unwrap().contains("demo\n"));
    assert!(
        list["stdout"]
            .as_str()
            .unwrap()
            .contains("(Stages: plan, execute)")
    );
    f.scope(vec![])?;
    let list_json = f.cli("cli_list", None, json!({"json":true})).await?;
    assert!(
        matches!(serde_json::from_str::<WorkflowCommandResult>(list_json["stdout"].as_str().unwrap()).unwrap(),
        WorkflowCommandResult::List { workflows } if workflows[0].name == "demo")
    );
    f.scope(vec![])?;
    let info = f.cli("cli_info", None, json!({"name":"demo"})).await?;
    assert!(
        info["stdout"]
            .as_str()
            .unwrap()
            .contains("execute (after plan) <- Agent `worker` [once]")
    );
    f.scope(vec!["test scope warning".into()])?;
    let missing = f.cli("cli_info", None, json!({"name":"missing"})).await?;
    assert_eq!(missing["exit_code"], 1);
    assert!(
        missing["stderr"]
            .as_str()
            .unwrap()
            .starts_with("warning: test scope warning\nError: WORKFLOW_NOT_FOUND")
    );
    let bad_revision = f
        .cli(
            "cli_use",
            Some(f.session),
            json!({"name":"demo","revision":"zz"}),
        )
        .await?;
    assert!(
        bad_revision["stderr"]
            .as_str()
            .unwrap()
            .contains("64 hexadecimal characters")
    );
    let nameless = f
        .cli("cli_run", Some(f.session), json!({"input":["topic=x"]}))
        .await?;
    assert_eq!(
        nameless["stderr"],
        "Error: workflow run requires NAME unless --session identifies an owning Session\n"
    );
    let run = WorkflowRunId::new();
    f.terminal(run, WorkflowRunStatus::Completed)?;
    let state = f.cli("cli_state", Some(f.session), json!({})).await?;
    assert!(
        state["stdout"]
            .as_str()
            .unwrap()
            .contains("latest run: demo (")
    );
    assert_eq!(state["exit_code"], 0);
    Ok(())
}

#[tokio::test]
async fn a_failed_predecessor_skips_its_successor_and_workflow_ends_failed() -> Result<(), CallError>
{
    let f = WorkflowHarness::new("dag-failed", DEMO_WORKFLOW);
    f.controller_stages(1, false, "failed", (200, json!({})));
    f.recovery_sessions(vec![])?;
    f.service.start(&f.host.context()).await?;
    let id = WorkflowRunId::new();
    f.fixture_scope()?;
    f.terminal(id, WorkflowRunStatus::Failed)?;
    f.authorize(2)?;
    f.host.script(
        busy_leases::ACQUIRE,
        Ok(Packet::new(h::AcquireResponse { lease: 1 })),
    )?;
    f.host.script(busy_leases::RELEASE, Ok(Packet::default()))?;
    f.run(id, "blocked").await.unwrap();
    let state = historical_run(&f.host.events(f.session), id).unwrap();
    assert_eq!(state.status, WorkflowRunStatus::Failed);
    assert_eq!(state.stages[0].status, WorkflowStageStatus::Failed);
    assert_eq!(state.stages[1].status, WorkflowStageStatus::Skipped);
    assert!(state.stages[1].members.is_empty());
    f.service.stop().await?;
    Ok(())
}

#[tokio::test]
async fn preflight_refuses_capacity_or_unauthorized_stages_before_durable_admission()
-> Result<(), CallError> {
    use hya_bus::status::STATUS_PERMISSION_DENIED;
    let f = WorkflowHarness::new("dag-preflight", DEMO_WORKFLOW);
    f.recovery_sessions(vec![])?;
    f.service.start(&f.host.context()).await?;
    f.fixture_scope()?;
    f.host.script(
        catalog_reader::AUTHORIZE_AGENT_RUN,
        Err(STATUS_PERMISSION_DENIED.into()),
    )?;
    assert!(f.run(WorkflowRunId::new(), "blocked").await.is_err());
    assert!(f.events().is_empty());
    f.fixture_scope()?;
    f.authorize(2)?;
    f.peer(
        w::HttpMethod::Post,
        "/members/preflight",
        409,
        json!({"error":{"message":"team member capacity exceeded"}}),
    );
    let failure = f.run(WorkflowRunId::new(), "blocked").await.unwrap_err();
    assert!(
        failure.to_string().contains("capacity exceeded"),
        "{failure}"
    );
    assert!(f.events().is_empty());
    f.service.stop().await?;
    Ok(())
}

fn script_peer_status(host: &TestHost, status: u16, response: Value) -> Result<(), CallError> {
    use hya_bus::dispatch::host::capability_directory;
    let payload =
        serde_json::to_vec(&json!({ "status": status, "body": response })).map_err(|err| {
            hya_bundle_native_v3::error(hya_bus::status::STATUS_INTERNAL, err.to_string())
        })?;
    host.script(
        capability_directory::INVOKE,
        Ok(Packet::new(h::InvokeCapabilityResponse {
            served_by: Some(h::CapabilityMatch {
                provider: "hya/multi-agent".into(),
                spec: None,
            }),
            payload,
            prepared_events: Vec::new(),
        })),
    )
}

fn script_peer(host: &TestHost, response: Value) -> Result<(), CallError> {
    script_peer_status(host, 200, response)
}

#[tokio::test]
async fn loop_stage_iterates_until_verifier_accepts() -> Result<(), CallError> {
    let f = WorkflowHarness::new(
        "loop-stage",
        r#"---
kind: Workflow
name: demo
description: Verify a worker before proceeding.
inputs:
  topic: Topic to process.
nodes:
  refine:
    agent: worker
    mode: loop
    directive: "Refine {{input.topic}}"
    verify:
      agent: checker
      until: Answer says READY.
      max_iterations: 3
---
flowchart TD
  refine
"#,
    );
    let worker = MemberId::new();
    let checker1 = MemberId::new();
    let checker2 = MemberId::new();
    let member = |member| json!({"session":SessionId::new(),"handle":"main/child","member":member});
    let output = |text| json!({"status":"done","output_text":text,"route_outcomes":[]});
    for response in [
        json!({}),
        json!({"id":"activity"}),
        member(worker),
        output("draft"),
        member(checker1),
        output(r#"{"met":false,"reason":"missing READY"}"#),
        json!({}),
        output("READY"),
        member(checker2),
        output("I ran `grep -c READY {answer}`.\n{\"met\":true,\"reason\":\"verified READY\"}"),
        json!({}),
        json!({}),
        json!({}),
    ] {
        script_peer(&f.host, response)?;
    }
    f.recovery_sessions(vec![])?;
    f.service.start(&f.host.context()).await?;
    let run = WorkflowRunId::new();
    f.fixture_scope()?;
    f.terminal(run, WorkflowRunStatus::Completed)?;
    f.authorize(2)?;
    f.host.script(
        busy_leases::ACQUIRE,
        Ok(Packet::new(h::AcquireResponse { lease: 1 })),
    )?;
    f.host.script(busy_leases::RELEASE, Ok(Packet::default()))?;
    f.run(run, "answer").await.unwrap();
    let projection = historical_run(&f.host.events(f.session), run).unwrap();
    assert_eq!(projection.status, WorkflowRunStatus::Completed);
    let links: Vec<_> = f
        .events()
        .into_iter()
        .filter_map(|event| match event {
            WorkflowEvent::WorkflowStageMemberLinked {
                member,
                role,
                iteration,
                ..
            } => Some((member, role, iteration)),
            _ => None,
        })
        .collect();
    use crate::model::WorkflowMemberRole::{Verifier, Worker};
    assert_eq!(
        links,
        [
            (worker, Worker, 0),
            (checker1, Verifier, 0),
            (worker, Worker, 1),
            (checker2, Verifier, 1)
        ]
    );
    f.service.stop().await?;
    Ok(())
}

#[tokio::test]
async fn loop_stage_that_is_never_verified_fails() -> Result<(), CallError> {
    let f = WorkflowHarness::new(
        "loop-capped",
        r#"---
kind: Workflow
name: demo
description: Verify a worker before proceeding.
inputs:
  topic: Topic to process.
nodes:
  refine:
    agent: worker
    mode: loop
    directive: "Refine {{input.topic}}"
    verify:
      agent: checker
      until: Answer says READY.
      max_iterations: 2
---
flowchart TD
  refine
"#,
    );
    let worker = MemberId::new();
    let checker1 = MemberId::new();
    let checker2 = MemberId::new();
    let member = |member| json!({"session":SessionId::new(),"handle":"main/child","member":member});
    let output = |text| json!({"status":"done","output_text":text,"route_outcomes":[]});
    for response in [
        json!({}),
        json!({"id":"activity"}),
        member(worker),
        output("draft"),
        member(checker1),
        output(r#"{"met":false,"reason":"missing READY"}"#),
        json!({}),
        output("READY"),
        member(checker2),
        output(r#"Worker said {"met":true}. Still missing READY."#),
        json!({}),
        json!({}),
        json!({}),
    ] {
        script_peer(&f.host, response)?;
    }
    f.recovery_sessions(vec![])?;
    f.service.start(&f.host.context()).await?;
    let run = WorkflowRunId::new();
    f.fixture_scope()?;
    f.terminal(run, WorkflowRunStatus::Failed)?;
    f.authorize(2)?;
    f.host.script(
        busy_leases::ACQUIRE,
        Ok(Packet::new(h::AcquireResponse { lease: 1 })),
    )?;
    f.host.script(busy_leases::RELEASE, Ok(Packet::default()))?;
    // The worker's last answer is still "READY": only the verifier's word counts.
    let _ = f.run(run, "answer").await;
    let projection = historical_run(&f.host.events(f.session), run).unwrap();
    assert_eq!(projection.status, WorkflowRunStatus::Failed);
    let links: Vec<_> = f
        .events()
        .into_iter()
        .filter_map(|event| match event {
            WorkflowEvent::WorkflowStageMemberLinked {
                member,
                role,
                iteration,
                ..
            } => Some((member, role, iteration)),
            _ => None,
        })
        .collect();
    use crate::model::WorkflowMemberRole::{Verifier, Worker};
    assert_eq!(
        links,
        [
            (worker, Worker, 0),
            (checker1, Verifier, 0),
            (worker, Worker, 1),
            (checker2, Verifier, 1)
        ]
    );
    f.service.stop().await?;
    Ok(())
}

#[tokio::test]
async fn root_activity_is_released_before_the_finished_run_is_returned() -> Result<(), CallError> {
    let f = WorkflowHarness::new("activity", DEMO_WORKFLOW);
    f.controller_stages(
        2,
        false,
        "done",
        (
            503,
            json!({"error":{"message":"root activity release failed"}}),
        ),
    );
    f.recovery_sessions(vec![])?;
    f.service.start(&f.host.context()).await?;
    let run = WorkflowRunId::new();
    f.fixture_scope()?;
    f.terminal(run, WorkflowRunStatus::Completed)?;
    f.authorize(2)?;
    f.host.script(
        busy_leases::ACQUIRE,
        Ok(Packet::new(h::AcquireResponse { lease: 1 })),
    )?;
    f.host.script(busy_leases::RELEASE, Ok(Packet::default()))?;
    let error = f.run(run, "answer").await.unwrap_err();
    assert!(
        error.to_string().contains("root activity release failed"),
        "{error}"
    );
    assert_eq!(
        historical_run(&f.host.events(f.session), run)
            .unwrap()
            .status,
        WorkflowRunStatus::Completed
    );
    f.service.stop().await?;
    Ok(())
}

#[tokio::test]
async fn fan_out_starts_both_ancestors_before_admitting_the_join() -> Result<(), CallError> {
    let source = DEMO_WORKFLOW
        .replace(
            "  execute:\n",
            "  review:\n    agent: checker\n    directive: Review.\n  execute:\n",
        )
        .replace(
            "  plan --> execute",
            "  plan --> execute\n  review --> execute",
        );
    let f = WorkflowHarness::new("dag-join", &source);
    f.controller_stages(3, false, "done", (200, json!({})));
    f.recovery_sessions(vec![])?;
    f.service.start(&f.host.context()).await?;
    let run = WorkflowRunId::new();
    f.fixture_scope()?;
    f.terminal(run, WorkflowRunStatus::Completed)?;
    f.authorize(3)?;
    f.host.script(
        busy_leases::ACQUIRE,
        Ok(Packet::new(h::AcquireResponse { lease: 1 })),
    )?;
    f.host.script(busy_leases::RELEASE, Ok(Packet::default()))?;
    f.run(run, "answer").await.unwrap();
    let order: Vec<_> = f
        .events()
        .into_iter()
        .filter_map(|event| match event {
            WorkflowEvent::WorkflowStageStarted { stage, .. } => Some((stage, true)),
            WorkflowEvent::WorkflowStageFinished { stage, .. } => Some((stage, false)),
            _ => None,
        })
        .collect();
    assert_eq!(order[0], ("plan".into(), true));
    assert_eq!(order[1], ("review".into(), true));
    assert!(order[2..4].iter().all(|(_, start)| !start));
    assert_eq!(order[4], ("execute".into(), true));
    assert_eq!(order[5], ("execute".into(), false));
    f.service.stop().await?;
    Ok(())
}

#[tokio::test]
async fn bundle_api_handler_serves_workflows_state_and_commands() -> Result<(), CallError> {
    let f = WorkflowHarness::new("api", DEMO_WORKFLOW);
    let api = WorkflowBundleApiHandler::new(f.service.clone());
    f.scope(vec![])?;
    let reply = api
        .handle(
            &f.host.context(),
            Packet::new(b::HandleRequest {
                api: "list_workflows".into(),
                ..Default::default()
            }),
        )
        .await?;
    let list: Value = decode_body(&reply, &reply.message.body)?.unwrap();
    assert_eq!(list["workflows"][0]["name"], "demo");
    f.snapshot(None)?;
    let reply = api
        .handle(
            &f.host.context(),
            Packet::new(b::HandleRequest {
                api: "get_workflow_state".into(),
                session: Some(f.session.to_string()),
                ..Default::default()
            }),
        )
        .await?;
    let state: Value = decode_body(&reply, &reply.message.body)?.unwrap();
    assert_eq!(state, json!({}));
    let mut request = Packet::new(b::HandleRequest {
        api: "submit_workflow_command".into(),
        session: Some(f.session.to_string()),
        ..Default::default()
    });
    request.message.body = Some(attachment(&mut request, &json!({"state":{}}))?);
    f.snapshot(None)?;
    let reply = api.handle(&f.host.context(), request).await?;
    let result: Value = decode_body(&reply, &reply.message.body)?.unwrap();
    assert_eq!(reply.message.status, 200, "{result}");
    assert_eq!(result, json!({"state":{}}));
    Ok(())
}

#[tokio::test]
async fn tool_without_a_started_service_reports_no_session() -> Result<(), CallError> {
    use hya_bus::tools::{Tool, ToolRequest};
    let host = TestHost::new(WORKFLOW_BUNDLE_ID);
    let tool = WorkflowTool::new(Arc::new(WorkflowService::new()));
    let mut packet = Packet::new(w::Empty {});
    let args = attachment(&mut packet, &json!({"action":"list"}))?;
    let request = ToolRequest {
        message: b::ToolBatchItem {
            call: Some(w::ToolInvocation {
                arguments: Some(args),
                ..Default::default()
            }),
            ..Default::default()
        },
        attachments: &packet.attachments,
    };
    let error = tool
        .execute(&host.context(), 1, request)
        .await
        .err()
        .unwrap();
    assert_eq!(error.code, hya_bus::status::STATUS_INTERNAL);
    assert_eq!(error.message, "workflow tool requires a session");
    Ok(())
}

#[test]
fn workflow_user_dir_honors_hya_config_home_and_xdg_config_home() {
    use crate::catalog::workflow_user_dir_from;
    use std::ffi::OsStr;
    assert_eq!(
        workflow_user_dir_from(
            Some(OsStr::new("/hya")),
            Some(OsStr::new("/xdg")),
            Some(PathBuf::from("/home/user"))
        ),
        Some(PathBuf::from("/hya/workflows"))
    );
    assert_eq!(
        workflow_user_dir_from(
            None,
            Some(OsStr::new("/xdg")),
            Some(PathBuf::from("/home/user"))
        ),
        Some(PathBuf::from("/xdg/hya/workflows"))
    );
    assert_eq!(
        workflow_user_dir_from(None, None, Some(PathBuf::from("/home/user"))),
        Some(PathBuf::from("/home/user/.config/hya/workflows"))
    );
}

#[test]
fn workflow_service_caches_compiled_catalog_until_sources_change() {
    let f = WorkflowHarness::new("cache", DEMO_WORKFLOW);
    let roots = WorkflowCatalogRoots::for_scope(Some(&f.root), std::slice::from_ref(&f.root));
    let first = f.service.cached_catalog(roots.clone(), &[]);
    assert!(Arc::ptr_eq(
        &first,
        &f.service.cached_catalog(roots.clone(), &[])
    ));
    let source =
        DEMO_WORKFLOW.replace("Execute {{input.topic}}", "Execute the new {{input.topic}}");
    std::fs::write(workflow_project_dir(&f.root).join("demo.hya.md"), source).unwrap();
    let changed = f.service.cached_catalog(roots, &[]);
    assert!(!Arc::ptr_eq(&first, &changed));
    let revision = |catalog: &WorkflowCatalog| catalog.resolve("demo").unwrap().identity().revision;
    assert_ne!(revision(&first), revision(&changed));
}

#[tokio::test]
async fn cli_list_and_info_read_project_roots_from_a_subdirectory_and_print_diagnostics()
-> Result<(), CallError> {
    let f = WorkflowHarness::new("multi-root", DEMO_WORKFLOW);
    let nested = f.root.join("src");
    std::fs::create_dir_all(&nested).unwrap();
    let api = WorkflowBundleApiHandler::new(f.service.clone());
    for (op, args) in [
        ("cli_list", json!({})),
        ("cli_info", json!({"name":"demo"})),
    ] {
        f.host.script(
            catalog_reader::RESOLVE_SCOPE_CATALOG,
            Ok(Packet::new(h::ResolveScopeCatalogResponse {
                workdir: nested.as_os_str().as_encoded_bytes().to_vec(),
                project_roots: vec![f.root.as_os_str().as_encoded_bytes().to_vec()],
                runtime_fingerprint: "test-fingerprint".into(),
                diagnostics: vec!["a declined project bundle".into()],
                ..Default::default()
            })),
        )?;
        let mut request = Packet::new(b::HandleRequest {
            api: op.into(),
            ..Default::default()
        });
        request.message.body = Some(attachment(
            &mut request,
            &json!({"cwd":nested,"args":args}),
        )?);
        let reply = api.handle(&f.host.context(), request).await?;
        let body: Value = decode_body(&reply, &reply.message.body)?.unwrap();
        assert_eq!(body["exit_code"], 0, "{body}");
        assert!(body["stdout"].as_str().unwrap().starts_with("demo"));
        assert_eq!(body["stderr"], "warning: a declined project bundle\n");
    }
    Ok(())
}

#[tokio::test]
async fn recovery_does_not_interrupt_work_owned_by_the_current_runtime() -> Result<(), CallError> {
    let f = WorkflowHarness::new("current-owner", DEMO_WORKFLOW);
    let context = f.host.context();
    let current_owner = crate::rpc::owner(&context).await?.unwrap();
    let id = WorkflowRunId::new();
    let (session, bundle, kind, payload) =
        extension_event_parts(WorkflowEvent::WorkflowRunStarted {
            session: f.session,
            run: id,
            workflow: test_identity(),
            request_hash: "active".into(),
            owner: current_owner,
            stages: vec![],
        })
        .unwrap();
    crate::rpc::append_workflow(&context, session, bundle, kind, payload, None).await?;
    let state = WorkflowProjection {
        run: historical_run(&f.host.events(f.session), id),
        ..Default::default()
    };
    f.recovery_sessions(vec![session.to_string()])?;
    let mut reply = Packet::new(h::ReadExtensionStateResponse::default());
    reply.message.value = Some(attachment(&mut reply, &state)?);
    f.host
        .script(session_store::READ_EXTENSION_STATE, Ok(reply))?;
    f.service.start(&context).await?;
    assert_eq!(f.events().len(), 1);
    assert_eq!(
        historical_run(&f.host.events(f.session), id)
            .unwrap()
            .status,
        WorkflowRunStatus::Running
    );
    f.service.stop().await?;
    Ok(())
}
