//! Test-only evaluator. Distinct verdicts identify the selected wire contract
//! and distinguish both routes from the scripted fallback model.
use std::sync::LazyLock;

use hya_bundle_goal_evaluation::{self as contract, binary};
use hya_bus::bus::{self, ExecuteCapabilityRequest, ExecuteCapabilityResponse, Spec, provider};
use hya_bus::status::{STATUS_INTERNAL, STATUS_INVALID_ARGUMENT, STATUS_RESOURCE_EXHAUSTED};
use hya_bus::wire::handshake::DescribeResponse;
use hya_bus::{AttachmentData, BundleAuthor, CallContext, CallError, Packet, Router};
use serde::Deserialize;

const HANDLE: u64 = 1;
const CONDITION: &str = "Return the release marker";
const JSON_ONLY: &str = "Reject binary only";

static JSON: LazyLock<Spec> = LazyLock::new(|| spec(contract::REVISION, contract::SCHEMA_SHA256));
static BINARY: LazyLock<Spec> = LazyLock::new(|| spec(binary::REVISION, binary::SCHEMA_SHA256));

fn spec(revision: u32, digest: [u8; 32]) -> Spec {
    Spec {
        namespace: contract::NAMESPACE.into(),
        operation: contract::OPERATION.into(),
        major: contract::MAJOR,
        revision,
        schema_sha256: digest.to_vec(),
    }
}

struct Evaluator;

impl BundleAuthor for Evaluator {
    fn new() -> Self {
        Self
    }

    fn describe(&self) -> DescribeResponse {
        let mut desc = DescribeResponse::default();
        bus::offer(
            &mut desc,
            HANDLE,
            "evaluate",
            false,
            [JSON.clone(), BINARY.clone()],
        );
        desc
    }

    fn route(router: &mut Router<Self>) {
        hya_bus::register_interface!(router, provider);
    }
}

#[derive(Deserialize)]
struct Input {
    condition: String,
    transcript: String,
}

fn verified(transcript: &str) -> bool {
    transcript.lines().last() == Some("[Assistant] verified-42")
}

fn evaluate(
    packet: Packet<ExecuteCapabilityRequest, AttachmentData>,
) -> Result<Packet<ExecuteCapabilityResponse, AttachmentData>, CallError> {
    let msg = packet.message;
    if !packet.attachments.is_empty() || msg.handle != HANDLE {
        return Err(STATUS_INVALID_ARGUMENT.into());
    }
    if msg.payload.len() > bus::MAX_PAYLOAD {
        return Err(STATUS_RESOURCE_EXHAUSTED.into());
    }
    let exact = msg.exact.as_ref().ok_or(STATUS_INVALID_ARGUMENT)?;
    let payload = if exact == &*BINARY {
        let input = binary::Request::decode(&msg.payload).map_err(|err| match err {
            binary::Error::TooLarge => STATUS_RESOURCE_EXHAUSTED,
            binary::Error::Invalid => STATUS_INVALID_ARGUMENT,
        })?;
        if input.condition != CONDITION {
            return Err(STATUS_INVALID_ARGUMENT.into());
        }
        binary::Verdict {
            met: verified(input.transcript),
            reason: "independent binary verdict",
        }
        .encode()
        .map_err(|_| STATUS_INTERNAL)?
    } else if exact == &*JSON && msg.payload.trim_ascii_start().starts_with(b"{") {
        let input: Input =
            serde_json::from_slice(&msg.payload).map_err(|_| STATUS_INVALID_ARGUMENT)?;
        // If a rejected binary invocation is replayed as JSON, this condition
        // would succeed, making the erroneous fallback observable to the CLI.
        if !matches!(input.condition.as_str(), CONDITION | JSON_ONLY) {
            return Err(STATUS_INVALID_ARGUMENT.into());
        }
        serde_json::to_vec(&serde_json::json!({
            "met": verified(&input.transcript), "reason": "independent bus verdict"
        }))
        .map_err(|_| STATUS_INTERNAL)?
    } else {
        return Err(STATUS_INVALID_ARGUMENT.into());
    };
    Ok(Packet::new(ExecuteCapabilityResponse {
        exact: msg.exact,
        payload,
        prepared_event_offers: Vec::new(),
    }))
}

impl provider::Handler<CallContext<'_>, AttachmentData> for Evaluator {
    async fn execute(
        &self,
        _: &CallContext<'_>,
        packet: Packet<ExecuteCapabilityRequest, AttachmentData>,
    ) -> Result<Packet<ExecuteCapabilityResponse, AttachmentData>, CallError> {
        evaluate(packet)
    }
}

hya_bus::export_native_bundle_v3!(Evaluator, id = "test/goal-evaluator", version = "1.0.0");

#[cfg(test)]
mod tests;
