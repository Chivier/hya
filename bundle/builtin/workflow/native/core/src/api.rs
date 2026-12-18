//! Native bundle API for `hya/workflow`.
//!
//! Exposes the canonical v2 workflow endpoints:
//! - `GET /workflows` (global scope, optional `?directory=<abs>`)
//! - `GET /state` (session scope)
//! - `POST /command` (session scope)
//! - `POST /cli/{list,info}` (global scope) and `POST /cli/{use,run,state}`
//!   (session scope): the `hya workflow` command endpoints ([`crate::cli`])

use std::collections::BTreeMap;
use std::path::Path;
use std::str::FromStr;
use std::sync::{Arc, OnceLock};

use hya_bus::conversion::{decode_body, json as attach_json};
use hya_bus::dispatch::bundle::bundle_api;
use hya_bus::status::STATUS_NOT_FOUND;
use hya_bus::wire::{self as w, bundle as b};
use hya_bus::{AttachmentData, CallContext, CallError, Packet, SessionId};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::error::WorkflowControlError;
use crate::model::{
    WorkflowCommand, WorkflowCommandResult, WorkflowDelivery, WorkflowRevision, WorkflowRunId,
};
use crate::service::{WorkflowInvocation, WorkflowService};

/// Native HTTP/gRPC bundle API handler for `hya/workflow`.
pub struct WorkflowBundleApiHandler {
    service: Arc<WorkflowService>,
}

impl WorkflowBundleApiHandler {
    /// Construct a [`WorkflowBundleApiHandler`] backed by `service`.
    #[must_use]
    pub fn new(service: Arc<WorkflowService>) -> Self {
        Self { service }
    }

    pub(crate) fn endpoints_list() -> &'static [b::Endpoint] {
        static ENDPOINTS: OnceLock<Vec<b::Endpoint>> = OnceLock::new();
        ENDPOINTS.get_or_init(|| {
            vec![
                b::Endpoint {
                    id: "list_workflows".to_owned(),
                    method: w::HttpMethod::Get as i32,
                    scope: b::ApiScope::Global as i32,
                    path: "/workflows".to_owned(),
                    description: "List discovered workflow sources for a directory.".to_owned(),
                },
                b::Endpoint {
                    id: "get_workflow_state".to_owned(),
                    method: w::HttpMethod::Get as i32,
                    scope: b::ApiScope::Session as i32,
                    path: "/state".to_owned(),
                    description: "Read the projected workflow state of one session.".to_owned(),
                },
                b::Endpoint {
                    id: "submit_workflow_command".to_owned(),
                    method: w::HttpMethod::Post as i32,
                    scope: b::ApiScope::Session as i32,
                    path: "/command".to_owned(),
                    description: "Submit one typed workflow command against a session.".to_owned(),
                },
                cli_endpoint("cli_list", b::ApiScope::Global as i32, "/cli/list", "list"),
                cli_endpoint("cli_info", b::ApiScope::Global as i32, "/cli/info", "info"),
                cli_endpoint("cli_use", b::ApiScope::Session as i32, "/cli/use", "use"),
                cli_endpoint("cli_run", b::ApiScope::Session as i32, "/cli/run", "run"),
                cli_endpoint(
                    "cli_state",
                    b::ApiScope::Session as i32,
                    "/cli/state",
                    "state",
                ),
            ]
        })
    }
}

pub(crate) struct ApiRequest {
    pub(crate) api: String,
    pub(crate) session: Option<SessionId>,
    pub(crate) query: BTreeMap<String, String>,
    pub(crate) body: Value,
}

pub(crate) struct ApiReply {
    pub(crate) status: u16,
    pub(crate) body: Value,
}

impl bundle_api::Handler<CallContext<'_>, AttachmentData> for WorkflowBundleApiHandler {
    async fn handle(
        &self,
        host: &CallContext<'_>,
        input: Packet<b::HandleRequest, AttachmentData>,
    ) -> Result<Packet<w::BundleApiResult, AttachmentData>, CallError> {
        let body = decode_body(&input, &input.message.body)?.unwrap_or_default();
        let response = self
            .handle_command(
                host,
                ApiRequest {
                    api: input.message.api,
                    session: input
                        .message
                        .session
                        .as_deref()
                        .map(crate::rpc::parse_session)
                        .transpose()?,
                    query: input.message.query,
                    body,
                },
            )
            .await?;
        let mut reply = Packet::new(w::BundleApiResult {
            status: response.status.into(),
            ..Default::default()
        });
        reply.message.body = Some(attach_json(&mut reply, &response.body)?);
        Ok(reply)
    }
}

