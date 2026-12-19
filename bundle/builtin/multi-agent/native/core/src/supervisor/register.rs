//! Member creation, revival, and Workflow activation.

use std::collections::BTreeSet;

use crate::runtime_types::{HostError, HostRuntime, ResolvedModelRoute};
use hya_bus::{ActorClaim, AgentName, Event, MemberId, ModelRef, SessionId, ToolCallId};
use serde_json::json;
use tokio::sync::oneshot;

use super::episode::{Activation, ActivationWaiter, await_episode};
use super::team::{Slot, SlotStatus};
use super::{Supervisor, handle_in, lineage, mail};
use crate::claims::{acquire_actor_claim, fence_request, fenced, live_member_claim_count};
use crate::contract::SPAWN_POINT;
use crate::governor::MAX_SUBAGENT_DEPTH;
use crate::model::{Fact, MemberSpawned, TeamState, scope};
use crate::store::{self, Registration};

/// One member to create.
#[derive(Clone, Debug)]
pub struct MemberSpec {
    /// Authorized agent the member runs.
    pub agent: AgentName,
    /// Resolved child model.
    pub model: ModelRef,
    /// The member's purpose, recorded on its row.
    pub directive: String,
    /// Deliver `directive` as the first wake; `false` parks the member
    /// until it is activated (Workflow).
    pub deliver: bool,
    /// Agent id the handle prefix derives from.
    pub subagent_type: String,
    /// Member row description; empty uses the start of the directive.
    pub description: String,
    /// The spawning tool call, when there is one.
    pub tool_call: Option<ToolCallId>,
    /// Activation guidance kept in memory for the member's turns.
    pub guidance: Option<String>,
    /// Explicit model route for the member's turns.
    pub route: Option<ResolvedModelRoute>,
    /// Inline system prompt replacing the agent's for the member's turns.
    pub system: Option<String>,
}

/// A created member.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpawnedMember {
    /// Member session.
    pub session: SessionId,
    /// Canonical handle.
    pub handle: String,
    /// Row id on the parent log.
    pub member: MemberId,
    /// The member's model.
    pub model: ModelRef,
}

/// Guidance, route, completion, and prompt directive of an activation.
type Armed = (
    Option<String>,
    Option<ResolvedModelRoute>,
    oneshot::Sender<super::episode::ActivationDone>,
    Option<super::episode::Directive>,
);

/// Leaves already used in the team's history.
fn taken_leaves(team: &TeamState) -> BTreeSet<String> {
    let mut leaves: BTreeSet<String> = [scope::ROOT_HANDLE, scope::HARNESS_HANDLE]
        .into_iter()
        .map(str::to_owned)
        .collect();
    let handles = team
        .roster
        .keys()
        .chain(team.archived.keys())
        .chain(team.inboxes.keys())
        .chain(team.channels.values().flat_map(|view| view.members.iter()));
    for handle in handles {
        leaves.insert(scope::leaf(handle).to_owned());
    }
    leaves
}

impl Supervisor {
    /// Check depth and capacity for `wanted` more members under `parent`.
    ///
    /// # Errors
    /// [`HostError::InvalidInput`] past the depth cap; [`HostError::Conflict`]
    /// past the team's live-member budget.
    pub async fn preflight(&self, parent: SessionId, wanted: u64) -> Result<(), HostError> {
        let host = self.host()?;
        let (root, depth) = lineage(host.as_ref(), parent).await?;
        if depth.saturating_add(1) > MAX_SUBAGENT_DEPTH {
            return Err(HostError::InvalidInput(
                "maximum subagent depth exceeded".into(),
            ));
        }
        self.check_capacity(host.as_ref(), root, wanted).await
    }

    async fn check_capacity(
        &self,
        host: &dyn HostRuntime,
        root: SessionId,
        wanted: u64,
    ) -> Result<(), HostError> {
        let limit = self.limits().per_run_budget;
        let live = live_member_claim_count(host, root).await?;
        if wanted > limit.saturating_sub(live) {
            return Err(HostError::Conflict(format!(
                "member capacity exceeded: {wanted} requested, {live} of {limit} live"
            )));
        }
        Ok(())
    }

