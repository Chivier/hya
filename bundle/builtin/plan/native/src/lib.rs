//! Interactive plan approval tool and its visibility hook.

use hya_bus::dispatch::{
    bundle::{hook, tool},
    host::tool_host,
};
use hya_bus::status::{STATUS_FAILED_PRECONDITION, STATUS_INTERNAL, STATUS_INVALID_ARGUMENT};
use hya_bus::tools::{Tool, ToolOutput, ToolRequest, Tools};
use hya_bus::wire::{self as w, bundle as b, handshake as hs, host as h};
use hya_bus::{AttachmentData, BundleAuthor, CallContext, CallError, Packet, Router};
use serde_json::json;

const NAME: &str = "plan_exit";

struct Plan(Tools<PlanExit>);

impl BundleAuthor for Plan {
    fn new() -> Self {
        Self(Tools::new(PlanExit))
    }

    fn describe(&self) -> hs::DescribeResponse {
        use hs::registration::Descriptor;
        hs::DescribeResponse {
            concurrency: hs::Concurrency::Concurrent as i32,
            requires: vec![hs::InterfaceRequirement {
                interface: "hya.native.v3.host.ToolHost".into(),
                min_revision: 1,
                min_host_release: None,
            }],
            registrations: vec![
                hs::Registration {
                    handle: 1,
                    interface_id: tool::ID,
                    descriptor: Some(Descriptor::Tool(b::ToolRegistration {
                        schema: Some(w::ToolSchema {
                            name: NAME.into(),
                            description: "Exit plan mode after asking the user to approve switching to build mode.".into(),
                            ..Default::default()
                        }),
                        conduit_completions: true,
                        ..Default::default()
                    })),
                },
                hs::Registration {
                    handle: 2,
                    interface_id: hook::ID,
                    descriptor: Some(Descriptor::Hook(b::HookRegistration {
                        interests: vec![b::HookInterest {
                            point: b::HookPoint::ToolVisibility as i32,
                            mode: b::HookMode::Intercept as i32,
                            ..Default::default()
                        }],
                        ..Default::default()
                    })),
                },
            ],
            ..Default::default()
        }
    }

    fn route(router: &mut Router<Self>) {
        Tools::register(router, |bundle| &bundle.0);
        hya_bus::register_interface!(router, hook);
    }
}

struct PlanExit;

impl Tool for PlanExit {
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
        if request
            .message
            .context
            .is_none_or(|ctx| ctx.session.is_empty())
        {
            return Err(CallError {
                code: STATUS_INVALID_ARGUMENT,
                message: "plan_exit requires a session".into(),
                detail: Vec::new(),
            });
        }
        let response = context.host().call(tool_host::APPLY_EFFECTS, Packet::new(h::ApplyEffectsRequest {
            effects: vec![h::ToolEffect {
                effect_id: 1,
                effect: Some(h::tool_effect::Effect::Ask(h::AskQuestions {
                    questions: vec![h::Question {
                        question: "Plan at current plan is complete. Would you like to switch to the build agent and start implementing?".into(),
                        header: "Plan approval".into(),
                        options: ["Yes", "No"].map(|label| h::QuestionOption {
                            label: label.into(),
                            description: String::new(),
                        }).into(),
                        allow_custom: Some(false),
                        ..Default::default()
                    }],
                })),
            }],
        })).await?;
        let answers = match response
            .message
            .completions
            .into_iter()
            .next()
            .and_then(|c| c.outcome)
        {
            Some(h::effect_completion::Outcome::Answers(answers)) => answers,
            Some(h::effect_completion::Outcome::Error(error)) => {
                return Err(CallError {
                    code: error.code,
                    message: error.message,
                    detail: Vec::new(),
                });
            }
            _ => return Err(STATUS_INTERNAL.into()),
        };
        if !matches!(answers.answers.first().and_then(|a| a.answer.as_ref()),
            Some(h::question_answer::Answer::Selected(options)) if options.indices == [0])
        {
            return Err(CallError {
                code: STATUS_FAILED_PRECONDITION,
                message: "plan exit rejected by user".into(),
                detail: Vec::new(),
            });
        }
        Ok(ToolOutput {
            bytes: json!({
                "title": "Switching to build agent",
                "output": "User approved switching to build agent. Wait for further instructions.",
                "metadata": {},
            })
            .to_string()
            .into_bytes(),
            opaque: false,
            notices: w::NoticesPolicy::Unspecified,
        })
    }
}

impl hook::Handler<CallContext<'_>, AttachmentData> for Plan {
    async fn intercept(
        &self,
        _: &CallContext<'_>,
        request: Packet<b::InterceptRequest, AttachmentData>,
    ) -> Result<Packet<b::InterceptResponse, AttachmentData>, CallError> {
        let outcome = match request.message.input {
            Some(b::intercept_request::Input::Visibility(input)) if !input.interactive => Some(
                b::intercept_response::Outcome::Visibility(b::VisibilityOutcome {
                    decision: b::VisibilityDecision::Hide as i32,
                    tools: vec![NAME.into()],
                }),
            ),
            _ => None,
        };
        Ok(Packet::new(b::InterceptResponse {
            outcome,
            ..Default::default()
        }))
    }
}

hya_bus::export_native_bundle_v3!(Plan, id = "hya/plan", version = "0.2.6");

#[cfg(test)]
mod tests {
    use super::*;
    use hook::Handler;
    use hya_bus::test_host::TestHost;

    #[tokio::test]
    async fn approval_uses_the_scoped_question_effect() -> Result<(), CallError> {
        let host = TestHost::new("hya/plan");
        for index in [0, 1] {
            host.script(
                tool_host::APPLY_EFFECTS,
                Ok(Packet::new(h::ApplyEffectsResponse {
                    completions: vec![h::EffectCompletion {
                        effect_id: 1,
                        outcome: Some(h::effect_completion::Outcome::Answers(h::Answers {
                            answers: vec![h::QuestionAnswer {
                                answer: Some(h::question_answer::Answer::Selected(
                                    h::SelectedOptions {
                                        indices: vec![index],
                                    },
                                )),
                            }],
                        })),
                    }],
                })),
            )?;
            let result = PlanExit
                .execute(
                    &host.context(),
                    1,
                    ToolRequest {
                        message: b::ToolBatchItem {
                            context: Some(b::ToolCallContext {
                                session: "test-session".into(),
                                ..Default::default()
                            }),
                            ..Default::default()
                        },
                        attachments: &[],
                    },
                )
                .await;
            if index == 0 {
                let output: serde_json::Value =
                    serde_json::from_slice(&result?.bytes).map_err(|_| STATUS_INTERNAL)?;
                assert_eq!(output["title"], "Switching to build agent");
            } else {
                assert!(matches!(result, Err(error) if error.message.contains("rejected")));
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn hides_plan_exit_in_noninteractive_turns() -> Result<(), CallError> {
        let host = TestHost::new("hya/plan");
        let plan = Plan::new();
        for interactive in [true, false] {
            let reply = plan
                .intercept(
                    &host.context(),
                    Packet::new(b::InterceptRequest {
                        input: Some(b::intercept_request::Input::Visibility(
                            b::ToolVisibilityInput {
                                interactive,
                                ..Default::default()
                            },
                        )),
                        ..Default::default()
                    }),
                )
                .await?;
            if interactive {
                assert!(reply.message.outcome.is_none());
            } else {
                assert!(matches!(reply.message.outcome,
                    Some(b::intercept_response::Outcome::Visibility(outcome))
                    if outcome.tools == [NAME] && outcome.decision == b::VisibilityDecision::Hide as i32));
            }
        }
        Ok(())
    }
}
