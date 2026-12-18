//! Replace the built-in `task` tool using only the Native ABI v3 SDK.

use hya_bus::dispatch::{
    bundle::tool,
    host::{catalog_reader, session_store, tool_host, turn_runner},
};
use hya_bus::serde_json::{self, Value, json};
use hya_bus::status::{STATUS_INTERNAL, STATUS_INVALID_ARGUMENT, STATUS_PERMISSION_DENIED};
use hya_bus::tools::{Tool, ToolOutput, ToolRequest, Tools};
use hya_bus::wire::{
    self as w, bundle as b,
    handshake::{Concurrency, DescribeResponse, InterfaceRequirement, Registration, registration},
    host as h,
};
use hya_bus::{AttachmentData, BundleAuthor, CallContext, CallError, Packet, Router};

const DEFAULT_AGENT: &str = "hya-bare";
const DESCRIPTION: &str =
    "Run one child agent on a task in a new child session and return its final answer.";

struct MiniAgents(Tools<TaskTool>);

impl BundleAuthor for MiniAgents {
    fn new() -> Self {
        Self(Tools::new(TaskTool))
    }

    fn describe(&self) -> DescribeResponse {
        DescribeResponse {
            concurrency: Concurrency::Concurrent as i32,
            requires: ["SessionStore", "TurnRunner", "CatalogReader", "ToolHost"]
                .map(|name| InterfaceRequirement {
                    interface: format!("hya.native.v3.host.{name}"),
                    min_revision: 1,
                    min_host_release: None,
                })
                .into(),
            registrations: vec![Registration {
                handle: 1,
                interface_id: tool::ID,
                descriptor: Some(registration::Descriptor::Tool(b::ToolRegistration {
                    schema: Some(w::ToolSchema {
                        name: "task".into(),
                        description: DESCRIPTION.into(),
                        ..Default::default()
                    }),
                    conduit_completions: true,
                    ..Default::default()
                })),
            }],
            ..Default::default()
        }
    }

    fn route(router: &mut Router<Self>) {
        Tools::register(router, |bundle| &bundle.0);
    }
}

struct TaskTool;

impl Tool for TaskTool {
    async fn effects(
        &self,
        request: Packet<b::EffectsRequest, AttachmentData>,
    ) -> Result<b::EffectsResponse, CallError> {
        Ok(b::EffectsResponse {
            footprints: vec![
                b::EffectFootprint {
                    effect_class: b::EffectClass::SessionControl as i32,
                    ..Default::default()
                };
                request.message.arguments.len()
            ],
        })
    }

    async fn execute(
        &self,
        context: &CallContext<'_>,
        _: u64,
        request: ToolRequest<'_>,
    ) -> Result<ToolOutput, CallError> {
        let session = request
            .message
            .context
            .ok_or(STATUS_INVALID_ARGUMENT)?
            .session;
        let reference = request
            .message
            .call
            .and_then(|call| call.arguments)
            .ok_or(STATUS_INVALID_ARGUMENT)?;
        let data = request
            .attachments
            .get(reference.index as usize)
            .ok_or(STATUS_INVALID_ARGUMENT)?;
        let input: Value = serde_json::from_slice(&data.bytes)
            .map_err(|err| error(STATUS_INVALID_ARGUMENT, err.to_string()))?;
        let required = |name: &str| {
            input[name].as_str().ok_or_else(|| {
                error(
                    STATUS_INVALID_ARGUMENT,
                    format!("`{name}` must be a string"),
                )
            })
        };
        let title = required("description")?.to_owned();
        let prompt = required("prompt")?.to_owned();
        let agent = match &input["agent"] {
            Value::Null => DEFAULT_AGENT,
            _ => required("agent")?,
        };
        let host = context.host();
        let permission = host
            .call(
                tool_host::APPLY_EFFECTS,
                Packet::new(h::ApplyEffectsRequest {
                    effects: vec![h::ToolEffect {
                        effect_id: 1,
                        effect: Some(h::tool_effect::Effect::Permission(h::CheckPermission {
                            action: Some(w::PermissionAction {
                                name: "task".into(),
                            }),
                            resource: Some(w::PermissionResource {
                                kind: "agent".into(),
                                identifier: Some(agent.into()),
                                path: None,
                            }),
                            interactive: true,
                        })),
                    }],
                }),
            )
            .await?;
        match permission
            .message
            .completions
            .into_iter()
            .next()
            .and_then(|item| item.outcome)
        {
            Some(h::effect_completion::Outcome::Permission(outcome)) => {
                if !matches!(
                    outcome.decision(),
                    w::PermissionDecision::AllowOnce | w::PermissionDecision::AllowAlways
                ) {
                    return Err(error(
                        STATUS_PERMISSION_DENIED,
                        outcome
                            .feedback
                            .unwrap_or_else(|| "agent run denied".into()),
                    ));
                }
            }
            Some(h::effect_completion::Outcome::Error(outcome)) => {
                return Err(error(outcome.code, outcome.message));
            }
            _ => return Err(STATUS_INTERNAL.into()),
        }
        let projection = host
            .call(
                session_store::READ_PROJECTION,
                Packet::new(h::ReadProjectionRequest {
                    session: session.clone(),
                    ..Default::default()
                }),
            )
            .await?;
        let caller = projection
            .message
            .projection
            .and_then(|projection| projection.session)
            .and_then(|session| session.agent)
            .ok_or_else(|| error(STATUS_INTERNAL, "the calling session has no agent".into()))?;
        host.call(
            catalog_reader::AUTHORIZE_AGENT_RUN,
            Packet::new(h::AuthorizeAgentRunRequest {
                session: session.clone(),
                caller,
                agent: agent.into(),
            }),
        )
        .await?;
        let outcome = host
            .call(
                turn_runner::SPAWN_SESSION_AND_RUN,
                Packet::new(h::SpawnSessionAndRunRequest {
                    parent: Some(session),
                    agent: agent.into(),
                    title: Some(title),
                    prompt,
                    ..Default::default()
                }),
            )
            .await?
            .message;
        Ok(ToolOutput {
            bytes: json!({
                "child_session_id": outcome.session,
                "output_text": outcome.output_text,
                "error": outcome.error,
            })
            .to_string()
            .into_bytes(),
            opaque: false,
            notices: w::NoticesPolicy::Unspecified,
        })
    }
}

