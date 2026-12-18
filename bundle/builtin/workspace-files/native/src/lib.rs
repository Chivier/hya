//! Workspace filesystem and Git worktree APIs, and configured project reference hooks.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use hya_bundle_native_v3::ProjectScope;
use hya_bundle_native_v3::decode_path;
use hya_bus::conversion::{decode_body, json as attach_json};
use hya_bus::dispatch::{
    bundle::{bundle_api, hook},
    host::session_store,
};
use hya_bus::wire::{self as w, bundle as b, handshake as hs};
use hya_bus::{AttachmentData, BundleAuthor, CallContext, CallError, Packet, Router};
use serde_json::{Value, json};

mod files;
mod git;
mod references;
mod worktrees;

const BUNDLE_ID: &str = "hya/workspace-files";

struct WorkspaceApi;

#[derive(Debug, thiserror::Error)]
enum WorkspaceError {
    #[error("{0}")]
    InvalidInput(String),
    #[error("{0}")]
    PermissionDenied(String),
    #[error("{0}")]
    NotFound(String),
    #[error("{0}")]
    Internal(String),
    #[error(transparent)]
    Host(#[from] CallError),
}

struct ApiRequest {
    api: String,
    path_params: BTreeMap<String, String>,
    query: BTreeMap<String, String>,
    body: Value,
}

impl WorkspaceApi {
    fn endpoints() -> Vec<b::Endpoint> {
        use w::HttpMethod::{Delete, Get, Post};
        [
            ("read-file", Get, "/fs/read", "Read file bytes."),
            ("list-directory", Get, "/fs/list", "List directory entries."),
            ("find-files", Get, "/fs/find", "Find paths by glob."),
            (
                "search-text",
                Get,
                "/fs/search",
                "Search files for literal text.",
            ),
            ("list-worktrees", Get, "/worktrees", "List Git worktrees."),
            (
                "create-worktree",
                Post,
                "/worktrees",
                "Create a Git worktree.",
            ),
            (
                "delete-worktree",
                Delete,
                "/worktrees/{worktree}",
                "Remove a Git worktree.",
            ),
            (
                "reset-worktree",
                Post,
                "/worktrees/{worktree}/reset",
                "Clean and reset a Git worktree.",
            ),
        ]
        .into_iter()
        .map(|(id, method, path, description)| b::Endpoint {
            id: id.to_owned(),
            method: method as i32,
            scope: b::ApiScope::Global as i32,
            path: path.to_owned(),
            description: description.to_owned(),
        })
        .collect()
    }

    async fn authorize_directory(
        context: &CallContext<'_>,
        requested: Option<&str>,
    ) -> Result<PathBuf, WorkspaceError> {
        let path = parse_directory(requested)?;
        let roots: Vec<_> = context
            .host()
            .call(session_store::ALLOWED_WORKSPACE_ROOTS, Packet::default())
            .await?
            .message
            .roots
            .into_iter()
            .map(decode_path)
            .collect();
        let Some(first) = roots.first() else {
            return Err(WorkspaceError::PermissionDenied(
                "directory is outside any registered project or active session workspace".into(),
            ));
        };
        let scope = ProjectScope::new(first, &roots);
        if !scope.contains(path) {
            return Err(WorkspaceError::PermissionDenied(format!(
                "directory `{}` is outside any registered project or active session workspace",
                path.display()
            )));
        }
        Ok(path.to_path_buf())
    }

    async fn call(context: &CallContext<'_>, request: ApiRequest) -> Result<Value, WorkspaceError> {
        match request.api.as_str() {
            "read-file" => {
                let root = Self::authorize_directory(
                    context,
                    request.query.get("directory").map(String::as_str),
                )
                .await?;
                files::read(&root, &request.query).await
            }
            "list-directory" => {
                let root = Self::authorize_directory(
                    context,
                    request.query.get("directory").map(String::as_str),
                )
                .await?;
                files::list(&root, &request.query).await
            }
            "find-files" => {
                let root = Self::authorize_directory(
                    context,
                    request.query.get("directory").map(String::as_str),
                )
                .await?;
                files::find(root, &request.query).await
            }
            "search-text" => {
                let root = Self::authorize_directory(
                    context,
                    request.query.get("directory").map(String::as_str),
                )
                .await?;
                files::search_text(root, &request.query).await
            }
            "list-worktrees" | "create-worktree" | "delete-worktree" | "reset-worktree" => {
                let (body, raw_dir) = worktrees::parse_request(&request)?;
                let source = Self::authorize_directory(context, raw_dir.as_deref()).await?;
                worktrees::call(&request, &source, body).await
            }
            _ => unreachable!("the BundleApi router selects a declared endpoint"),
        }
    }
}

impl BundleAuthor for WorkspaceApi {
    fn new() -> Self {
        Self
    }

