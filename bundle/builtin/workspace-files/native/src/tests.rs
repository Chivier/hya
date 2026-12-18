#![allow(clippy::unwrap_used)]

use hya_bus::dispatch::host::catalog_reader;
use hya_bus::test_host::TestHost;
use hya_bus::wire::host as h;

use super::*;
use bundle_api::Handler as _;
use hook::Handler as _;

pub(super) struct ApiTest {
    host: TestHost,
    roots: Vec<Vec<u8>>,
}

pub(super) struct Reply {
    pub status: u32,
    pub body: Value,
}

impl ApiTest {
    pub(super) fn new(roots: &[PathBuf]) -> Self {
        Self {
            host: TestHost::new(BUNDLE_ID),
            roots: roots
                .iter()
                .map(|path| path.as_os_str().as_encoded_bytes().to_vec())
                .collect(),
        }
    }

    pub(super) async fn handle(&self, request: ApiRequest) -> Result<Reply, CallError> {
        self.host.script(
            session_store::ALLOWED_WORKSPACE_ROOTS,
            Ok(Packet::new(h::AllowedWorkspaceRootsResponse {
                roots: self.roots.clone(),
            })),
        )?;
        let mut packet = Packet::new(b::HandleRequest {
            api: request.api,
            path_params: request.path_params,
            query: request.query,
            scope: b::ApiScope::Global as i32,
            ..Default::default()
        });
        if !request.body.is_null() {
            packet.message.body = Some(attach_json(&mut packet, &request.body)?);
        }
        let reply = WorkspaceApi.handle(&self.host.context(), packet).await?;
        Ok(Reply {
            status: reply.message.status,
            body: decode_body(&reply, &reply.message.body)?.unwrap(),
        })
    }
}

fn req(api: &str, query: &[(&str, &str)]) -> ApiRequest {
    ApiRequest {
        api: api.into(),
        path_params: BTreeMap::new(),
        query: query
            .iter()
            .map(|(k, v)| ((*k).into(), (*v).into()))
            .collect(),
        body: Value::Null,
    }
}

#[tokio::test]
async fn api_enforces_project_scope_containment_and_rejects_symlink_escape() {
    let scratch = tempfile::tempdir().unwrap();
    let allowed = scratch.path().join("project");
    let outside = scratch.path().join("outside");
    std::fs::create_dir_all(&allowed).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(allowed.join("ok.txt"), "hello").unwrap();
    std::fs::write(outside.join("secret.txt"), "topsecret").unwrap();
    let escape = allowed.join("escape-dir");
    std::os::unix::fs::symlink(&outside, &escape).unwrap();

    let api = ApiTest::new(std::slice::from_ref(&allowed));
    for bad in ["/etc", outside.to_str().unwrap(), escape.to_str().unwrap()] {
        let reply = api
            .handle(req("list-directory", &[("directory", bad)]))
            .await
            .unwrap();
        assert_eq!(reply.status, 403, "{bad}: {}", reply.body);
        assert_eq!(reply.body["error"]["code"], "permission_denied");
    }
    let query = [("directory", allowed.to_str().unwrap()), ("path", "ok.txt")];
    let closed = ApiTest::new(&[])
        .handle(req("read-file", &query))
        .await
        .unwrap();
    assert_eq!(closed.status, 403);
    let ok = api.handle(req("read-file", &query)).await.unwrap();
    assert_eq!(ok.status, 200);
    assert_eq!(ok.body["content"], "aGVsbG8=");
}

#[tokio::test]
async fn references_patch_only_system_and_allow_external_reference_access() -> Result<(), CallError>
{
    let scratch = tempfile::tempdir().unwrap();
    let workspace = scratch.path().join("workspace");
    let reference = scratch.path().join("docs-ref");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&reference).unwrap();
    let host = TestHost::new(BUNDLE_ID);
    for _ in 0..3 {
        host.script(
            session_store::SESSION_METADATA,
            Ok(Packet::new(h::SessionMetadataResponse {
                metadata: Some(h::SessionSummary {
                    workdir: Some(workspace.as_os_str().as_encoded_bytes().to_vec()),
                    ..Default::default()
                }),
            })),
        )?;
        host.script(catalog_reader::GLOBAL_CONFIG, Ok(Packet::default()))?;
        let mut bundle = Packet::<h::BundleConfigResponse, AttachmentData>::default();
        bundle.message.config = Some(attach_json(
            &mut bundle,
            &json!({
                "references": { "docs": {
                    "path": reference,
                    "description": "Shared API documentation"
                }}
            }),
        )?);
        host.script(catalog_reader::BUNDLE_CONFIG, Ok(bundle))?;
    }

    let mut request = Packet::new(b::InterceptRequest {
        session: Some("session".into()),
        ..Default::default()
    });
    let params = attach_json(
        &mut request,
        &json!({ "system": "Base prompt.", "messages": ["unrelated"] }),
    )?;
    request.message.input = Some(b::intercept_request::Input::ChatParams(
        b::ChatParamsInput {
            params: Some(params),
            ..Default::default()
        },
    ));
    let reply = WorkspaceApi.intercept(&host.context(), request).await?;
    let Some(b::intercept_response::Outcome::ChatParams(patch)) = reply.message.outcome else {
        panic!("expected a chat params patch");
    };
    let patch: Value = decode_body(&reply, &Some(patch))?.unwrap();
    assert_eq!(patch.as_object().unwrap().len(), 1);
    let system = patch["system"].as_str().unwrap();
    assert!(system.starts_with("Base prompt.\n\n"));
    assert!(system.contains("<available_references>"));
    assert!(system.contains("<name>docs</name>"));
    assert!(system.contains("<description>Shared API documentation</description>"));

    for (target, allowed) in [
        (format!("{}/*", reference.display()), true),
        ("/etc/*".into(), false),
    ] {
        let request = Packet::new(b::InterceptRequest {
            session: Some("session".into()),
            input: Some(b::intercept_request::Input::PermissionAsk(
                b::PermissionAskInput {
                    action: Some(w::PermissionAction {
                        name: "externaldirectory".into(),
                    }),
                    resource: Some(w::PermissionResource {
                        kind: "path".into(),
                        path: Some(target.into_bytes()),
                        identifier: None,
                    }),
                    call: None,
                    tool_input_truncated: false,
                },
            )),
            ..Default::default()
        });
        let reply = WorkspaceApi.intercept(&host.context(), request).await?;
        assert_eq!(
            matches!(reply.message.outcome,
            Some(b::intercept_response::Outcome::PermissionAsk(outcome)) if outcome.decision() == w::PermissionDecision::AllowOnce),
            allowed
        );
    }
    Ok(())
}
