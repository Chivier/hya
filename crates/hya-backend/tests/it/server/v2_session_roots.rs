//! Public session roots contract over HTTP and gRPC.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::http::StatusCode;
use futures::future::BoxFuture;
use hya_api::v2 as pb;
use hya_backend::core_kernel::CoreError;
use hya_backend::engine::{RuntimeCatalogRefresh, RuntimeRegistry};
use hya_backend::server::router;
use hya_backend::tool::permission::{Action, AskRequest, GrantScope, RememberScope, Resource};
use hya_native_v3_wire::domain::{PermissionRequestId, SessionId};
use serde_json::json;

use super::harness::{
    TextProvider, assert_bad, create_session_id, grpc_channel, ok_del, ok_get, ok_patch, ok_post,
    patch, post, run_prompt, state_of, state_with_provider,
};

struct RejectRoot(PathBuf);

impl RuntimeCatalogRefresh for RejectRoot {
    fn refresh_if_changed<'a>(
        &'a self,
        _: &'a RuntimeRegistry,
    ) -> BoxFuture<'a, Result<bool, CoreError>> {
        Box::pin(async { Ok(false) })
    }

    fn validate_additional_root_trust(&self, root: &Path) -> Result<(), CoreError> {
        if root == self.0 {
            return Err(CoreError::Invalid("blocked by test trust policy".into()));
        }
        Ok(())
    }
}

#[tokio::test]
async fn session_roots_http_and_grpc_preserve_reject_and_clear() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().canonicalize().unwrap();
    let workdir = dir.join("workdir");
    let root = dir.join("root");
    let blocked = dir.join("blocked");
    for path in [&workdir, &root, &blocked] {
        std::fs::create_dir(path).unwrap();
    }
    let (base, store) = super::harness::engine_and_store(TextProvider).await;
    let engine = Arc::new(
        (*base)
            .clone()
            .with_catalog_refresh(Arc::new(RejectRoot(blocked.clone()))),
    );
    let state = state_of(store.clone(), Arc::clone(&engine), &workdir).build();
    let app = router(state.clone());
    let mut grpc = pb::session_client::SessionClient::new(grpc_channel(state).await);

    let projects_before = ok_get(&app, "/v2/projects").await;
    assert_bad(
        post(
            &app,
            "/v2/sessions",
            json!({"workdir": workdir, "additionalRoots": ["relative"]}),
        )
        .await,
    );
    let (status, error) = post(
        &app,
        "/v2/sessions",
        json!({"workdir": workdir, "additionalRoots": [blocked]}),
    )
    .await;
    assert!(status.is_client_error(), "{status} {error}");
    assert_eq!(error["error"]["code"], "project_untrusted");
    let empty = grpc
        .list_sessions(pb::ListSessionsRequest::default())
        .await
        .unwrap()
        .into_inner();
    assert!(empty.sessions.is_empty());
    assert_eq!(ok_get(&app, "/v2/projects").await, projects_before);

    let created = ok_post(
        &app,
        "/v2/sessions",
        json!({"workdir": workdir, "additionalRoots": [root, root]}),
    )
    .await;
    let sid = created["session"]["id"].as_str().unwrap().to_owned();
    assert_eq!(created["session"]["additionalRoots"], json!([root]));
    let uri = format!("/v2/sessions/{sid}");
    let unchanged = grpc
        .update_session(pb::UpdateSessionRequest {
            session: sid.clone(),
            title: Some("kept".into()),
            ..Default::default()
        })
        .await
        .unwrap()
        .into_inner();
    assert_eq!(unchanged.additional_roots, [root.to_str().unwrap()]);

    let id = sid.parse().unwrap();
    let before = engine.replay(id).await.unwrap().len();
    assert_bad(
        patch(
            &app,
            &uri,
            json!({"title": "invalid", "additionalRoots": {"roots": ["relative"]}}),
        )
        .await,
    );
    let (status, error) = patch(
        &app,
        &uri,
        json!({"title": "invalid", "additionalRoots": {"roots": [blocked]}}),
    )
    .await;
    assert!(status.is_client_error(), "{status} {error}");
    assert_eq!(error["error"]["code"], "project_untrusted");
    assert_eq!(engine.replay(id).await.unwrap().len(), before);
    assert_eq!(ok_get(&app, &uri).await["title"], "kept");

    let cleared = grpc
        .update_session(pb::UpdateSessionRequest {
            session: sid.clone(),
            additional_roots: Some(pb::AdditionalRoots::default()),
            ..Default::default()
        })
        .await
        .unwrap()
        .into_inner();
    assert!(cleared.additional_roots.is_empty());
    let added = ok_patch(&app, &uri, json!({"additionalRoots": {"roots": [root]}})).await;
    assert_eq!(added["additionalRoots"], json!([root]));
    let (status, listed) = super::harness::get_json(&app, "/v2/sessions").await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    assert_eq!(listed["sessions"][0]["additionalRoots"], json!([root]));
}

