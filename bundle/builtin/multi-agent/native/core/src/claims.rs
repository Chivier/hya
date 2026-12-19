//! Actor lease/fence claim and state persistence via [`HostBundleStorage`].
//!
//! Member fences are claims in the host's session fence namespace
//! ([`SESSION_FENCE_CLAIMS`]), marked with this bundle as their `holder` so
//! recovery and capacity act only on its own; team supervisor checkpoints
//! live in `bundle_state` under bundle id `"hya/multi-agent"`.

use crate::runtime_types::{
    BundleClaimLease, BundleClaimRequest, HostError, HostRuntime, SESSION_FENCE_CLAIMS,
};
use hya_bus::{ActorClaim, ActorEpoch, OwnerRunId, SessionId};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Canonical bundle id owning multi-agent storage state and extension events.
pub const MULTI_AGENT_BUNDLE_ID: &str = crate::model::BUNDLE_ID;

/// Active actor claim lease paired with its typed [`ActorClaim`] fence token.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FencedActorLease {
    /// Owning team root session id.
    pub root: SessionId,
    /// Typed fencing claim (`actor_id`, `epoch`, `owner_run_id`).
    pub claim: ActorClaim,
    /// Underlying `bundle_claim` lease for renewals and release.
    pub lease: BundleClaimLease,
}

/// Persisted checkpoint for a supervised team stored in `bundle_state`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TeamCheckpoint {
    /// Team root session id.
    pub root: SessionId,
    /// Runtime owner that last updated this checkpoint.
    pub owner_run_id: String,
    /// Total resident turns recorded for budget tracking.
    pub resident_turns: u64,
    /// Total mail messages observed for budget tracking.
    pub team_messages: u64,
}

/// Convert a [`BundleClaimLease`] into a typed [`ActorClaim`].
///
/// # Errors
/// Returns [`HostError::Storage`] if the lease's resource key, owner id, or
/// epoch is malformed.
pub fn lease_to_actor_claim(lease: &BundleClaimLease) -> Result<ActorClaim, HostError> {
    let actor_id: SessionId = lease.resource_key.parse().map_err(|error| {
        HostError::Storage(format!(
            "invalid actor_id `{}` in bundle_claim: {error}",
            lease.resource_key
        ))
    })?;
    let owner_run_id: OwnerRunId = serde_json::from_value(Value::String(lease.owner_id.clone()))
        .map_err(|error| {
            HostError::Storage(format!(
                "invalid owner_run_id `{}` in bundle_claim: {error}",
                lease.owner_id
            ))
        })?;
    if lease.epoch == 0 {
        return Err(HostError::Storage(
            "bundle_claim actor epoch must be >= 1".to_string(),
        ));
    }
    Ok(ActorClaim {
        actor_id,
        epoch: ActorEpoch::from_storage(lease.epoch),
        owner_run_id,
    })
}

/// Metadata key naming the bundle that holds a session fence.
pub const FENCE_HOLDER_KEY: &str = "holder";

/// Whether this bundle holds `lease` (a fence another bundle took is not a member's).
fn held_here(lease: &BundleClaimLease) -> bool {
    lease.metadata.get(FENCE_HOLDER_KEY).and_then(Value::as_str) == Some(MULTI_AGENT_BUNDLE_ID)
}

/// Extract the `root_session_id` metadata field from a [`BundleClaimLease`].
#[must_use]
pub fn lease_root_session(lease: &BundleClaimLease) -> Option<SessionId> {
    lease
        .metadata
        .get("root_session_id")
        .and_then(Value::as_str)
        .and_then(|raw| raw.parse().ok())
}

/// The request for `actor`'s session fence in `root`'s team, held by this
/// bundle for `owner`. `ttl_millis = 0` requests an indefinite claim
/// (released explicitly on archive or taken over by a newer `OwnerRunId`
/// after restart).
#[must_use]
pub fn fence_request(
    root: SessionId,
    actor: SessionId,
    owner: OwnerRunId,
    ttl_millis: u64,
) -> BundleClaimRequest {
    BundleClaimRequest {
        bundle: SESSION_FENCE_CLAIMS.to_string(),
        resource_key: actor.to_string(),
        owner_id: owner.as_uuid().to_string(),
        ttl_millis,
        metadata: json!({
            "root_session_id": root.to_string(),
            FENCE_HOLDER_KEY: MULTI_AGENT_BUNDLE_ID,
        }),
    }
}

/// `lease`, a fence taken in `root`'s team, with its typed claim.
///
/// # Errors
/// As [`lease_to_actor_claim`].
pub fn fenced(root: SessionId, lease: BundleClaimLease) -> Result<FencedActorLease, HostError> {
    let claim = lease_to_actor_claim(&lease)?;
    Ok(FencedActorLease { root, claim, lease })
}

/// Acquire a fenced actor claim in `bundle_claim` under [`SESSION_FENCE_CLAIMS`]
/// (see [`fence_request`]).
pub async fn acquire_actor_claim(
    runtime: &dyn HostRuntime,
    root: SessionId,
    actor: SessionId,
    owner: OwnerRunId,
    ttl_millis: u64,
) -> Result<FencedActorLease, HostError> {
    let lease = runtime
        .bundle_storage()
        .acquire_claim(fence_request(root, actor, owner, ttl_millis))
        .await?;
    fenced(root, lease)
}