    fn describe(&self) -> hs::DescribeResponse {
        use hs::registration::Descriptor;
        hs::DescribeResponse {
            concurrency: hs::Concurrency::Concurrent as i32,
            requires: ["SessionStore", "CatalogReader"]
                .map(|name| hs::InterfaceRequirement {
                    interface: format!("hya.native.v3.host.{name}"),
                    min_revision: 1,
                    min_host_release: None,
                })
                .into(),
            registrations: vec![
                hs::Registration {
                    handle: 1,
                    interface_id: bundle_api::ID,
                    descriptor: Some(Descriptor::Api(b::ApiRegistration {
                        endpoints: Self::endpoints(),
                    })),
                },
                hs::Registration {
                    handle: 2,
                    interface_id: hook::ID,
                    descriptor: Some(Descriptor::Hook(b::HookRegistration {
                        interests: vec![
                            b::HookInterest {
                                point: b::HookPoint::PermissionAsk as i32,
                                mode: b::HookMode::Intercept as i32,
                                ..Default::default()
                            },
                            b::HookInterest {
                                point: b::HookPoint::ChatParams as i32,
                                mode: b::HookMode::Intercept as i32,
                                chat_history: b::ChatHistory::ParamsOnly as i32,
                                chat_fields: Some(w::FieldMask {
                                    paths: vec!["system".into()],
                                }),
                                ..Default::default()
                            },
                        ],
                        ..Default::default()
                    })),
                },
            ],
            ..Default::default()
        }
    }

    fn route(router: &mut Router<Self>) {
        hya_bus::register_interface!(router, bundle_api);
        hya_bus::register_interface!(router, hook);
    }
}

impl bundle_api::Handler<CallContext<'_>, AttachmentData> for WorkspaceApi {
    async fn handle(
        &self,
        context: &CallContext<'_>,
        request: Packet<b::HandleRequest, AttachmentData>,
    ) -> Result<Packet<w::BundleApiResult, AttachmentData>, CallError> {
        let body = decode_body(&request, &request.message.body)?.unwrap_or(Value::Null);
        let request = ApiRequest {
            api: request.message.api,
            path_params: request.message.path_params,
            query: request.message.query,
            body,
        };
        let (status, body) = match Self::call(context, request).await {
            Ok(body) => (200, body),
            Err(error) => {
                let (status, code, message) = match error {
                    WorkspaceError::InvalidInput(message) => (400, "invalid_argument", message),
                    WorkspaceError::PermissionDenied(message) => {
                        (403, "permission_denied", message)
                    }
                    WorkspaceError::NotFound(message) => (404, "not_found", message),
                    WorkspaceError::Internal(message) => (500, "internal", message),
                    WorkspaceError::Host(error) => return Err(error),
                };
                (
                    status,
                    json!({ "error": { "code": code, "message": message } }),
                )
            }
        };
        let mut reply = Packet::new(w::BundleApiResult {
            status,
            ..Default::default()
        });
        reply.message.body = Some(attach_json(&mut reply, &body)?);
        Ok(reply)
    }
}

fn parse_directory(requested: Option<&str>) -> Result<&Path, WorkspaceError> {
    let named = requested.unwrap_or_default().trim();
    if named.is_empty() {
        return Err(WorkspaceError::InvalidInput(
            "this endpoint needs a directory scope: set the request's `directory` field (hya serve has no working directory)".into(),
        ));
    }
    let path = Path::new(named);
    if !path.is_absolute() {
        return Err(WorkspaceError::InvalidInput(format!(
            "the directory scope must be an absolute path, got `{named}`"
        )));
    }
    Ok(path)
}

hya_bus::export_native_bundle_v3!(WorkspaceApi, id = "hya/workspace-files", version = "0.2.6");

#[cfg(test)]
mod tests;
