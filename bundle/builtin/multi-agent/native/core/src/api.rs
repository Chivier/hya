//! Native HTTP/gRPC `BundleApi` handler for `hya/multi-agent`.
//!
//! Exposes `/members`, `/archive`, and `/steer` on both session-scoped
//! (`/v2/sessions/{id}/bundles/hya%2Fmulti-agent/...`) and global-scoped
//! (`/v2/bundles/hya%2Fmulti-agent/api/...`) mounts, plus the member
//! endpoints other bundles call.

use std::sync::Arc;

use crate::runtime_types::{
    HostError, NativeApiEndpoint, NativeBundleApiReply, NativeBundleApiRequest,
};
use hya_bus::SessionId;
use hya_bus::bundle::{ApiMethod, ApiScope};
use serde_json::{Value, json};

/// `/members`, `/archive`, and `/steer`, session-scoped and global.
fn user_endpoints() -> Vec<NativeApiEndpoint> {
    vec![
            NativeApiEndpoint {
                id: "list_members".to_owned(),
                method: ApiMethod::Get,
                scope: ApiScope::Session,
                path: "/members".to_owned(),
                description: "List spawned subagent members, live team roster, and archived entries for a session.".to_owned(),
            },
            NativeApiEndpoint {
                id: "archive_subagent".to_owned(),
                method: ApiMethod::Post,
                scope: ApiScope::Session,
                path: "/archive".to_owned(),
                description: "Archive a subagent session on the user's behalf.".to_owned(),
            },
            NativeApiEndpoint {
                id: "steer_subagent".to_owned(),
                method: ApiMethod::Post,
                scope: ApiScope::Session,
                path: "/steer".to_owned(),
                description: "Steer a subagent session with a message from the user.".to_owned(),
            },
            NativeApiEndpoint {
                id: "list_members_global".to_owned(),
                method: ApiMethod::Get,
                scope: ApiScope::Global,
                path: "/members".to_owned(),
                description: "List subagent members for a session specified via `?session=<id>`.".to_owned(),
            },
            NativeApiEndpoint {
                id: "archive_subagent_global".to_owned(),
                method: ApiMethod::Post,
                scope: ApiScope::Global,
                path: "/archive".to_owned(),
                description: "Archive a subagent session specified via `{\"session\": \"<id>\"}`.".to_owned(),
            },
            NativeApiEndpoint {
                id: "steer_subagent_global".to_owned(),
                method: ApiMethod::Post,
                scope: ApiScope::Global,
                path: "/steer".to_owned(),
                description: "Steer a subagent session specified via `{\"session\": \"<id>\", \"text\": \"...\"}`.".to_owned(),
            },
    ]
}

fn resolve_target_session(
    request: &NativeBundleApiRequest,
) -> Result<SessionId, NativeBundleApiReply> {
    if let Some(session) = request.session {
        return Ok(session);
    }
    let raw = request
        .query
        .get("session")
        .map(String::as_str)
        .or_else(|| request.body.get("session").and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| error_reply(400, "invalid_argument", "session is required"))?;
    raw.parse::<SessionId>().map_err(|_| {
        error_reply(
            400,
            "invalid_argument",
            &format!("invalid session id: {raw}"),
        )
    })
}

fn error_reply(status: u16, code: &str, message: &str) -> NativeBundleApiReply {
    NativeBundleApiReply {
        status,
        body: json!({
            "error": {
                "code": code,
                "message": message,
            }
        }),
    }
}

fn host_error_reply(error: HostError) -> NativeBundleApiReply {
    match error {
        HostError::InvalidInput(message) => error_reply(400, "invalid_argument", &message),
        HostError::PermissionDenied(message) => error_reply(403, "permission_denied", &message),
        HostError::NotFound(message) => error_reply(404, "not_found", &message),
        HostError::Conflict(message) | HostError::StaleClaim(message) => {
            error_reply(409, "failed_precondition", &message)
        }
        HostError::Unavailable(message) => error_reply(503, "unavailable", &message),
        HostError::Cancelled => error_reply(499, "cancelled", "cancelled"),
        HostError::Storage(message) | HostError::Internal(message) => {
            error_reply(500, "internal", &message)
        }
    }
}

