//! Immutable reducer for `hya/compaction` `Event::Extension` records.

use std::collections::BTreeMap;

use std::sync::Arc;

use hya_bundle_native_v3::error;
use hya_bus::reducer::{Fold, Reducer, ToolOutputOverride};
use hya_bus::status::{STATUS_INTERNAL, STATUS_INVALID_ARGUMENT};
use hya_bus::{CallError, Envelope, Event, SessionId, wire};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::events::{CompactionEvent, ContextStatusProjection, EvictedPart};

/// Compact, deterministic state folded under `Projection::extensions["hya/compaction"]`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompactionReducerState {
    /// Latest window-occupancy report from `context_status`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_status: Option<ContextStatusProjection>,
    /// Evicted tool part notices keyed by `PartId` string.
    #[serde(default, skip_serializing_if = "notices_empty")]
    pub evicted_parts: Arc<BTreeMap<String, String>>,
    /// Latest `context_evicted` pass summary, when any eviction occurred.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_eviction: Option<LastEvictionSummary>,
}

fn notices_empty(map: &BTreeMap<String, String>) -> bool {
    map.is_empty()
}

/// Summary metrics of the most recent `context_evicted` event.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LastEvictionSummary {
    /// Number of tool outputs evicted in this pass.
    pub evicted_parts: u32,
    /// Estimated token occupancy before eviction.
    pub tokens_before: u64,
    /// Estimated token occupancy after eviction.
    pub tokens_after: u64,
    /// Compaction threshold active during eviction.
    pub threshold: u64,
}

/// Immutable reducer folding `hya/compaction` `Event::Extension` records.
#[derive(Clone, Copy, Debug, Default)]
pub struct CompactionProjectionReducer;

impl Reducer for CompactionProjectionReducer {
    type State = CompactionReducerState;

    fn init(
        &self,
        _: u64,
        _: SessionId,
        snapshot: Option<Value>,
    ) -> Result<Self::State, CallError> {
        snapshot
            .map(serde_json::from_value)
            .transpose()
            .map(|state| state.unwrap_or_default())
            .map_err(|err| error(STATUS_INVALID_ARGUMENT, err.to_string()))
    }

    fn apply(
        &self,
        _: u64,
        base: Arc<Self::State>,
        events: &[Envelope],
    ) -> Result<Fold<Self::State>, CallError> {
        let mut next = None;
        let mut tool_output_overrides = Vec::new();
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
            let Some(event) = CompactionEvent::from_parts(bundle, kind, payload) else {
                continue;
            };
            let state = next.get_or_insert_with(|| (*base).clone());
            match event {
                CompactionEvent::ContextStatus(status) => state.context_status = Some(status),
                CompactionEvent::ContextEvicted(evicted) => {
                    if !evicted.parts.is_empty() {
                        let notices = Arc::make_mut(&mut state.evicted_parts);
                        for EvictedPart { part, notice } in evicted.parts {
                            let part_id = part.to_string();
                            notices.insert(part_id.clone(), notice.clone());
                            tool_output_overrides.push(ToolOutputOverride {
                                part_id,
                                output: notice,
                            });
                        }
                    }
                    state.last_eviction = Some(LastEvictionSummary {
                        evicted_parts: evicted.evicted_parts,
                        tokens_before: evicted.tokens_before,
                        tokens_after: evicted.tokens_after,
                        threshold: evicted.threshold,
                    });
                }
            }
        }
        Ok(Fold {
            state: next.filter(|state| state != base.as_ref()),
            tool_output_overrides,
        })
    }

    fn retained_bytes(&self, state: &Self::State) -> u64 {
        (std::mem::size_of::<Self::State>()
            + std::mem::size_of::<BTreeMap<String, String>>()
            + state
                .evicted_parts
                .iter()
                .map(|(id, notice)| {
                    std::mem::size_of::<(String, String)>() + id.capacity() + notice.capacity()
                })
                .sum::<usize>()) as u64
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

#[cfg(test)]
#[tokio::test]
async fn replay_matches_v2_snapshot_and_override_bytes() -> Result<(), CallError> {
    hya_bundle_native_v3::replay::assert_v2_replay(
        "hya/compaction",
        CompactionProjectionReducer,
        include_str!("../tests/fixtures/v2_replay.json"),
    )
    .await
}