fn error(code: u32, message: String) -> CallError {
    CallError {
        code,
        message,
        detail: Vec::new(),
    }
}

hya_bus::export_native_bundle_v3!(MiniAgents, id = "example/mini-agents", version = "0.2.7");

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registration_matches_the_declared_tool() -> Result<(), serde_json::Error> {
        let descriptor: Value = serde_json::from_str(include_str!("../../tools/task.json"))?;
        assert_eq!(descriptor["name"], "task");
        assert_eq!(descriptor["description"], DESCRIPTION);
        assert_eq!(descriptor["permission"], "task");
        assert_eq!(
            descriptor["parameters"]["required"],
            json!(["description", "prompt"])
        );
        Ok(())
    }
    #[tokio::test]
    async fn task_returns_the_childs_result_after_scoped_authorization() -> Result<(), CallError> {
        use hya_bus::conversion::json as attach_json;
        use hya_bus::test_host::TestHost;

        let host = TestHost::new("example/mini-agents");
        host.script(
            tool_host::APPLY_EFFECTS,
            Ok(Packet::new(h::ApplyEffectsResponse {
                completions: vec![h::EffectCompletion {
                    effect_id: 1,
                    outcome: Some(h::effect_completion::Outcome::Permission(
                        w::PermissionOutcome {
                            decision: w::PermissionDecision::AllowOnce as i32,
                            feedback: None,
                            expires_after: None,
                        },
                    )),
                }],
            })),
        )?;
        host.script(
            session_store::READ_PROJECTION,
            Ok(Packet::new(h::ReadProjectionResponse {
                projection: Some(h::ProjectionView {
                    session: Some(h::SessionSummary {
                        agent: Some("parent-agent".into()),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
            })),
        )?;
        host.script(catalog_reader::AUTHORIZE_AGENT_RUN, Ok(Packet::default()))?;
        host.script(
            turn_runner::SPAWN_SESSION_AND_RUN,
            Ok(Packet::new(h::TurnOutcome {
                session: "child-session".into(),
                output_text: "child answer".into(),
                ..Default::default()
            })),
        )?;
        let mut packet = Packet::new(b::ToolBatchItem {
            context: Some(b::ToolCallContext {
                session: "parent-session".into(),
                ..Default::default()
            }),
            ..Default::default()
        });
        let args = attach_json(
            &mut packet,
            &json!({
                "description": "Child task",
                "prompt": "Answer the question",
            }),
        )?;
        packet.message.call = Some(w::ToolInvocation {
            arguments: Some(args),
            ..Default::default()
        });
        let result = TaskTool
            .execute(
                &host.context(),
                1,
                ToolRequest {
                    message: packet.message,
                    attachments: &packet.attachments,
                },
            )
            .await?;
        let body: Value = serde_json::from_slice(&result.bytes)
            .map_err(|err| error(STATUS_INTERNAL, err.to_string()))?;
        assert_eq!(body["child_session_id"], "child-session");
        assert_eq!(body["output_text"], "child answer");
        Ok(())
    }
}