/// Take over `stale`, a fence its holder can no longer release (a previous
/// process, or an episode that is gone): release it in the holder's name,
/// then acquire it for `owner`, which bumps the epoch past the holder's writes.
pub async fn take_over_actor_claim(
    runtime: &dyn HostRuntime,
    stale: &FencedActorLease,
    root: SessionId,
    owner: OwnerRunId,
) -> Result<FencedActorLease, HostError> {
    runtime.bundle_storage().release_claim(&stale.lease).await?;
    acquire_actor_claim(runtime, root, stale.claim.actor_id, owner, 0).await
}

/// Renew an active actor claim lease, returning [`HostError::StaleClaim`] if superseded.
pub async fn renew_actor_claim(
    runtime: &dyn HostRuntime,
    fenced: &FencedActorLease,
    ttl_millis: u64,
) -> Result<FencedActorLease, HostError> {
    let lease = runtime
        .bundle_storage()
        .renew_claim(&fenced.lease, ttl_millis)
        .await?;
    let claim = lease_to_actor_claim(&lease)?;
    Ok(FencedActorLease {
        root: fenced.root,
        claim,
        lease,
    })
}

/// Release an active actor claim lease, returning [`HostError::StaleClaim`] if superseded.
pub async fn release_actor_claim(
    runtime: &dyn HostRuntime,
    fenced: &FencedActorLease,
) -> Result<(), HostError> {
    runtime.bundle_storage().release_claim(&fenced.lease).await
}

/// Read the active actor claim for `actor`, if one exists.
pub async fn read_actor_claim(
    runtime: &dyn HostRuntime,
    actor: SessionId,
) -> Result<Option<FencedActorLease>, HostError> {
    let Some(lease) = runtime
        .bundle_storage()
        .read_claim(SESSION_FENCE_CLAIMS, &actor.to_string())
        .await?
    else {
        return Ok(None);
    };
    let root = lease_root_session(&lease).unwrap_or(actor);
    let claim = lease_to_actor_claim(&lease)?;
    Ok(Some(FencedActorLease { root, claim, lease }))
}

/// List the active session fences this bundle holds, optionally filtered to
/// one team root.
pub async fn list_active_actor_claims(
    runtime: &dyn HostRuntime,
    root_filter: Option<SessionId>,
) -> Result<Vec<FencedActorLease>, HostError> {
    let leases = runtime
        .bundle_storage()
        .list_claims(SESSION_FENCE_CLAIMS)
        .await?;
    let mut out = Vec::new();
    for lease in leases.into_iter().filter(held_here) {
        let root = lease_root_session(&lease);
        if let Some(expected) = root_filter
            && root != Some(expected)
        {
            continue;
        }
        let claim = lease_to_actor_claim(&lease)?;
        out.push(FencedActorLease {
            root: root.unwrap_or(claim.actor_id),
            claim,
            lease,
        });
    }
    Ok(out)
}

/// Count live claimed members belonging to `root`.
pub async fn live_member_claim_count(
    runtime: &dyn HostRuntime,
    root: SessionId,
) -> Result<u64, HostError> {
    let claims = list_active_actor_claims(runtime, Some(root)).await?;
    Ok(claims.len() as u64)
}

/// Take over stale claims from previous process runs, re-acquiring each under
/// `new_owner` (bumping its fencing epoch).
pub async fn recover_stale_actor_claims(
    runtime: &dyn HostRuntime,
    new_owner: OwnerRunId,
) -> Result<Vec<(FencedActorLease, ActorEpoch)>, HostError> {
    let existing = list_active_actor_claims(runtime, None).await?;
    let mut recovered = Vec::new();
    for entry in existing {
        if entry.claim.owner_run_id == new_owner {
            continue;
        }
        let previous_epoch = entry.claim.epoch;
        let fresh =
            acquire_actor_claim(runtime, entry.root, entry.claim.actor_id, new_owner, 0).await?;
        recovered.push((fresh, previous_epoch));
    }
    Ok(recovered)
}

/// Persist a [`TeamCheckpoint`] into `bundle_state` under `"hya/multi-agent"`.
pub async fn save_team_checkpoint(
    runtime: &dyn HostRuntime,
    checkpoint: &TeamCheckpoint,
) -> Result<(), HostError> {
    let value = serde_json::to_value(checkpoint)
        .map_err(|error| HostError::Internal(format!("serialize team checkpoint: {error}")))?;
    let _ = runtime
        .bundle_storage()
        .put_state(
            MULTI_AGENT_BUNDLE_ID,
            "team",
            &checkpoint.root.to_string(),
            value,
            None,
        )
        .await?;
    Ok(())
}

/// Read a persisted [`TeamCheckpoint`] from `bundle_state`, if present.
pub async fn load_team_checkpoint(
    runtime: &dyn HostRuntime,
    root: SessionId,
) -> Result<Option<TeamCheckpoint>, HostError> {
    let Some(entry) = runtime
        .bundle_storage()
        .get_state(MULTI_AGENT_BUNDLE_ID, "team", &root.to_string())
        .await?
    else {
        return Ok(None);
    };
    let checkpoint = serde_json::from_value(entry.value)
        .map_err(|error| HostError::Storage(format!("decode team checkpoint: {error}")))?;
    Ok(Some(checkpoint))
}
