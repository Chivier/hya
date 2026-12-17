//! The engine must finish dispatch after charging the permission grant.
#![allow(clippy::unwrap_used)]
use super::{fixture::engine, roots::SessionWorkspace};
use crate::tool::GrantScope;
use hya_domain::domain::permission::{
    PermissionGrant, PermissionGrantBinding, PermissionGrantScope, PermissionSource,
};
use hya_domain::domain::{AgentName, Event, PermissionRequestId, SessionId};

#[tokio::test]
async fn charged_grant_dispatches_even_if_the_generation_moves_after_the_charge() {
    let (engine, session) = (engine().await, SessionId::new());
    let dir = tempfile::tempdir().unwrap();
    let created = crate::events::project_session(
        session,
        None,
        "hya-main",
        "fake/model",
        dir.path().display().to_string(),
    );
    let granted = Event::PermissionGrantIssued {
        session,
        grant: PermissionGrant {
            id: PermissionRequestId::new().to_string(),
            source: PermissionSource::User,
            scope: PermissionGrantScope::Session,
            pattern: "printf *".into(),
            snapshot_generation: 1,
            budget: Some(1),
            binding: Some(PermissionGrantBinding {
                selector: serde_json::json!({
                    "tool": "Bash", "pattern": "printf *", "effect": "process_exec",
                    "shell_prefix": true, "operation": null, "directory": null,
                }),
                roots: vec![],
                project: None,
            }),
        },
    };
    engine
        .store
        .append_events(session, vec![created, granted])
        .await
        .unwrap();
    let binding = engine.bind_root_runtime(dir.path()).await.unwrap();
    let workspace = SessionWorkspace {
        roots: vec![dir.path().to_path_buf()],
        grant_base: vec![dir.path().to_path_buf()],
        additional_roots: Vec::new(),
        grant_scope: GrantScope::Session(session),
    };
    let mut perm = engine
        .tool_call_permission(
            &binding,
            session,
            &AgentName::new("hya-main"),
            &[],
            &workspace,
            None,
        )
        .await
        .unwrap();
    let grants: Vec<_> = engine
        .list_session_grants(session)
        .await
        .unwrap()
        .into_iter()
        .map(|(id, _)| id)
        .collect();
    assert_eq!(grants.len(), 1);
    // The policy moves on right after the admission check under the grant-owner locks.
    let generation = perm.generation();
    perm.advance_policy_after_first_read();
    let ran = perm
        .dispatch_granted(&engine, None, generation, &grants, None, async { "ran" })
        .await
        .unwrap();
    assert_eq!(ran, Some("ran"));
    assert!(
        engine
            .list_session_grants(session)
            .await
            .unwrap()
            .is_empty()
    );
}