/// Endpoints over the supervisor: what Workflow and `hya/agent-channels`
/// call (session-scoped), and the user's `/members`, `/archive` and
/// `/steer` (session-scoped or global with a `session` parameter).
///
/// `{member}` path parameters take the member's session id or its
/// percent-encoded handle. The caller's fence is the session's own live
/// claim; it is not passed in the body.
pub struct SupervisorApiHandler {
    supervisor: Arc<crate::supervisor::Supervisor>,
    endpoints: Vec<NativeApiEndpoint>,
}

fn endpoint(id: &str, method: ApiMethod, path: &str, description: &str) -> NativeApiEndpoint {
    NativeApiEndpoint {
        id: id.to_owned(),
        method,
        scope: ApiScope::Session,
        path: path.to_owned(),
        description: description.to_owned(),
    }
}

impl SupervisorApiHandler {
    /// The handler over `supervisor`.
    #[must_use]
    pub fn new(supervisor: Arc<crate::supervisor::Supervisor>) -> Self {
        let endpoints = vec![
            endpoint(
                "members_preflight",
                ApiMethod::Post,
                "/members/preflight",
                "Check depth and capacity for `{wanted}` more members under the session.",
            ),
            endpoint(
                "members_root_activity",
                ApiMethod::Post,
                "/members/root-activity",
                "Hold root progress for a driver; replies `{id}`.",
            ),
            endpoint(
                "members_root_activity_end",
                ApiMethod::Delete,
                "/members/root-activity/{id}",
                "Release a root-activity lease.",
            ),
            endpoint(
                "members_spawn",
                ApiMethod::Post,
                "/members/spawn",
                "Create a parked member under the session.",
            ),
            endpoint(
                "members_activate",
                ApiMethod::Post,
                "/members/{member}/activate",
                "Activate a parked member and wait for its result.",
            ),
            endpoint(
                "members_end",
                ApiMethod::Delete,
                "/members/{member}",
                "End (and release) a member and its descendants.",
            ),
            endpoint(
                "members_revive",
                ApiMethod::Post,
                "/members/revive",
                "Revive an archived member of the session's team, committing `mail` (the `/send` body that wakes it) with the revival; replies `{revived, sent}` (`sent`: the mail's `/send` reply).",
            ),
            endpoint(
                "members_release",
                ApiMethod::Post,
                "/members/{member}/release",
                "Release a parked member: its finished driver no longer waits on it.",
            ),
        ];
        let mut endpoints = endpoints;
        endpoints.extend(user_endpoints());
        Self {
            supervisor,
            endpoints,
        }
    }
}

#[derive(serde::Deserialize)]
struct SpawnBody {
    /// Optional legacy caller field; authorization always derives the
    /// principal from `session`'s metadata and rejects mismatches.
    #[serde(default)]
    caller: Option<hya_bus::AgentName>,
    agent: hya_bus::AgentName,
    #[serde(default)]
    label: String,
    #[serde(default)]
    route: Option<crate::runtime_types::ResolvedModelRoute>,
    #[serde(default)]
    system_context: Option<String>,
}

#[derive(serde::Deserialize)]
struct ActivateBody {
    directive: String,
    #[serde(default)]
    system_context: Option<String>,
    #[serde(default)]
    route: Option<crate::runtime_types::ResolvedModelRoute>,
}

fn decode<T: serde::de::DeserializeOwned>(body: &Value) -> Result<T, HostError> {
    serde_json::from_value(body.clone()).map_err(|error| HostError::InvalidInput(error.to_string()))
}

