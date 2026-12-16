//! Declared effect classes and selectors for contributed tools.

use serde::{Deserialize, Serialize};

/// Semantic class of a call's effects.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EffectClass {
    /// Reads without mutating workspace or session state.
    ReadOnly,
    /// Writes files in the workspace.
    WorkspaceWrite,
    /// Runs a program with effects beyond the workspace.
    ProcessExec,
    /// Communicates with an external service.
    NetworkExternal,
    /// Changes session or turn state.
    SessionControl,
    /// Performs an irreversible change.
    Irreversible,
}

/// Whether a call may overlap other calls with disjoint effects.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Exclusivity {
    /// May overlap compatible calls.
    Concurrent,
    /// Requires exclusive execution.
    Exclusive,
}

pub_struct! {
    #[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)] #[serde(deny_unknown_fields)]
    EffectSelector {
        effect_class: EffectClass,
        #[serde(default, skip_serializing_if = "Option::is_none")] exclusivity: Option<Exclusivity>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")] read_set: Vec<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")] write_set: Vec<String>,
    };
}
