//! Merged `ask_user` tool: batch structured questions over the
//! the native host's interaction plane, with structured per-question
//! answers and explicit cancellation. The legacy `question` spelling stays
//! dispatchable as a hidden registry alias (same batch input shape).

use hya_bundle_native_v3::obj_schema;
use hya_bus::ToolSchema;
use serde::Deserialize;
use serde_json::{Value, json};

use hya_bundle_native_v3::ToolContext;
use hya_bundle_native_v3::{apply_effect, effect_request};
use hya_bus::ToolError;
use hya_bus::wire::host::{self as h, question_answer::Answer as QuestionAnswer};

pub(crate) struct AskUserTool;

#[derive(Deserialize)]
struct AskUserInput {
    questions: Vec<QuestionInput>,
}

#[derive(Deserialize)]
struct QuestionInput {
    question: String,
    header: String,
    #[serde(default)]
    options: Vec<QuestionOptionInput>,
    #[serde(default)]
    multiple: bool,
    /// Whether a custom write-in answer is accepted for select questions.
    /// Legacy `question` calls may spell this `custom`.
    #[serde(default, alias = "custom")]
    allow_custom: Option<bool>,
    /// Default free-text answer (used when no options are given).
    #[serde(default)]
    default: Option<String>,
}

#[derive(Clone, Deserialize)]
struct QuestionOptionInput {
    label: String,
    description: String,
}

impl AskUserTool {
    pub(crate) fn schema(&self) -> ToolSchema {
        obj_schema(
            "ask_user",
            "Ask the user one or more questions and wait for their answers. Each question needs a short header; give options with label+description for a choice (multiple for multi-select, allow_custom to permit write-ins), or omit options for free text.",
            json!({
                "questions": {
                    "type": "array",
                    "minItems": 1,
                    "items": {
                        "type": "object",
                        "properties": {
                            "question": { "type": "string" },
                            "header": { "type": "string" },
                            "options": {
                                "type": "array",
                                "items": {
                                    "type": "object",
                                    "properties": {
                                        "label": { "type": "string" },
                                        "description": { "type": "string" }
                                    },
                                    "required": ["label", "description"]
                                }
                            },
                            "multiple": { "type": "boolean" },
                            "allow_custom": { "type": "boolean" },
                            "default": { "type": "string" }
                        },
                        "required": ["question", "header"]
                    }
                }
            }),
            &["questions"],
        )
    }

    pub(crate) async fn execute(
        &self,
        ctx: &ToolContext<'_, '_>,
        input: Value,
    ) -> Result<Value, ToolError> {
        let input: AskUserInput =
            serde_json::from_value(input).map_err(|e| ToolError::Input(e.to_string()))?;
        let prompts = input
            .questions
            .iter()
            .map(question_prompt)
            .collect::<Vec<_>>();
        let reply = apply_effect(
            ctx.host,
            effect_request(h::tool_effect::Effect::Ask(h::AskQuestions {
                questions: prompts,
            })),
        )
        .await
        .map_err(|err| {
            if err.code == hya_bus::status::STATUS_CANCELLED {
                ToolError::Cancelled
            } else {
                ToolError::Other(format!("ask_user unavailable: {}", err.message))
            }
        })?;
        let h::effect_completion::Outcome::Answers(raw_answers) = reply.message else {
            return Err(ToolError::Other("host returned an invalid answer".into()));
        };
        let answers = input
            .questions
            .iter()
            .zip(raw_answers.answers)
            .map(|(question, answer)| answer_entry(question, answer.answer))
            .collect::<Vec<_>>();
        if answers.iter().any(|answer| answer.cancelled) {
            return Err(ToolError::Cancelled);
        }

        let formatted = answers
            .iter()
            .map(|entry| {
                let answer = if entry.answer.is_empty() {
                    "Unanswered".to_string()
                } else {
                    entry.answer.join(", ")
                };
                format!("\"{}\"=\"{answer}\"", entry.question)
            })
            .collect::<Vec<_>>()
            .join(", ");

        let metadata_answers: Vec<Value> = answers
            .iter()
            .map(|entry| {
                json!({
                    "question": entry.question,
                    "answer": entry.answer,
                    "cancelled": entry.cancelled,
                })
            })
            .collect();

        Ok(json!({
            "title": format!(
                "Asked {} question{}",
                answers.len(),
                if answers.len() > 1 { "s" } else { "" }
            ),
            "output": format!(
                "User has answered your questions: {formatted}. You can now continue with the user's answers in mind."
            ),
            "metadata": { "answers": metadata_answers },
        }))
    }
}

struct AnswerEntry {
    question: String,
    answer: Vec<String>,
    cancelled: bool,
}

fn answer_entry(question: &QuestionInput, answer: Option<QuestionAnswer>) -> AnswerEntry {
    let labels = option_labels(question);
    let (answer, cancelled) = match answer {
        Some(QuestionAnswer::Selected(options)) => (
            options
                .indices
                .into_iter()
                .filter_map(|index| labels.get(index as usize).cloned())
                .collect(),
            false,
        ),
        Some(QuestionAnswer::FreeText(text)) if !text.is_empty() => (vec![text], false),
        _ => (Vec::new(), true),
    };
    AnswerEntry {
        question: question.question.clone(),
        answer,
        cancelled,
    }
}

fn question_prompt(question: &QuestionInput) -> h::Question {
    h::Question {
        question: question.question.clone(),
        header: question.header.clone(),
        options: question
            .options
            .iter()
            .map(|option| h::QuestionOption {
                label: option.label.clone(),
                description: option.description.clone(),
            })
            .collect(),
        multiple: question.multiple,
        allow_custom: Some(question.allow_custom.unwrap_or(true)),
        default_text: question.default.clone(),
    }
}

fn option_labels(question: &QuestionInput) -> Vec<String> {
    question
        .options
        .iter()
        .map(|option| option.label.clone())
        .collect()
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::AskUserTool;
    use serde_json::Value;

    /// The host sends the descriptor, not `schema()`, to providers.
    #[test]
    fn descriptor_items_match_schema() {
        let descriptor: Value =
            serde_json::from_str(include_str!("../../../tools/ask_user.json")).unwrap();
        let schema = AskUserTool.schema().input_schema;
        let items = &descriptor["parameters"]["properties"]["questions"]["items"];
        assert!(items.is_object());
        assert_eq!(items, &schema["properties"]["questions"]["items"]);
    }
}