fn percent_decode(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && let Some(hex) = raw.get(index + 1..index + 3)
            && let Ok(byte) = u8::from_str_radix(hex, 16)
        {
            out.push(byte);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

impl SupervisorApiHandler {
    async fn member(
        &self,
        session: SessionId,
        raw: &str,
    ) -> Result<(SessionId, String, SessionId), HostError> {
        let host = self.supervisor.host()?;
        let (root, _) = crate::supervisor::lineage(host.as_ref(), session).await?;
        let team = crate::store::team(host.as_ref(), root).await?;
        let caller = crate::supervisor::handle_in(&team, root, session)?;
        let (handle, member, _) =
            crate::supervisor::resolve_member(&team, root, &caller, &percent_decode(raw))?;
        Ok((root, handle, member))
    }

    async fn route(
        &self,
        request: &NativeBundleApiRequest,
        session: SessionId,
    ) -> Result<Value, HostError> {
        let supervisor = &self.supervisor;
        let param = |name: &str| {
            request
                .path_params
                .get(name)
                .cloned()
                .ok_or_else(|| HostError::InvalidInput(format!("missing `{name}`")))
        };
        match request.api.as_str() {
            "members_preflight" => {
                let wanted = request
                    .body
                    .get("wanted")
                    .and_then(Value::as_u64)
                    .unwrap_or(1);
                supervisor.preflight(session, wanted).await?;
                Ok(json!({}))
            }
            "members_root_activity" => {
                Ok(json!({ "id": supervisor.begin_root_activity(session).await? }))
            }
            "members_root_activity_end" => {
                if supervisor.end_root_activity(&param("id")?) {
                    Ok(json!({}))
                } else {
                    Err(HostError::NotFound("unknown root-activity lease".into()))
                }
            }
            "members_spawn" => {
                let body: SpawnBody = decode(&request.body)?;
                let host = supervisor.host()?;
                let meta = host
                    .session_store()
                    .session_metadata(session)
                    .await?
                    .ok_or_else(|| HostError::NotFound(format!("session not found: {session}")))?;
                let principal = meta.agent.ok_or_else(|| {
                    HostError::InvalidInput(format!("session `{session}` has no bound agent"))
                })?;
                if let Some(supplied) = &body.caller
                    && supplied != &principal
                {
                    return Err(HostError::PermissionDenied(format!(
                        "spawn caller `{supplied}` does not match session `{session}` agent `{principal}`"
                    )));
                }
                host.catalog_reader()
                    .authorize_agent_run(session, &principal, &body.agent)
                    .await?;
                let model = match body.route.as_ref().and_then(|route| route.selected()) {
                    Some(candidate) => candidate.model.clone(),
                    None => {
                        crate::spawn_policy::resolve_authorized_spawn_model_for_host(
                            host.as_ref(),
                            session,
                            crate::spawn_policy::SpawnModelRequest {
                                agent: body.agent.as_str().to_owned(),
                                model: None,
                                category: None,
                                effort: None,
                            },
                        )
                        .await?
                    }
                };
                let spawned = supervisor
                    .spawn_members(
                        session,
                        supervisor.member_claim(session),
                        vec![crate::supervisor::MemberSpec {
                            agent: body.agent.clone(),
                            model,
                            directive: body.label.clone(),
                            deliver: false,
                            subagent_type: body.agent.as_str().to_owned(),
                            description: body.label,
                            tool_call: None,
                            guidance: body.system_context,
                            route: body.route,
                            system: None,
                        }],
                    )
                    .await?;
                let member = spawned
                    .into_iter()
                    .next()
                    .ok_or_else(|| HostError::Internal("spawn returned no member".into()))?;
                Ok(
                    json!({ "session": member.session, "handle": member.handle, "member": member.member }),
                )
            }
            "members_activate" => {
                let body: ActivateBody = decode(&request.body)?;
                let (_, _, member) = self.member(session, &param("member")?).await?;
                let waiter = supervisor
                    .activate(
                        session,
                        member,
                        body.directive,
                        body.system_context,
                        body.route,
                        supervisor.member_claim(session),
                    )
                    .await?;
                let (result, route_outcomes) = waiter.wait().await?;
                let (status, output_text) = match result {
                    crate::supervisor::ActivationResult::Settled { final_text } => {
                        ("done", final_text)
                    }
                    crate::supervisor::ActivationResult::Reported { outcome, text } => (
                        match outcome {
                            crate::model::ReportOutcome::Done => "done",
                            crate::model::ReportOutcome::Failed => "failed",
                        },
                        text,
                    ),
                    crate::supervisor::ActivationResult::Ended { status, note, .. } => (
                        if status == crate::model::MemberRunStatus::Cancelled {
                            "cancelled"
                        } else {
                            "failed"
                        },
                        note,
                    ),
                };
                Ok(json!({
                    "status": status,
                    "output_text": output_text,
                    "route_outcomes": route_outcomes,
                }))
            }
            "members_end" => {
                let (root, handle, _) = self.member(session, &param("member")?).await?;
                supervisor.end_member(root, &handle).await?;
                Ok(json!({}))
            }
            "members_revive" => {
                let handle = request
                    .body
                    .get("handle")
                    .and_then(Value::as_str)
                    .ok_or_else(|| HostError::InvalidInput("`handle` is required".into()))?;
                let host = supervisor.host()?;
                let (root, _) = crate::supervisor::lineage(host.as_ref(), session).await?;
                let mail = request
                    .body
                    .get("mail")
                    .filter(|mail| !mail.is_null())
                    .map(|mail| crate::store::WakeMail {
                        from: session,
                        body: mail.clone(),
                    });
                let (revived, sent) = supervisor
                    .revive(root, handle, supervisor.member_claim(session), mail)
                    .await?;
                Ok(match sent {
                    Some(sent) => json!({ "revived": revived, "sent": sent }),
                    None => json!({ "revived": revived }),
                })
            }
            "members_release" => {
                let (root, handle, _) = self.member(session, &param("member")?).await?;
                supervisor.release_member(root, &handle);
                Ok(json!({}))
            }
            "list_members" | "list_members_global" => {
                let host = supervisor.host()?;
                let snapshot = crate::service::list_members(host.as_ref(), session).await?;
                Ok(json!({
                    "session": snapshot.session,
                    "root": snapshot.root,
                    "members": snapshot.members,
                    "roster": snapshot.roster,
                    "archived": snapshot.archived,
                }))
            }
            "archive_subagent" | "archive_subagent_global" => {
                let receipt = supervisor.archive_subagent(session).await?;
                Ok(json!({
                    "handle": receipt.handle,
                    "cancelledTurn": receipt.cancelled_turn,
                    "descendants": receipt.descendants,
                }))
            }
            "steer_subagent" | "steer_subagent_global" => {
                let text = request
                    .body
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let receipt = supervisor.steer_subagent(session, text).await?;
                Ok(json!({ "from": receipt.get("from").cloned().unwrap_or(Value::Null) }))
            }
            other => Err(HostError::NotFound(format!(
                "unknown multi-agent endpoint `{other}`"
            ))),
        }
    }
}

impl SupervisorApiHandler {
    pub(crate) fn endpoints(&self) -> &[NativeApiEndpoint] {
        &self.endpoints
    }

    pub(crate) async fn handle(
        &self,
        request: NativeBundleApiRequest,
    ) -> Result<NativeBundleApiReply, HostError> {
        let session = match resolve_target_session(&request) {
            Ok(session) => session,
            Err(reply) => return Ok(reply),
        };
        Ok(match self.route(&request, session).await {
            Ok(body) => NativeBundleApiReply { status: 200, body },
            Err(error) => host_error_reply(error),
        })
    }
}