    /// Create `members` under `parent` in one batch and start their episodes.
    ///
    /// The admission runs to completion on the supervisor's task set even when
    /// the caller stops waiting (a cancelled `task` call): dropped partway, it
    /// would keep fences no one releases or register members no episode runs.
    ///
    /// # Errors
    /// Depth, capacity, and store failures; nothing is created then.
    pub async fn spawn_members(
        &self,
        parent: SessionId,
        parent_claim: Option<ActorClaim>,
        members: Vec<MemberSpec>,
    ) -> Result<Vec<SpawnedMember>, HostError> {
        let me = self.me.upgrade().ok_or(HostError::Cancelled)?;
        self.detached(async move { me.admit_members(parent, parent_claim, members).await })
            .await
    }

    async fn admit_members(
        &self,
        parent: SessionId,
        parent_claim: Option<ActorClaim>,
        members: Vec<MemberSpec>,
    ) -> Result<Vec<SpawnedMember>, HostError> {
        let host = self.host()?;
        let (root, depth) = lineage(host.as_ref(), parent).await?;
        if depth.saturating_add(1) > MAX_SUBAGENT_DEPTH {
            return Err(HostError::InvalidInput(
                "maximum subagent depth exceeded".into(),
            ));
        }
        let (workdir, parent_project, parent_kind) = {
            let parent_header = host.session_store().read_session_header(parent).await?;
            let workdir = parent_header.session.workdir.clone().ok_or_else(|| {
                HostError::InvalidInput(format!("session {parent} has no workdir"))
            })?;
            (
                workdir,
                parent_header.session.project,
                parent_header.session.kind,
            )
        };
        let team = store::team(host.as_ref(), root).await?;
        let parent_path = handle_in(&team, root, parent)?;
        let channels = mail::channels_loaded(host.as_ref()).await?;
        let registration = self.team_for(root);
        self.track_root_turn(host.as_ref(), root).await?;
        let write = self.lock_root_write(root).await;
        self.check_capacity(host.as_ref(), root, members.len() as u64)
            .await?;
        let mut taken = taken_leaves(&team);
        let mut prepared = Vec::with_capacity(members.len());
        let mut reservations = Vec::with_capacity(members.len());
        for spec in members {
            let reservation = self.namer.reserve(
                root,
                &crate::spawn::sanitize_handle_prefix(if spec.subagent_type.trim().is_empty() {
                    spec.agent.as_str()
                } else {
                    &spec.subagent_type
                }),
                &taken,
            );
            taken.insert(reservation.leaf.clone());
            let session = SessionId::new();
            let member = MemberId::new();
            let description = Some(spec.description.trim())
                .filter(|text| !text.is_empty())
                .map_or_else(|| spec.directive.chars().take(80).collect(), str::to_owned);
            let events = vec![
                (
                    session,
                    Event::SessionCreated {
                        session,
                        parent: Some(parent),
                        agent: spec.agent.clone(),
                        model: spec.model.clone(),
                        workdir: workdir.clone(),
                        project: parent_project,
                        kind: parent_kind,
                    },
                ),
                (
                    parent,
                    Fact::MemberSpawned(MemberSpawned {
                        member,
                        child: Some(session),
                        subagent_type: spec.agent.clone(),
                        description,
                        depth: depth + 1,
                        directive: spec.directive.clone(),
                        tool_call: spec.tool_call,
                    })
                    .into_event(parent),
                ),
            ];
            prepared.push((
                Registration {
                    session,
                    parent_handle: parent_path.clone(),
                    leaf: reservation.leaf.clone(),
                    events,
                    agent: spec.agent.clone(),
                },
                member,
                spec,
            ));
            reservations.push(reservation);
        }
        let owner = self.owner()?;
        let mut registrations = Vec::with_capacity(prepared.len());
        let mut fences = Vec::with_capacity(prepared.len());
        let mut installs = Vec::with_capacity(prepared.len());
        let mut directives = Vec::new();
        for (registration, member, spec) in prepared {
            if channels && spec.deliver && !spec.directive.trim().is_empty() {
                directives.push((
                    scope::join_path(&parent_path, &registration.leaf),
                    spec.directive.clone(),
                ));
            }
            fences.push(fence_request(root, registration.session, owner, 0));
            installs.push((
                registration.session,
                registration.leaf.clone(),
                member,
                spec,
            ));
            registrations.push(registration);
        }
        // The directives are mailed and the fences taken in the
        // registration's batch: a failed mail registers nobody.
        let directives = store::Directives {
            from: parent,
            mails: directives,
        };
        let leases = store::register(
            host.as_ref(),
            parent_claim,
            root,
            registrations,
            Some(directives),
            fences,
        )
        .await?
        .into_iter()
        .map(|lease| fenced(root, lease))
        .collect::<Result<Vec<_>, _>>()?;
        drop(reservations);
        let mut spawned = Vec::with_capacity(installs.len());
        for ((session, leaf, member, spec), lease) in installs.into_iter().zip(leases) {
            let handle = scope::join_path(&parent_path, &leaf);
            let mut slot = Slot::new(handle.clone(), spec.agent.clone(), Some(lease));
            slot.parent = Some(parent);
            slot.member_id = Some(member);
            slot.guidance = spec.guidance;
            slot.route = spec.route;
            slot.system = spec.system;
            if spec.deliver && !spec.directive.trim().is_empty() {
                if channels {
                    // The mail committed before the slot existed: wake on it.
                    slot.pending = true;
                } else {
                    slot.initial = Some((parent_path.clone(), spec.directive.clone()));
                }
            }
            registration.install_episode_quiet(session, slot);
            spawned.push(SpawnedMember {
                session,
                handle,
                member,
                model: spec.model,
            });
        }
        registration.publish_mark().await;
        drop(write);
        if host
            .extension_registry()
            .has_hook(Some(parent), SPAWN_POINT)
            .await
            .unwrap_or(true)
        {
            let hooks = spawned.iter().map(|member| {
                let host = std::sync::Arc::clone(&host);
                let child = member.session;
                async move {
                    if let Err(error) = host
                        .extension_registry()
                        .invoke_hook(
                            Some(parent),
                            SPAWN_POINT,
                            json!({ "parent": root, "child": child }),
                        )
                        .await
                    {
                        tracing::warn!(%child, %error, "spawn point dispatch failed");
                    }
                }
            });
            futures::future::join_all(hooks).await;
        }
        Ok(spawned)
    }

