//! Interactive question behavior.

use std::path::PathBuf;

use hya_bus::dispatch::host::tool_host;
use hya_bus::status::STATUS_UNAVAILABLE;
use hya_bus::wire::{self as w, host as h};
use hya_bus::{Packet, ToolError};
use serde_json::json;

use super::{coding_extras_registry, common::ctx_with};

#[tokio::test]
async fn ask_user_batch_multiselect_cancel_errors() -> Result<(), Box<dyn std::error::Error>> {
    use h::question_answer::Answer;
    let ask = coding_extras_registry()
        .get("ask_user")
        .ok_or("missing ask_user registration")?;
    let ctx = ctx_with(vec![], PathBuf::from("."));
    let script = |answers: Vec<Answer>| {
        ctx.host.script(
            tool_host::APPLY_EFFECTS,
            Ok(Packet::new(h::ApplyEffectsResponse {
                completions: vec![h::EffectCompletion {
                    effect_id: 1,
                    outcome: Some(h::effect_completion::Outcome::Answers(h::Answers {
                        answers: answers
                            .into_iter()
                            .map(|answer| h::QuestionAnswer {
                                answer: Some(answer),
                            })
                            .collect(),
                    })),
                }],
            })),
        )
    };
    script(vec![
        Answer::Selected(h::SelectedOptions { indices: vec![1] }),
        Answer::FreeText("codex/todo".into()),
    ])?;
    let out = ask
        .execute(
            &ctx,
            json!({
                "questions": [
                    { "question": "Pick a color", "header": "Color", "options": [
                        { "label": "red", "description": "Warm" },
                        { "label": "green", "description": "Calm" }
                    ]},
                    { "question": "Branch name?", "header": "Branch", "options": [] }
                ]
            }),
        )
        .await
        .map_err(|e| format!("batched question outcome: {e:?}"))?;
    assert_eq!(out["title"], "Asked 2 questions");
    assert_eq!(out["metadata"]["answers"][0]["answer"], json!(["green"]));
    assert_eq!(
        out["metadata"]["answers"][1]["answer"],
        json!(["codex/todo"])
    );

    let multi = json!({
        "questions": [{
            "question": "Pick colors", "header": "Color", "multiple": true, "allow_custom": false,
            "options": [
                { "label": "red", "description": "Warm" },
                { "label": "green", "description": "Calm" },
                { "label": "blue", "description": "Cool" }
            ]
        }]
    });
    script(vec![Answer::Selected(h::SelectedOptions {
        indices: vec![0, 2],
    })])?;
    let out = ask
        .execute(&ctx, multi.clone())
        .await
        .map_err(|e| format!("multiple selections: {e:?}"))?;
    assert_eq!(
        out["metadata"]["answers"][0]["answer"],
        json!(["red", "blue"])
    );

    script(vec![Answer::Cancelled(w::Empty {})])?;
    assert!(matches!(
        ask.execute(&ctx, multi.clone()).await,
        Err(ToolError::Cancelled)
    ));
    ctx.host
        .script(tool_host::APPLY_EFFECTS, Err(STATUS_UNAVAILABLE.into()))?;
    assert!(
        matches!(ask.execute(&ctx, multi).await, Err(ToolError::Other(message)) if message.contains("unavailable"))
    );
    assert!(matches!(
        ask.execute(&ctx, json!({ "questions": [{ "question": "q", "header": "h", "options": [{ "label": "red" }] }] })).await,
        Err(ToolError::Input(message)) if message.contains("description")
    ));
    Ok(())
}
