//! Claims inbound `!` commands as user-owned Bash calls. The host executes
//! these calls and owns their background-job supervision and shutdown drain.

use hya_bus::conversion::json as attach_json;
use hya_bus::dispatch::bundle::hook;
use hya_bus::serde_json::json;
use hya_bus::wire::{self as w, bundle as b, handshake as hs};
use hya_bus::{AttachmentData, BundleAuthor, CallContext, CallError, Packet, Router};

struct DirectShell;

impl BundleAuthor for DirectShell {
    fn new() -> Self {
        Self
    }

    fn describe(&self) -> hs::DescribeResponse {
        hs::DescribeResponse {
            concurrency: hs::Concurrency::Concurrent as i32,
            registrations: vec![hs::Registration {
                handle: 1,
                interface_id: hook::ID,
                descriptor: Some(hs::registration::Descriptor::Hook(b::HookRegistration {
                    interests: vec![b::HookInterest {
                        point: b::HookPoint::CommandExecuteBefore as i32,
                        mode: b::HookMode::Intercept as i32,
                        ..Default::default()
                    }],
                    ..Default::default()
                })),
            }],
            ..Default::default()
        }
    }

    fn route(router: &mut Router<Self>) {
        hya_bus::register_interface!(router, hook);
    }
}

impl hook::Handler<CallContext<'_>, AttachmentData> for DirectShell {
    async fn intercept(
        &self,
        _: &CallContext<'_>,
        request: Packet<b::InterceptRequest, AttachmentData>,
    ) -> Result<Packet<b::InterceptResponse, AttachmentData>, CallError> {
        let mut reply = Packet::default();
        if let Some(b::intercept_request::Input::Command(input)) = request.message.input
            && input.command == "!"
        {
            let arguments = attach_json(&mut reply, &json!({"command": input.text}))?;
            reply.message = b::InterceptResponse {
                outcome: Some(b::intercept_response::Outcome::Command(b::CommandOutcome {
                    decision: Some(b::command_outcome::Decision::ExecuteUserTool(
                        w::ToolInvocation {
                            tool: "bash".into(),
                            arguments: Some(arguments),
                            ..Default::default()
                        },
                    )),
                })),
                ..Default::default()
            };
        }
        Ok(reply)
    }
}

hya_bus::export_native_bundle_v3!(DirectShell, id = "hya/direct-shell", version = "0.2.8");

#[cfg(test)]
mod tests {
    use super::*;
    use hook::Handler;
    use hya_bus::conversion::decode_body;
    use hya_bus::test_host::TestHost;

    #[tokio::test]
    async fn only_bang_claims_a_bash_call() -> Result<(), CallError> {
        let host = TestHost::new("hya/direct-shell");
        for command in ["review", "!"] {
            let reply = DirectShell
                .intercept(
                    &host.context(),
                    Packet::new(b::InterceptRequest {
                        input: Some(b::intercept_request::Input::Command(b::CommandInput {
                            command: command.into(),
                            text: "git status".into(),
                            ..Default::default()
                        })),
                        ..Default::default()
                    }),
                )
                .await?;
            if command == "!" {
                let Some(b::intercept_response::Outcome::Command(b::CommandOutcome {
                    decision: Some(b::command_outcome::Decision::ExecuteUserTool(call)),
                })) = &reply.message.outcome
                else {
                    panic!("expected a user tool call");
                };
                assert_eq!(call.tool, "bash");
                assert_eq!(
                    decode_body(&reply, &call.arguments)?,
                    Some(json!({"command": "git status"}))
                );
            } else {
                assert!(reply.message.outcome.is_none());
            }
        }
        Ok(())
    }
}
