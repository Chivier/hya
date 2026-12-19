//! Authorize each consult independently. Discovery is scoped to the current
//! session. Never replay a selected operation through a hook or a model.

use hya_bundle_loop_contract as contract;
use hya_bus::status::{
    STATUS_DATA_LOSS, STATUS_FAILED_PRECONDITION, STATUS_INVALID_ARGUMENT, STATUS_NOT_FOUND,
    STATUS_RESOURCE_EXHAUSTED, STATUS_UNAVAILABLE,
};
use hya_bus::{CallContext, CallError, bus};

use crate::types::{EvidenceQuality, PlannerOutput, VerifierVerdict};

fn spec(route: contract::Contract) -> bus::Spec {
    bus::Spec {
        namespace: contract::NAMESPACE.into(),
        operation: route.operation.into(),
        major: contract::MAJOR,
        revision: contract::REVISION,
        schema_sha256: route.schema_sha256.to_vec(),
    }
}

fn bad_request(error: contract::Error) -> CallError {
    match error {
        contract::Error::TooLarge => STATUS_RESOURCE_EXHAUSTED.into(),
        contract::Error::Invalid => STATUS_INVALID_ARGUMENT.into(),
    }
}

// Delay serialization until we have one authorized provider. With no route,
// a large transcript must still be eligible for its original fallback.
async fn consult<T>(
    runtime: &CallContext<'_>,
    route: contract::Contract,
    encode: impl FnOnce() -> Result<Vec<u8>, contract::Error>,
    decode: fn(&[u8]) -> Result<T, contract::Error>,
) -> Result<Option<T>, CallError> {
    if !bus::available(runtime) {
        return Ok(None);
    }
    // The host refuses discovery with UNAVAILABLE for a retired caller
    // generation. No route was selected yet, so the original path still applies.
    let found = match bus::discover(runtime, &[spec(route)], None).await {
        Err(err) if matches!(err.code, STATUS_NOT_FOUND | STATUS_UNAVAILABLE) => return Ok(None),
        result => result?,
    };
    let selected = found.selected().ok_or(STATUS_FAILED_PRECONDITION)?;
    let reply = bus::invoke(
        runtime,
        &selected.spec,
        Some(&selected.provider),
        encode().map_err(bad_request)?,
    )
    .await?;
    Ok(Some(decode(&reply.payload).map_err(|_| STATUS_DATA_LOSS)?))
}

pub(super) async fn verify(
    runtime: &CallContext<'_>,
    target: &str,
    transcript: &str,
) -> Result<Option<VerifierVerdict>, CallError> {
    let reply = consult(
        runtime,
        contract::VERIFIER,
        || contract::Input::encode_parts(target, transcript),
        contract::Verdict::decode,
    )
    .await?;
    Ok(reply.map(|v| VerifierVerdict {
        score: v.score,
        satisfied: v.satisfied,
        evidence_quality: EvidenceQuality::from_wire(Some(&v.evidence_quality)),
        critical_gaps: v.critical_gaps,
        iteration_summary: v.iteration_summary,
        reason: v.reason,
    }))
}

pub(super) async fn plan(
    runtime: &CallContext<'_>,
    target: &str,
    history: &[String],
    last: &VerifierVerdict,
    notes: &str,
) -> Result<Option<PlannerOutput>, CallError> {
    let reply = consult(
        runtime,
        contract::PLANNER,
        || {
            let verdict = contract::VerdictRef {
                score: last.score,
                satisfied: last.satisfied,
                evidence_quality: last.evidence_quality.as_str(),
                critical_gaps: &last.critical_gaps,
                iteration_summary: &last.iteration_summary,
                reason: &last.reason,
            };
            contract::Plan::encode_parts(target, history, verdict, notes)
        },
        contract::Directive::decode,
    )
    .await?;
    Ok(reply.map(|p| PlannerOutput {
        directive: p.directive,
        continuity_brief: p.continuity_brief,
        planner_notes: p.planner_notes,
        strategy_change: p.strategy_change,
        change_note: p.change_note,
    }))
}

pub(super) async fn should_stop(
    runtime: &CallContext<'_>,
    target: &str,
    transcript: &str,
) -> Result<Option<contract::Stop>, CallError> {
    consult(
        runtime,
        contract::SHOULD_STOP,
        || contract::Input::encode_parts(target, transcript),
        contract::Stop::decode,
    )
    .await
}

// An explicit binary driver call verifies a supplied transcript once. It never
// runs a worker, plans a step or changes the loop service's lifecycle.
#[cfg(hya_binary_driver)]
pub(super) fn register_binary(router: &mut hya_bus::Router<crate::Loop>, handle: u64) {
    router.binary_driver(
        handle,
        spec(contract::VERIFIER),
        None,
        |input| {
            contract::Input::validate(input).map_err(bad_request)?;
            Ok(input.into())
        },
        |_, output| {
            contract::Verdict::validate(output).map_err(|_| STATUS_DATA_LOSS)?;
            Ok(output.into())
        },
    );
}
