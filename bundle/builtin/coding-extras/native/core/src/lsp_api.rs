//! Workspace symbol search through the global bundle API.

use std::path::Path;

use hya_bundle_native_v3::decode_path;
use hya_bundle_native_v3::{ProjectScope, path::display_path};
use hya_bus::conversion::json as attach_json;
use hya_bus::dispatch::{
    bundle::bundle_api,
    host::{catalog_reader, session_store},
};
use hya_bus::status::STATUS_PERMISSION_DENIED;
use hya_bus::wire::{self as w, bundle as b, host as h};
use hya_bus::{AttachmentData, CallContext, CallError, Packet};
use serde_json::{Value, json};

use crate::{CodingExtras, lsp_service::uri_to_file_path};

const DEFAULT_LIMIT: usize = 10;
const MAX_LIMIT: usize = 100;

pub(crate) fn endpoint() -> b::Endpoint {
    b::Endpoint {
        id: "search_symbols".into(),
        method: w::HttpMethod::Get as i32,
        scope: b::ApiScope::Global as i32,
        path: "/lsp/symbols".into(),
        description:
            "Search workspace symbols under a directory through the configured language servers."
                .into(),
    }
}

type Reply = Result<Packet<w::BundleApiResult, AttachmentData>, CallError>;

impl bundle_api::Handler<CallContext<'_>, AttachmentData> for CodingExtras {
    async fn handle(
        &self,
        context: &CallContext<'_>,
        request: Packet<b::HandleRequest, AttachmentData>,
    ) -> Reply {
        let directory = request
            .message
            .query
            .get("directory")
            .map(|value| value.trim())
            .unwrap_or_default();
        if !Path::new(directory).is_absolute() {
            return invalid_argument(format!(
                "directory must be an absolute path, got `{directory}`"
            ));
        }
        let limit = match request
            .message
            .query
            .get("limit")
            .map(|raw| raw.parse::<usize>())
        {
            None | Some(Ok(0)) => DEFAULT_LIMIT,
            Some(Ok(limit)) => limit.min(MAX_LIMIT),
            Some(Err(error)) => return invalid_argument(format!("invalid limit: {error}")),
        };
        let query = request
            .message
            .query
            .get("query")
            .cloned()
            .unwrap_or_default();
        let root = Path::new(directory);

        // Enforce ProjectScope containment before touching the filesystem or LSP.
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
            return permission_denied(
                "directory is outside any registered project or active session workspace".into(),
            );
        };
        let scope = ProjectScope::new(first, &roots);
        if !scope.contains(root) {
            return permission_denied(format!(
                "directory `{directory}` is outside any registered project or active session workspace"
            ));
        }

        // Reject regular files or missing paths so ProcessLspProvider never calls didOpen.
        let canonical_root = match tokio::fs::canonicalize(root).await {
            Ok(canonical) if canonical.is_dir() => canonical,
            Ok(_) => {
                return invalid_argument(format!(
                    "directory must refer to an existing directory, got `{directory}`"
                ));
            }
            Err(_) => {
                return invalid_argument(format!("directory does not exist: `{directory}`"));
            }
        };
        if !scope.contains(&canonical_root) {
            return permission_denied(format!(
                "directory `{directory}` escapes registered project or active session workspace"
            ));
        }

        // Enforce custom "lsp" permission policy.
        if let Err(error) = context
            .host()
            .call(
                catalog_reader::AUTHORIZE_PERMISSION,
                Packet::new(h::AuthorizePermissionRequest {
                    action: Some(w::PermissionAction { name: "lsp".into() }),
                    resource: Some(w::PermissionResource {
                        kind: "path".into(),
                        path: Some(canonical_root.as_os_str().as_encoded_bytes().to_vec()),
                        identifier: None,
                    }),
                    tool: Some("lsp".into()),
                    read_only: true,
                }),
            )
            .await
        {
            return if error.code == STATUS_PERMISSION_DENIED {
                permission_denied(error.message)
            } else {
                Err(error)
            };
        }

        let rows = match self
            .state
            .lsp()
            .workspace_symbols(&canonical_root, query)
            .await
        {
            Ok(rows) => rows,
            Err(error) => {
                return response(
                    502,
                    json!({ "error": { "code": "lsp_failed", "message": error.to_string() } }),
                );
            }
        };
        let symbols: Vec<Value> = rows
            .iter()
            .take(limit)
            .map(|row| symbol(&canonical_root, row))
            .collect();
        response(200, json!({ "symbols": symbols }))
    }
}

fn response(status: u32, body: Value) -> Reply {
    let mut reply = Packet::new(w::BundleApiResult {
        status,
        ..Default::default()
    });
    reply.message.body = Some(attach_json(&mut reply, &body)?);
    Ok(reply)
}

fn invalid_argument(message: String) -> Reply {
    response(
        400,
        json!({ "error": { "code": "invalid_argument", "message": message } }),
    )
}

fn permission_denied(message: String) -> Reply {
    response(
        403,
        json!({ "error": { "code": "permission_denied", "message": message } }),
    )
}

/// One LSP `SymbolInformation`/`WorkspaceSymbol` row in the response shape:
/// `path` relative to `root`, 1-based `lineNumber` (0 when the server sent no
/// range).
fn symbol(root: &Path, row: &Value) -> Value {
    let location = row.get("location");
    let path = location
        .and_then(|location| location.get("uri"))
        .and_then(Value::as_str)
        .and_then(uri_to_file_path)
        .map(|file| display_path(file.strip_prefix(root).unwrap_or(&file)))
        .unwrap_or_default();
    let line_number = location
        .and_then(|location| location.pointer("/range/start/line"))
        .and_then(Value::as_u64)
        .map_or(0, |line| line + 1);
    json!({
        "path": path,
        "name": row.get("name").and_then(Value::as_str).unwrap_or_default(),
        "kind": symbol_kind(row.get("kind").and_then(Value::as_u64)),
        "lineNumber": line_number,
    })
}

/// Collapse an LSP `SymbolKind` number into the four response kinds.
fn symbol_kind(kind: Option<u64>) -> &'static str {
    match kind {
        // Method, Constructor, Function.
        Some(6 | 9 | 12) => "SYMBOL_KIND_FUNCTION",
        // Class, Enum, Interface, Struct, TypeParameter.
        Some(5 | 10 | 11 | 23 | 26) => "SYMBOL_KIND_TYPE",
        // Module, Namespace, Package.
        Some(2..=4) => "SYMBOL_KIND_MODULE",
        _ => "SYMBOL_KIND_OTHER",
    }
}