#[tokio::test]
async fn always_under_a_session_root_is_a_listed_revocable_session_grant() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().canonicalize().unwrap();
    let (workdir, root) = (dir.join("workdir"), dir.join("root"));
    for path in [&workdir, &root] {
        std::fs::create_dir(path).unwrap();
    }
    let (ask_tx, ask_rx) = tokio::sync::mpsc::unbounded_channel();
    let state = state_with_provider(TextProvider)
        .await
        .with_permission_requests(ask_rx)
        .build();
    let app = router(state);
    let session =
        create_session_id(&app, json!({"workdir": workdir, "additionalRoots": [root]})).await;
    run_prompt(&app, &session, "hello").await;

    // The ask a tool makes for an edit under the session root.
    let sid: SessionId = session.parse().unwrap();
    let file = root.join("file").to_str().unwrap().to_owned();
    let (reply, _decision) = tokio::sync::oneshot::channel();
    let id = PermissionRequestId::new();
    ask_tx
        .send(AskRequest {
            expires_after: None,
            id,
            session: Some(sid),
            message_id: None,
            call_id: None,
            action: Action::Edit,
            resource: Resource::Path(file.clone()),
            remember: RememberScope {
                pattern: file.clone(),
                scope: Some(GrantScope::Session(sid)),
                session_root: true,
            },
            reply,
        })
        .unwrap();
    let pending = format!("/v2/interactions?session={session}");
    while !ok_get(&app, &pending).await["interactions"].is_array() {
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    let answered = ok_post(
        &app,
        &format!("/v2/interactions/{id}/respond"),
        json!({"permission": {"allowed": true, "persist": true}}),
    )
    .await;
    assert_eq!(answered["applied"], json!(true));

    assert!(
        ok_get(&app, "/v2/permissions/rules")
            .await
            .get("rules")
            .is_none()
    );
    let grants_uri = format!("/v2/permissions/grants?session={session}");
    let grants = ok_get(&app, &grants_uri).await["grants"].clone();
    assert_eq!(grants.as_array().map(Vec::len), Some(1), "{grants}");
    assert_eq!(
        (&grants[0]["scope"], &grants[0]["pattern"]),
        (&json!("APPROVAL_SCOPE_SESSION"), &json!(file))
    );
    let grant = grants[0]["id"].as_str().unwrap();
    let revoked = ok_del(
        &app,
        &format!("/v2/permissions/grants/{grant}?session={session}"),
    )
    .await;
    assert_eq!(revoked["revoked"], json!(true));
    assert!(ok_get(&app, &grants_uri).await.get("grants").is_none());
}

#[tokio::test]
async fn fork_copies_only_the_roots_that_still_validate() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().canonicalize().unwrap();
    let [workdir, kept, gone, swapped, target] =
        ["workdir", "kept", "gone", "swapped", "target"].map(|name| dir.join(name));
    for path in [&workdir, &kept, &gone, &swapped, &target] {
        std::fs::create_dir(path).unwrap();
    }
    let app = router(state_with_provider(TextProvider).await.build());
    let source = create_session_id(
        &app,
        json!({"workdir": workdir, "additionalRoots": [kept, gone, swapped]}),
    )
    .await;
    std::fs::remove_dir(&gone).unwrap();
    std::fs::remove_dir(&swapped).unwrap();
    std::os::unix::fs::symlink(&target, &swapped).unwrap();

    let fork = ok_post(&app, &format!("/v2/sessions/{source}/fork"), json!({})).await;
    assert_eq!(fork["session"]["additionalRoots"], json!([kept]));
    assert_eq!(
        ok_get(&app, &format!("/v2/sessions/{source}")).await["additionalRoots"],
        json!([kept, gone, swapped])
    );
}
