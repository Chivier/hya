#![allow(clippy::unwrap_used)]

use hya_bus::SessionId;
use hya_bus::conversion::{decode_body, json as attach_json};
use hya_bus::dispatch::host::{catalog_reader, session_store, turn_runner};
use hya_bus::status::{STATUS_CANCELLED, STATUS_PERMISSION_DENIED};
use hya_bus::test_host::TestHost;
use hya_bus::wire::host as h;
use serde_json::{Value, json};

use super::*;
use bundle_api::Handler as _;
use hook::Handler as _;
use post_write::Handler as _;
use service_rpc::Handler as _;

#[tokio::test]
async fn service_loads_configuration_normalizes_and_reports_health() -> Result<(), CallError> {
    let host = TestHost::new(service::BUNDLE_ID);
    let context = host.context();
    let bundle = CodingExtras::new();
    assert!(
        !bundle
            .health(&context, Packet::default())
            .await?
            .message
            .healthy
    );
    let mut config = Packet::<h::BundleConfigResponse, AttachmentData>::default();
    config.message.config = Some(attach_json(
        &mut config,
        &json!({
            "formatter": {
                "testfmt": {"extensions": [".txt"], "command": [
                    "sh", "-c", "printf 'formatted\\n' > \"$1\"", "formatter", "$FILE"
                ]}
            },
            "lsp": false,
        }),
    )?);
    host.script(catalog_reader::BUNDLE_CONFIG, Ok(config))?;
    bundle.start(&context, Packet::default()).await?;
    let health = bundle.health(&context, Packet::default()).await?;
    assert!(health.message.healthy);
    assert_eq!(
        decode_body::<_, Value>(&health, &health.message.details)?.unwrap()["formatter_configured"],
        true
    );
    let root = tempfile::tempdir().unwrap();
    let file = root.path().join("note.txt");
    std::fs::write(&file, b"\xEF\xBB\xBFraw\n").unwrap();
    let request = || {
        Packet::new(b::NormalizeRequest {
            reservation_token: 1,
            workdir: root.path().as_os_str().as_encoded_bytes().to_vec(),
            path: file.as_os_str().as_encoded_bytes().to_vec(),
            ..Default::default()
        })
    };
    assert!(
        bundle
            .normalize(&context, request())
            .await?
            .message
            .modified
    );
    assert_eq!(std::fs::read(&file).unwrap(), b"\xEF\xBB\xBFformatted\n");
    context.cancellation().cancel();
    assert_eq!(
        bundle
            .normalize(&context, request())
            .await
            .unwrap_err()
            .code,
        STATUS_CANCELLED
    );
    bundle.stop(&context, Packet::default()).await?;
    assert!(
        !bundle
            .health(&context, Packet::default())
            .await?
            .message
            .healthy
    );
    Ok(())
}

#[tokio::test]
async fn visibility_hook_hides_ask_user_only_without_interaction() -> Result<(), CallError> {
    let host = TestHost::new(service::BUNDLE_ID);
    let bundle = CodingExtras::new();
    for interactive in [false, true] {
        let response = bundle
            .intercept(
                &host.context(),
                Packet::new(b::InterceptRequest {
                    input: Some(b::intercept_request::Input::Visibility(
                        b::ToolVisibilityInput {
                            interactive,
                            candidate_tools: vec!["read".into(), "ask_user".into()],
                            ..Default::default()
                        },
                    )),
                    ..Default::default()
                }),
            )
            .await?;
        assert_eq!(
            matches!(response.message.outcome,
            Some(b::intercept_response::Outcome::Visibility(outcome))
                if outcome.tools == ["ask_user"] && outcome.decision == b::VisibilityDecision::Hide as i32),
            !interactive
        );
    }

    // Once configured with `lsp: false`, `lsp` is hidden, and `project_activity`
    // is shown only on interactive sessions attached to a Project.
    bundle.state.configure_from_value(&json!({"lsp": false}))?;
    let headless = bundle
        .intercept(
            &host.context(),
            Packet::new(b::InterceptRequest {
                session: Some("s1".into()),
                input: Some(b::intercept_request::Input::Visibility(
                    b::ToolVisibilityInput {
                        interactive: false,
                        candidate_tools: vec![
                            "read".into(),
                            "ask_user".into(),
                            "lsp".into(),
                            "project_activity".into(),
                        ],
                        ..Default::default()
                    },
                )),
                ..Default::default()
            }),
        )
        .await?;
    assert!(matches!(
        headless.message.outcome,
        Some(b::intercept_response::Outcome::Visibility(outcome))
            if outcome.tools == ["ask_user", "lsp", "project_activity"]
    ));

    for (project, expected) in [
        (None, vec!["lsp", "project_activity"]),
        (Some("p1".into()), vec!["lsp"]),
    ] {
        host.script(
            session_store::SESSION_METADATA,
            Ok(Packet::new(h::SessionMetadataResponse {
                metadata: Some(h::SessionSummary {
                    project,
                    ..Default::default()
                }),
            })),
        )?;
        let resp = bundle
            .intercept(
                &host.context(),
                Packet::new(b::InterceptRequest {
                    session: Some("s1".into()),
                    input: Some(b::intercept_request::Input::Visibility(
                        b::ToolVisibilityInput {
                            interactive: true,
                            candidate_tools: vec![
                                "read".into(),
                                "lsp".into(),
                                "project_activity".into(),
                            ],
                            ..Default::default()
                        },
                    )),
                    ..Default::default()
                }),
            )
            .await?;
        assert!(matches!(
            resp.message.outcome,
            Some(b::intercept_response::Outcome::Visibility(outcome))
                if outcome.tools == expected
        ));
    }
    Ok(())
}

