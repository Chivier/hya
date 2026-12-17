//! Pin existing hook JSON before generating the cross-language contract.
#![allow(clippy::unwrap_used, clippy::expect_used)]
use hya_backend::plugin::messages::*;
use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;

fn roundtrip<T: Serialize + DeserializeOwned>(value: &Value) {
    let decoded: T = serde_json::from_value(value.clone()).unwrap();
    assert_eq!(serde_json::to_value(decoded).unwrap(), *value);
}

fn every_hook_keeps_its_wire_shape() {
    let fixtures: Value =
        serde_json::from_str(include_str!("../../../../../tests/fixtures/hook-wire.json")).unwrap();
    for (name, fixture) in fixtures.as_object().unwrap() {
        let hook = HookName::from_wire(name).unwrap();
        assert_eq!(serde_json::to_value(hook).unwrap(), *name);
        assert_eq!(hook.as_str(), name);
        macro_rules! check {
            ($params:ty, $reply:ty) => {{
                roundtrip::<$params>(&fixture["params"]);
                if let Some(others) = fixture.get("other_params") {
                    for params in others.as_array().unwrap() {
                        roundtrip::<$params>(params);
                    }
                }
                for reply in fixture["replies"].as_array().unwrap() {
                    roundtrip::<$reply>(reply);
                }
            }};
        }
        match hook {
            HookName::Event => check!(EventNotificationParams, Value),
            HookName::CommandExecuteBefore => {
                check!(CommandExecuteBeforeParams, CommandBeforeOutcomeWire)
            }
            HookName::TextComplete => check!(TextCompleteParams, TextCompleteOutcomeWire),
            HookName::MessageUserBefore => {
                check!(MessageUserBeforeParams, MessageUserBeforeOutcomeWire)
            }
            HookName::ChatParams => check!(ChatParamsParams, ChatParamsOutcomeWire),
            HookName::ToolExecuteBefore => check!(ToolExecuteBeforeParams, ToolBeforeOutcomeWire),
            HookName::ToolExecuteAfter => check!(ToolExecuteAfterParams, ToolAfterOutcomeWire),
            HookName::PermissionAsk => check!(PermissionAskParams, PermissionOutcomeWire),
            HookName::PermissionApprove => check!(PermissionApproveParams, PermissionOutcomeWire),
            HookName::CompactionBefore => {
                check!(CompactionBeforeParams, CompactionBeforeOutcomeWire)
            }
            HookName::CompactionAfter => check!(CompactionAfterParams, Value),
            HookName::SessionStart | HookName::SessionEnd => check!(SessionLifecycleParams, Value),
            HookName::ModelFallback => check!(ModelFallbackParams, ModelFallbackOutcomeWire),
        }
    }
    assert_eq!(fixtures.as_object().unwrap().len(), HookName::ALL.len());
}

fn bundle_declared_hook_points_are_registered_by_name() {
    let declared: HookRegistration =
        serde_json::from_value(serde_json::json!({ "name": "hya/goal:evaluate" })).unwrap();
    assert_eq!(declared.name, HookId::Declared("hya/goal:evaluate".into()));
    assert_eq!(declared.name.method(), "hook/hya/goal:evaluate");
    let core: HookRegistration =
        serde_json::from_value(serde_json::json!({ "name": "chat.params" })).unwrap();
    assert_eq!(core.name, HookId::Core(HookName::ChatParams));
    for unknown in ["goal.evaluate", ":point", "bundle:"] {
        assert!(
            serde_json::from_value::<HookRegistration>(serde_json::json!({ "name": unknown }))
                .is_err(),
            "{unknown}"
        );
    }
}

fn legacy_chat_params_request_normalizes_to_current_patch() {
    use serde_json::json;

    let legacy = json!({
        "outcome": "continue",
        "request": {
            "model": "routed/echo", "system": "rewritten", "temperature": 0.5,
            "reasoning": "low", "headers": {"x-test": "live"},
            "reasoning_effort": "medium", "extra": {}, "old_extension": true, "top_p": null,
            "messages": [], "tools": []
        }
    });
    let current = json!({
        "outcome": "continue",
        "patch": {
            "model": "routed/echo", "system": "rewritten", "temperature": 0.5,
            "reasoning_effort": "low", "extra": {"x-test": "live"},
            "messages": [], "tools": []
        }
    });
    let decoded = serde_json::from_value::<ChatParamsOutcomeWire>(legacy).unwrap();
    assert_eq!(decoded, serde_json::from_value(current.clone()).unwrap());
    assert_eq!(serde_json::to_value(decoded).unwrap(), current);
}

#[test]
fn hook_wire_golden_declared_and_legacy_chat_params() {
    every_hook_keeps_its_wire_shape();
    bundle_declared_hook_points_are_registered_by_name();
    legacy_chat_params_request_normalizes_to_current_patch();
}

#[test]
fn legacy_chat_params_rejects_top_p_with_temperature() {
    let reply = serde_json::json!({
        "outcome": "continue",
        "request": { "top_p": 0.25, "temperature": 0.5 }
    });
    let err = serde_json::from_value::<ChatParamsOutcomeWire>(reply).unwrap_err();
    assert!(err.to_string().contains("top_p"), "{err}");
}