impl WorkflowBundleApiHandler {
    async fn handle_command(
        &self,
        host: &CallContext<'_>,
        request: ApiRequest,
    ) -> Result<ApiReply, CallError> {
        match request.api.as_str() {
            "list_workflows" => {
                let directory = request
                    .query
                    .get("directory")
                    .map(String::as_str)
                    .unwrap_or_default();
                let scope = match parse_directory_scope(directory) {
                    Ok(scope) => scope,
                    Err(reply) => return Ok(reply),
                };
                match self.service.list(host, scope).await {
                    Ok(workflows) => Ok(json_reply(200, json!({ "workflows": workflows }))),
                    Err(error) => Ok(control_error_reply(&error)),
                }
            }
            "get_workflow_state" => {
                let Some(session) = request.session else {
                    return Ok(error_reply(400, "invalid_argument", "session is required"));
                };
                let invocation = WorkflowInvocation {
                    caller: None,
                    operation: None,
                    actor_claim: None,
                    delivery: WorkflowDelivery::Started,
                };
                match self
                    .service
                    .execute(
                        host,
                        session,
                        invocation,
                        WorkflowCommand::State,
                        CancellationToken::new(),
                    )
                    .await
                {
                    Ok(WorkflowCommandResult::State { state }) => Ok(json_reply(200, json!(state))),
                    Ok(other) => Ok(json_reply(200, json!(other))),
                    Err(error) => Ok(control_error_reply(&error)),
                }
            }
            "submit_workflow_command" => {
                let Some(session) = request.session else {
                    return Ok(error_reply(400, "invalid_argument", "session is required"));
                };
                let (command, delivery) = match parse_workflow_command(&request.body) {
                    Ok(parsed) => parsed,
                    Err(reply) => return Ok(reply),
                };
                let invocation = WorkflowInvocation {
                    caller: None,
                    operation: None,
                    actor_claim: None,
                    delivery,
                };
                match self
                    .service
                    .execute(host, session, invocation, command, CancellationToken::new())
                    .await
                {
                    Ok(WorkflowCommandResult::List { workflows }) => Ok(json_reply(
                        200,
                        json!({ "list": { "workflows": workflows } }),
                    )),
                    Ok(WorkflowCommandResult::Info { workflow }) => {
                        Ok(json_reply(200, json!({ "info": workflow })))
                    }
                    Ok(WorkflowCommandResult::Selected { state }) => {
                        Ok(json_reply(200, json!({ "selected": state })))
                    }
                    Ok(WorkflowCommandResult::State { state }) => {
                        Ok(json_reply(200, json!({ "state": state })))
                    }
                    Ok(WorkflowCommandResult::Run { result }) => {
                        Ok(json_reply(200, json!({ "started": result })))
                    }
                    Err(error) => Ok(control_error_reply(&error)),
                }
            }
            endpoint @ ("cli_list" | "cli_info" | "cli_use" | "cli_run" | "cli_state") => {
                Ok(crate::cli::handle(host, &self.service, endpoint, &request).await)
            }
            other => Err(hya_bundle_native_v3::error(
                STATUS_NOT_FOUND,
                format!("unknown workflow endpoint `{other}`"),
            )),
        }
    }
}

fn cli_endpoint(id: &str, scope: i32, path: &str, command: &str) -> b::Endpoint {
    b::Endpoint {
        id: id.to_owned(),
        method: w::HttpMethod::Post as i32,
        scope,
        path: path.to_owned(),
        description: format!("Run `hya workflow {command}` and reply what it prints."),
    }
}

fn parse_directory_scope(raw: &str) -> Result<Option<&Path>, ApiReply> {
    if raw.is_empty() {
        return Ok(None);
    }
    let path = Path::new(raw);
    if !path.is_absolute() {
        return Err(error_reply(
            400,
            "invalid_argument",
            format!("directory must be an absolute path: {raw}"),
        ));
    }
    Ok(Some(path))
}

fn parse_workflow_command(body: &Value) -> Result<(WorkflowCommand, WorkflowDelivery), ApiReply> {
    if body.get("list").is_some() {
        return Ok((WorkflowCommand::List, WorkflowDelivery::Started));
    }
    if body.get("state").is_some() {
        return Ok((WorkflowCommand::State, WorkflowDelivery::Started));
    }
    if let Some(info) = body.get("info") {
        let name = info
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        return Ok((WorkflowCommand::Info { name }, WorkflowDelivery::Started));
    }
    if let Some(select) = body.get("select") {
        let name = select
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let expected_revision = parse_optional_revision(select)?;
        return Ok((
            WorkflowCommand::Select {
                name,
                expected_revision,
            },
            WorkflowDelivery::Started,
        ));
    }
    if let Some(run) = body.get("run") {
        let name = run
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_owned);
        let expected_revision = parse_optional_revision(run)?;
        let inputs: BTreeMap<String, String> = run
            .get("inputs")
            .cloned()
            .and_then(|value| serde_json::from_value(value).ok())
            .unwrap_or_default();
        let requested_run = match run
            .get("run")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            Some(raw) => Some(WorkflowRunId::from_str(raw).map_err(|error| {
                error_reply(400, "invalid_argument", format!("invalid run id: {error}"))
            })?),
            None => None,
        };
        let delivery = match run.get("delivery").and_then(Value::as_str) {
            Some("finished") => WorkflowDelivery::Finished,
            Some("started") | None => WorkflowDelivery::Started,
            Some(other) => {
                return Err(error_reply(
                    400,
                    "invalid_argument",
                    format!("invalid workflow delivery `{other}` (expected started|finished)"),
                ));
            }
        };
        return Ok((
            WorkflowCommand::Run {
                name,
                expected_revision,
                inputs,
                run: requested_run,
            },
            delivery,
        ));
    }
    Err(error_reply(
        400,
        "invalid_argument",
        "missing workflow command",
    ))
}

fn parse_optional_revision(value: &Value) -> Result<Option<WorkflowRevision>, ApiReply> {
    let raw = value
        .get("expectedRevision")
        .or_else(|| value.get("expected_revision"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    if raw.is_empty() {
        return Ok(None);
    }
    WorkflowRevision::from_str(raw).map(Some).map_err(|error| {
        error_reply(
            400,
            "invalid_argument",
            format!("invalid revision: {error}"),
        )
    })
}

fn json_reply(status: u16, body: Value) -> ApiReply {
    ApiReply { status, body }
}

fn error_reply(status: u16, code: &str, message: impl Into<String>) -> ApiReply {
    ApiReply {
        status,
        body: json!({
            "error": {
                "code": code,
                "message": message.into(),
            }
        }),
    }
}

fn control_error_reply(error: &WorkflowControlError) -> ApiReply {
    let (status, v2_code) = error.http_status_and_v2_code();
    error_reply(status, v2_code, error.to_string())
}
