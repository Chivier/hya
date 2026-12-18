//! Runtime evaluation of declarative AgentSet channel policies (ADR-0016, ADR-0039).

use std::collections::{BTreeSet, HashMap};

use crate::mail::{ChannelKind, ChannelPolicySnapshot, MailEndpoint};
use crate::model::{TeamProjection, scope};
use crate::template::{
    ChannelCapability, ChannelParticipant, ChannelParticipantRole, ChannelTemplate,
    ChannelTemplateKind, bundle_templates, own_templates,
};
use hya_bus::bundle::Bundle;

/// Stable identity of the trusted first-party `hya/agent-channels` bundle.
pub const AGENT_CHANNELS_PRESET_ID: &str = "hya/agent-channels";

/// Bit indices in [`ChannelPolicySnapshot`], shared via `hya-bundle-team-contract`.
pub use hya_bundle_team_contract::{
    BIT_FOLLOW_UP, BIT_REPORT, BIT_RESIDENT_MAIL, BIT_SEND, BIT_STEER,
};

/// Trusted defaults plus installed bundle restrictions for channel operations.
#[derive(Clone, Debug)]
pub struct ChannelPolicy {
    unit_defaults: BTreeSet<ChannelCapability>,
    parent_dm_defaults: BTreeSet<ChannelCapability>,
    restrictions: Vec<ChannelTemplate>,
    /// Kinds a refused catalog template would have restricted: they grant no
    /// optional capability, since skipping the template would widen the policy.
    closed: BTreeSet<ChannelTemplateKind>,
}

impl ChannelPolicy {
    /// Empty policy with zero channel capabilities (bare mode / no `hya/agent-channels`).
    #[must_use]
    pub fn empty() -> Self {
        Self {
            unit_defaults: BTreeSet::new(),
            parent_dm_defaults: BTreeSet::new(),
            restrictions: Vec::new(),
            closed: BTreeSet::new(),
        }
    }

    /// Compile policy from this bundle's own templates (the trusted
    /// defaults) and every catalog bundle's `channels/*.yaml` templates (the
    /// restrictions). A refused catalog template is logged and closes its
    /// kind (both kinds when its kind is unreadable); it does not fail the policy.
    ///
    /// # Errors
    /// A malformed or invalid template among this bundle's own.
    pub fn from_bundles(bundles: &[Bundle]) -> Result<Self, String> {
        let defaults = own_templates()?;
        let mut restrictions = Vec::new();
        let mut closed = BTreeSet::new();
        for bundle in bundles {
            let (templates, refused) = bundle_templates(bundle);
            restrictions.extend(templates);
            for refused in refused {
                tracing::warn!(
                    error = %refused.error,
                    "refused a channel template: its kind grants no optional capability"
                );
                match refused.kind {
                    Some(kind) => {
                        closed.insert(kind);
                    }
                    None => {
                        closed.extend([ChannelTemplateKind::Unit, ChannelTemplateKind::ParentDm])
                    }
                }
            }
        }
        Ok(Self {
            unit_defaults: default_capabilities(&defaults, ChannelTemplateKind::Unit)?,
            parent_dm_defaults: default_capabilities(&defaults, ChannelTemplateKind::ParentDm)?,
            restrictions,
            closed,
        })
    }

    /// Freeze this policy for one admitted actor so tool requests remain binding-pinned.
    #[must_use]
    pub fn snapshot_for(&self, agent_type: &str) -> ChannelPolicySnapshot {
        ChannelPolicySnapshot {
            unit_leader: self.bits_for(
                ChannelTemplateKind::Unit,
                agent_type,
                ChannelParticipantRole::UnitLeader,
            ),
            unit_member: self.bits_for(
                ChannelTemplateKind::Unit,
                agent_type,
                ChannelParticipantRole::DirectReports,
            ),
            dm_parent: self.bits_for(
                ChannelTemplateKind::ParentDm,
                agent_type,
                ChannelParticipantRole::Parent,
            ),
            dm_child: self.bits_for(
                ChannelTemplateKind::ParentDm,
                agent_type,
                ChannelParticipantRole::Child,
            ),
        }
    }

    fn bits_for(
        &self,
        kind: ChannelTemplateKind,
        agent_type: &str,
        role: ChannelParticipantRole,
    ) -> u8 {
        [
            ChannelCapability::Send,
            ChannelCapability::Report,
            ChannelCapability::Steer,
            ChannelCapability::FollowUp,
            ChannelCapability::ResidentMail,
        ]
        .into_iter()
        .enumerate()
        .fold(0, |bits, (index, capability)| {
            if self.allows(kind, capability, agent_type, role) {
                bits | (1 << index)
            } else {
                bits
            }
        })
    }

    /// Check a unit-group operation for an acting agent and topology role.
    #[must_use]
    pub fn allows_unit(
        &self,
        capability: ChannelCapability,
        agent_type: &str,
        role: ChannelParticipantRole,
    ) -> bool {
        self.allows(ChannelTemplateKind::Unit, capability, agent_type, role)
    }

    /// Check a parent-child DM operation for an acting agent and topology role.
    #[must_use]
    pub fn allows_parent_dm(
        &self,
        capability: ChannelCapability,
        agent_type: &str,
        role: ChannelParticipantRole,
    ) -> bool {
        self.allows(ChannelTemplateKind::ParentDm, capability, agent_type, role)
    }