#[tokio::test]
async fn lsp_symbols_respects_workspace_and_host_permission() -> Result<(), CallError> {
    let root = tempfile::tempdir().unwrap();
    let host = TestHost::new(service::BUNDLE_ID);
    let bundle = CodingExtras::new();
    let request = |path: &std::path::Path| {
        Packet::new(b::HandleRequest {
            api: "search_symbols".into(),
            query: [("directory".into(), path.display().to_string())].into(),
            ..Default::default()
        })
    };
    for _ in 0..3 {
        host.script(
            session_store::ALLOWED_WORKSPACE_ROOTS,
            Ok(Packet::new(h::AllowedWorkspaceRootsResponse {
                roots: vec![root.path().as_os_str().as_encoded_bytes().to_vec()],
            })),
        )?;
    }
    let reply = bundle
        .handle(&host.context(), request(std::path::Path::new("/")))
        .await?;
    assert_eq!(reply.message.status, 403);
    host.script(
        catalog_reader::AUTHORIZE_PERMISSION,
        Err(STATUS_PERMISSION_DENIED.into()),
    )?;
    let reply = bundle.handle(&host.context(), request(root.path())).await?;
    assert_eq!(reply.message.status, 403);
    host.script(catalog_reader::AUTHORIZE_PERMISSION, Ok(Packet::default()))?;
    let reply = bundle.handle(&host.context(), request(root.path())).await?;
    assert_eq!(reply.message.status, 200);
    let body: Option<Value> = decode_body(&reply, &reply.message.body)?;
    assert_eq!(body, Some(json!({"symbols": []})));
    Ok(())
}

#[tokio::test]
async fn project_activity_reads_paged_changes_and_memoizes_lineage() -> Result<(), CallError> {
    let [root, caller, child, sibling] = std::array::from_fn(|_| SessionId::new().to_string());
    let project = hya_bus::ProjectId::new().to_string();
    let host = TestHost::new(service::BUNDLE_ID);
    for (session, parent) in [
        (&caller, Some(&root)),
        (&child, Some(&caller)),
        (&root, None),
        (&sibling, Some(&root)),
    ] {
        host.script(
            session_store::SESSION_METADATA,
            Ok(Packet::new(h::SessionMetadataResponse {
                metadata: Some(h::SessionSummary {
                    session: session.clone(),
                    parent: parent.cloned(),
                    project: Some(project.clone()),
                    ..Default::default()
                }),
            })),
        )?;
    }
    host.script(
        session_store::PROJECT_CHANGES,
        Ok(Packet::new(h::ProjectChangesResponse {
            sessions: vec![h::ProjectSessionChange {
                session: child.clone(),
                updated_millis: 20,
            }],
            files: vec![h::ProjectFileChange {
                path: b"/work/a.txt".to_vec(),
                session: child.clone(),
                changed_millis: 19,
                created: true,
            }],
            next_cursor: b"page-two".to_vec(),
        })),
    )?;
    host.script(
        session_store::PROJECT_CHANGES,
        Ok(Packet::new(h::ProjectChangesResponse {
            sessions: vec![h::ProjectSessionChange {
                session: sibling,
                updated_millis: 18,
            }],
            ..Default::default()
        })),
    )?;
    for state in [h::TurnState::Running, h::TurnState::Idle] {
        host.script(
            turn_runner::TURN_STATUS,
            Ok(Packet::new(h::TurnStatusResponse {
                state: state as i32,
                diagnostic: None,
                turn_id: None,
            })),
        )?;
    }
    let context = host.context();
    let ctx = ToolContext::new(
        &context,
        &b::ToolBatchItem {
            context: Some(b::ToolCallContext {
                session: caller,
                ..Default::default()
            }),
            ..Default::default()
        },
    )?;
    let result = project_activity::ProjectActivityTool
        .execute(&ctx, json!({}))
        .await
        .map_err(tool_error)?;
    assert_eq!(result["sessions"][0]["relation"], "child");
    assert_eq!(result["sessions"][0]["status"], "busy");
    assert_eq!(result["sessions"][1]["relation"], "sibling");
    assert_eq!(result["sessions"][1]["lineage_root"], root);
    assert_eq!(result["files"][0]["change_kind"], "created");
    Ok(())
}