    /// Revive the archived member `handle` of `root` under a fresh claim,
    /// committing the `mail` that wakes it with the revival; `false` (and
    /// nothing sent) when it is already live. Returns the mail's `/send`
    /// reply.
    ///
    /// Like [`Self::spawn_members`], the revival completes even when the
    /// caller stops waiting.
    ///
    /// # Errors
    /// Capacity and store failures, an unknown handle, or refused mail.
    pub async fn revive(
        &self,
        root: SessionId,
        handle: &str,
        parent_claim: Option<ActorClaim>,
        mail: Option<store::WakeMail>,
    ) -> Result<(bool, Option<serde_json::Value>), HostError> {
        let me = self.me.upgrade().ok_or(HostError::Cancelled)?;
        let handle = handle.to_owned();
        self.detached(async move {
            me.revive_with(root, &handle, parent_claim, None, mail.as_ref())
                .await
        })
        .await
    }

    /// Run `admission` on the task set and wait for it; dropping the wait
    /// leaves it running.
    async fn detached<T: Send + 'static>(
        &self,
        admission: impl std::future::Future<Output = Result<T, HostError>> + Send + 'static,
    ) -> Result<T, HostError> {
        self.tasks.spawn(admission).await.map_err(|error| {
            HostError::Internal(format!("member admission task failed: {error}"))
        })?
    }

    async fn revive_with(
        &self,
        root: SessionId,
        handle: &str,
        parent_claim: Option<ActorClaim>,
        armed: Option<Armed>,
        mail: Option<&store::WakeMail>,
    ) -> Result<(bool, Option<serde_json::Value>), HostError> {
        let host = self.host()?;
        let registration = self.team_for(root);
        self.track_root_turn(host.as_ref(), root).await?;
        let mut write = self.lock_root_write(root).await;
        let (child, agent) = loop {
            let team = store::team(host.as_ref(), root).await?;
            if team.roster.contains_key(handle) {
                return Ok((false, None));
            }
            let entry = team
                .archived
                .get(handle)
                .ok_or_else(|| HostError::InvalidInput(format!("resident not found: {handle}")))?;
            let previous = self.team_with_member(entry.session).and_then(|team| {
                team.lock()
                    .slots
                    .get(&entry.session)
                    .map(|slot| slot.done.subscribe())
            });
            let Some(done) = previous else {
                break (entry.session, entry.agent_type.clone());
            };
            drop(write);
            let _ = await_episode(done).await;
            write = self.lock_root_write(root).await;
        };
        self.check_capacity(host.as_ref(), root, 1).await?;
        let lease = acquire_actor_claim(host.as_ref(), root, child, self.owner()?, 0).await?;
        let (cursor, sent) =
            match store::revive(host.as_ref(), parent_claim, root, handle, lease.claim, mail).await
            {
                Ok(revived) => revived,
                Err(error) => {
                    super::ending::release(host.as_ref(), &lease).await;
                    return Err(error);
                }
            };
        let mut slot = Slot::new(handle.to_owned(), agent, Some(lease));
        slot.cursor = cursor;
        // The wake mail committed before the slot existed: wake on it.
        slot.pending = sent.is_some();
        if let Some((guidance, route, done, initial)) = armed {
            slot.guidance = guidance;
            slot.route = route;
            let boundary = cursor + u64::from(initial.is_none());
            slot.activation = Some(Activation::new(boundary, done));
            slot.initial = initial;
        }
        registration.install_episode(child, slot).await;
        drop(write);
        self.set_released(root, handle, false);
        Ok((true, sent))
    }

    /// Arm an idle (or archived) member with a Workflow directive; the
    /// waiter resolves when it settles, reports, or ends.
    ///
    /// # Errors
    /// A blank directive, a busy member, or a member without a parent DM.
    pub async fn activate(
        &self,
        parent: SessionId,
        member: SessionId,
        directive: String,
        guidance: Option<String>,
        route: Option<ResolvedModelRoute>,
        parent_claim: Option<ActorClaim>,
    ) -> Result<ActivationWaiter, HostError> {
        if directive.trim().is_empty() {
            return Err(HostError::InvalidInput(
                "Workflow activation directive must not be blank".into(),
            ));
        }
        let host = self.host()?;
        let (root, _) = lineage(host.as_ref(), parent).await?;
        let team = store::team(host.as_ref(), root).await?;
        let from = handle_in(&team, root, parent)?;
        let target = team
            .roster
            .values()
            .find(|entry| entry.session == member)
            .map(|entry| entry.handle.clone())
            .or_else(|| {
                team.archived
                    .values()
                    .find(|entry| entry.session == member)
                    .map(|entry| entry.handle.clone())
            })
            .ok_or_else(|| HostError::InvalidInput("resident member is not registered".into()))?;
        let channels = mail::channels_loaded(host.as_ref()).await?;
        let (done, receiver) = oneshot::channel();
        let initial = (!channels).then(|| (from.clone(), directive.clone()));
        if !team.roster.contains_key(&target) {
            self.revive_with(
                root,
                &target,
                parent_claim,
                Some((guidance, route, done, initial)),
                None,
            )
            .await?;
            if channels {
                mail::send(host.as_ref(), parent, &target, &directive).await?;
            }
            return Ok(ActivationWaiter { done: receiver });
        }
        let live = self
            .team_with_member(member)
            .ok_or_else(|| HostError::InvalidInput("resident session is not registered".into()))?;
        {
            let mut state = live.lock();
            let slot = state.slots.get_mut(&member).ok_or_else(|| {
                HostError::InvalidInput("resident session is not registered".into())
            })?;
            if slot.status != SlotStatus::Idle
                || slot.has_work()
                || slot.activation.is_some()
                || slot.ending.is_some()
                || slot.report.is_some()
                || slot.user_stopped
                || self.turn_active(member)
            {
                return Err(HostError::InvalidInput(
                    "resident Workflow activation requires an idle episode".into(),
                ));
            }
            let boundary = team.inbox_len(&target) + u64::from(channels);
            slot.guidance = guidance;
            slot.route = route;
            slot.activation = Some(Activation::new(boundary, done));
            if let Some(initial) = initial {
                slot.initial = Some(initial);
                slot.notify.notify_one();
            }
        }
        if channels {
            mail::send(host.as_ref(), parent, &target, &directive).await?;
        }
        Ok(ActivationWaiter { done: receiver })
    }
}
