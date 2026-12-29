//! Folds `review_recorded` events into the per-turn breaker and counters.

use std::sync::Arc;

use hya_auto_review_core::breaker::{Breaker, BreakerInput};
use hya_bundle_native_v3::error;
use hya_bus::reducer::{Fold, Reducer};
use hya_bus::status::{STATUS_INTERNAL, STATUS_INVALID_ARGUMENT};
use hya_bus::{CallContext, CallError, Envelope, Event, SessionId, wire};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{BUNDLE_ID, REVIEW_RECORDED};

/// State folded under `Projection::extensions["hya/auto-review"]`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AutoReviewState {
    /// Turn the breaker belongs to: the id of the latest user message.
    #[serde(default)]
    pub turn_key: String,
    /// Breaker for that turn.
    #[serde(default)]
    pub breaker: Breaker,
    /// Session totals by route.
    #[serde(default)]
    pub totals: Totals,
}

/// Session-wide counters, for status displays and evaluation.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Totals {
    /// Calls allowed by the fast path.
    pub fast_path: u64,
    /// Calls the router denied without review.
    pub routed_denials: u64,
    /// Calls left to a person.
    pub human_only: u64,
    /// Reviews that allowed.
    pub allowed: u64,
    /// Reviews that denied.
    pub denied: u64,
    /// Reviews that failed or timed out.
    pub failed: u64,
    /// Turns the breaker interrupted.
    pub interrupted_turns: u64,
}

impl AutoReviewState {
    /// Breaker for `turn_key`; a new turn starts from zero.
    pub fn breaker_for(&self, turn_key: &str) -> Breaker {
        if self.turn_key == turn_key {
            self.breaker.clone()
        } else {
            Breaker::default()
        }
    }

    fn fold(&mut self, payload: &Value) {
        // If the transcript was unavailable, the rejection has no turn ID.
        // Keep the existing breaker until a known new turn arrives.
        if let Some(turn) = payload["turn_key"].as_str()
            && turn != self.turn_key
        {
            self.turn_key = turn.to_owned();
            self.breaker = Breaker::default();
        }
        match payload["route"].as_str() {
            Some("fast_path") => self.totals.fast_path += 1,
            Some("deny") => self.totals.routed_denials += 1,
            Some("human_only") => self.totals.human_only += 1,
            _ => {}
        }
        let Some(input) = payload
            .get("breaker_input")
            .and_then(|v| serde_json::from_value::<BreakerInput>(v.clone()).ok())
        else {
            return;
        };
        match input {
            BreakerInput::Allowed => self.totals.allowed += 1,
            BreakerInput::Denied => self.totals.denied += 1,
            BreakerInput::Failed => self.totals.failed += 1,
        }
        if self.breaker.apply(input).is_some() {
            self.totals.interrupted_turns += 1;
        }
    }
}

/// Immutable reducer for `hya/auto-review` extension events.
#[derive(Clone, Copy, Debug, Default)]
pub struct AutoReviewReducer;

impl Reducer for AutoReviewReducer {
    type State = AutoReviewState;

    fn init(
        &self,
        _: u64,
        _: SessionId,
        snapshot: Option<Value>,
    ) -> Result<Self::State, CallError> {
        snapshot
            .map(serde_json::from_value)
            .transpose()
            .map(Option::unwrap_or_default)
            .map_err(|err| error(STATUS_INVALID_ARGUMENT, err.to_string()))
    }

    fn apply(
        &self,
        _: u64,
        base: Arc<Self::State>,
        events: &[Envelope],
    ) -> Result<Fold<Self::State>, CallError> {
        let mut next: Option<AutoReviewState> = None;
        for envelope in events {
            let Event::Extension {
                bundle,
                kind,
                payload,
                ..
            } = &envelope.event
            else {
                continue;
            };
            if bundle != BUNDLE_ID || kind != REVIEW_RECORDED {
                continue;
            }
            next.get_or_insert_with(|| (*base).clone()).fold(payload);
        }
        Ok(Fold {
            state: next.filter(|state| state != base.as_ref()),
            tool_output_overrides: Vec::new(),
        })
    }

    fn retained_bytes(&self, state: &Self::State) -> u64 {
        (std::mem::size_of::<Self::State>()
            + state.turn_key.capacity()
            + state.breaker.window.len()) as u64
    }

    fn read(
        &self,
        state: &Self::State,
        fields: Option<&wire::FieldMask>,
    ) -> Result<Value, CallError> {
        let mut view =
            serde_json::to_value(state).map_err(|err| error(STATUS_INTERNAL, err.to_string()))?;
        if let Some(fields) = fields
            && !fields.paths.is_empty()
            && let Some(object) = view.as_object_mut()
        {
            object.retain(|key, _| fields.paths.contains(key));
        }
        Ok(view)
    }
}

/// Use one projection for both the current model and the per-turn breaker.
pub async fn read(
    cx: &CallContext<'_>,
    session: SessionId,
) -> Result<(AutoReviewState, Option<hya_bus::ModelRef>), CallError> {
    let mut projection =
        hya_bundle_native_v3::session::extension_projection(cx, session, &[]).await?;
    let state = projection
        .extensions
        .remove(BUNDLE_ID)
        .filter(|v| !v.is_null())
        .map(serde_json::from_value)
        .transpose()
        .map_err(|err| error(STATUS_INTERNAL, err.to_string()))?
        .unwrap_or_default();
    Ok((state, projection.session.model))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn breaker_resets_on_a_new_turn_and_counts_routes() {
        let mut state = AutoReviewState::default();
        for _ in 0..3 {
            state.fold(&json!({"turn_key": "m1", "route": "review", "breaker_input": "denied"}));
        }
        assert!(state.breaker.tripped.is_some());
        assert_eq!(state.totals.interrupted_turns, 1);
        state.fold(&json!({"route": "deny", "rule": "unavailable_session"}));
        assert_eq!(state.totals.routed_denials, 1);
        assert!(state.breaker_for("m1").tripped.is_some());
        assert!(state.breaker_for("m2").tripped.is_none());
        state.fold(&json!({"turn_key": "m2", "route": "fast_path"}));
        assert_eq!(state.breaker, Breaker::default());
        assert_eq!(state.totals.fast_path, 1);
        assert_eq!(state.totals.denied, 3);
    }
}
