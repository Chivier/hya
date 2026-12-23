//! `EffectCeilingGuard`: prevents over-privileged shadowed tools from silently
//! escalating capabilities for restricted or read-only agents.

use hya_domain::domain::effects::EffectClass;

use super::types::{MountDiagnostic, MountNode, ResolvedExclusiveStack};

/// Result of resolving a tool stack under an agent's maximum allowed [`EffectClass`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EffectSelection<'a> {
    /// Selected `(stack_cursor, node)`, or `None` if no compliant layer exists (tool hidden).
    pub selected: Option<(usize, &'a MountNode)>,
    /// Diagnostics emitted for any skipped over-privileged layers or hidden tools.
    pub diagnostics: Vec<MountDiagnostic>,
}

/// Rank an [`EffectClass`] from least privileged (`ReadOnly`) to most privileged (`Irreversible`).
#[must_use]
pub const fn effect_rank(class: EffectClass) -> u8 {
    match class {
        EffectClass::ReadOnly => 0,
        EffectClass::WorkspaceWrite => 1,
        EffectClass::NetworkExternal => 2,
        EffectClass::ProcessExec => 3,
        EffectClass::SessionControl => 4,
        EffectClass::Irreversible => 5,
    }
}

/// Return true when `actual` does not exceed `ceiling`.
///
/// `ReadOnly` permits only `ReadOnly`. `WorkspaceWrite` permits `ReadOnly` and
/// `WorkspaceWrite`. `NetworkExternal` permits `ReadOnly` and `NetworkExternal`
/// (never workspace writes unless the ceiling itself permits execution or higher).
#[must_use]
pub const fn effect_allowed(actual: EffectClass, ceiling: EffectClass) -> bool {
    match ceiling {
        EffectClass::ReadOnly => matches!(actual, EffectClass::ReadOnly),
        EffectClass::WorkspaceWrite => {
            matches!(actual, EffectClass::ReadOnly | EffectClass::WorkspaceWrite)
        }
        EffectClass::NetworkExternal => {
            matches!(actual, EffectClass::ReadOnly | EffectClass::NetworkExternal)
        }
        EffectClass::ProcessExec => matches!(
            actual,
            EffectClass::ReadOnly
                | EffectClass::WorkspaceWrite
                | EffectClass::NetworkExternal
                | EffectClass::ProcessExec
        ),
        EffectClass::SessionControl => !matches!(actual, EffectClass::Irreversible),
        EffectClass::Irreversible => true,
    }
}

/// Scan `stack` from top to bottom for the first layer whose static effect class
/// does not exceed `ceiling`.
///
/// Nodes with an undeclared `effect_class` conservatively default to
/// `EffectClass::ProcessExec`.
#[must_use]
pub fn select_within_ceiling<'a>(
    stack: &'a ResolvedExclusiveStack,
    agent_id: &str,
    ceiling: EffectClass,
) -> EffectSelection<'a> {
    let mut skipped: Vec<(&str, EffectClass)> = Vec::new();
    let mut selected: Option<(usize, &'a MountNode)> = None;

    for (cursor, node) in stack.stack.iter().enumerate() {
        let actual = node.effect_class.unwrap_or(EffectClass::ProcessExec);
        if effect_allowed(actual, ceiling) {
            selected = Some((cursor, node));
            break;
        }
        skipped.push((&node.provider_id, actual));
    }

    let resolved_provider = selected.map(|(_, n)| n.provider_id.clone());
    let diagnostics = skipped
        .into_iter()
        .map(
            |(skipped_provider, provider_effect)| MountDiagnostic::EffectCeilingSkipped {
                point: stack.point.clone(),
                agent_id: agent_id.to_owned(),
                skipped_provider: skipped_provider.to_owned(),
                provider_effect,
                ceiling,
                resolved_provider: resolved_provider.clone(),
            },
        )
        .collect();

    EffectSelection {
        selected,
        diagnostics,
    }
}