    fn allows(
        &self,
        kind: ChannelTemplateKind,
        capability: ChannelCapability,
        agent_type: &str,
        role: ChannelParticipantRole,
    ) -> bool {
        let defaults = match kind {
            ChannelTemplateKind::Unit => &self.unit_defaults,
            ChannelTemplateKind::ParentDm => &self.parent_dm_defaults,
        };
        !self.closed.contains(&kind)
            && defaults.contains(&capability)
            && self
                .restrictions
                .iter()
                .filter(|template| {
                    template.kind == kind
                        && template
                            .participants
                            .iter()
                            .any(|participant| match participant {
                                ChannelParticipant::Agent { agent } => agent == agent_type,
                                ChannelParticipant::Role { role: selected } => *selected == role,
                            })
                })
                .all(|template| template.capabilities.contains(&capability))
    }
}

/// Check whether `policy` permits `capability_bit` for the given channel kind and role.
#[must_use]
pub fn snapshot_allows_bit(
    policy: ChannelPolicySnapshot,
    kind: ChannelTemplateKind,
    role: ChannelParticipantRole,
    capability_bit: u8,
) -> bool {
    let bits = match (kind, role) {
        (ChannelTemplateKind::Unit, ChannelParticipantRole::UnitLeader) => policy.unit_leader,
        (ChannelTemplateKind::Unit, ChannelParticipantRole::DirectReports) => policy.unit_member,
        (ChannelTemplateKind::ParentDm, ChannelParticipantRole::Parent) => policy.dm_parent,
        (ChannelTemplateKind::ParentDm, ChannelParticipantRole::Child) => policy.dm_child,
        _ => 0,
    };
    bits & capability_bit != 0
}

/// Check whether `policy` permits in-turn mail steering for `(kind, role)`.
#[must_use]
pub fn snapshot_allows_steer(
    policy: ChannelPolicySnapshot,
    kind: ChannelTemplateKind,
    role: ChannelParticipantRole,
) -> bool {
    snapshot_allows_bit(policy, kind, role, BIT_STEER)
}

/// Compute `handle`'s channel memberships and `(ChannelTemplateKind, ChannelParticipantRole)`
/// map from `team`.
#[must_use]
pub fn channel_topology(
    team: &TeamProjection,
    handle: &str,
) -> (
    Vec<String>,
    HashMap<String, (ChannelTemplateKind, ChannelParticipantRole)>,
) {
    let channels: Vec<String> = team
        .channels
        .iter()
        .filter(|(_, channel)| channel.members.contains(handle))
        .map(|(key, _)| key.clone())
        .collect();
    let mut channel_roles = HashMap::new();
    for (id, channel) in team.channels.iter() {
        if channel.members.contains(handle) {
            let topology = if channel.kind == ChannelKind::Group {
                (
                    ChannelTemplateKind::Unit,
                    if channel.unit.as_deref() == Some(handle) {
                        ChannelParticipantRole::UnitLeader
                    } else {
                        ChannelParticipantRole::DirectReports
                    },
                )
            } else {
                (
                    ChannelTemplateKind::ParentDm,
                    channel
                        .members
                        .iter()
                        .find(|member| member.as_str() != handle)
                        .map_or(ChannelParticipantRole::Child, |peer| {
                            if scope::parent_path(peer) == Some(handle) {
                                ChannelParticipantRole::Parent
                            } else {
                                ChannelParticipantRole::Child
                            }
                        }),
                )
            };
            channel_roles.insert(id.clone(), topology);
        }
    }
    (channels, channel_roles)
}

/// Whether `handle` is allowed to receive in-turn steer notices for a message
/// from `from` addressed to `to` under `policy` and `channel_roles`.
#[must_use]
pub fn allows_steer_message(
    policy: Option<ChannelPolicySnapshot>,
    channel_roles: &HashMap<String, (ChannelTemplateKind, ChannelParticipantRole)>,
    from: &str,
    to: &MailEndpoint,
) -> bool {
    // Harness mail (e.g. leader-failed wrap-up notice) is a control message,
    // never filtered by the channel policy.
    if from == scope::HARNESS_HANDLE {
        return true;
    }
    let Some(policy) = policy else {
        return false;
    };
    let MailEndpoint::Channel(channel) = to else {
        return false;
    };
    let Some(&(kind, role)) = channel_roles.get(channel) else {
        return false;
    };
    snapshot_allows_steer(policy, kind, role)
}

/// Resolve the recipient handles of a `MailSent` message excluding `from`.
#[must_use]
pub fn mail_recipient_handles(team: &TeamProjection, from: &str, to: &MailEndpoint) -> Vec<String> {
    match to {
        MailEndpoint::Handle(handle) => vec![handle.clone()],
        MailEndpoint::Channel(channel) => team
            .channels
            .get(channel)
            .map(|ch| {
                ch.members
                    .iter()
                    .filter(|member| member.as_str() != from)
                    .cloned()
                    .collect()
            })
            .unwrap_or_default(),
    }
}

fn default_capabilities(
    templates: &[ChannelTemplate],
    kind: ChannelTemplateKind,
) -> Result<BTreeSet<ChannelCapability>, String> {
    templates
        .iter()
        .find(|template| template.kind == kind)
        .map(|template| template.capabilities.iter().copied().collect())
        .ok_or_else(|| format!("{AGENT_CHANNELS_PRESET_ID} is missing its {kind:?} template"))
}
