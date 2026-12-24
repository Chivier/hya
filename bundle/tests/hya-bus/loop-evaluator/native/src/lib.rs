//! Test-only provider. A first incomplete verdict produces a directive that
//! must be visible in the second worker's transcript before a clean stop.
use hya_bundle_loop_contract::{self as contract, Contract, PLANNER, SHOULD_STOP, VERIFIER};
use hya_bus::bus::{self, ExecuteCapabilityRequest, ExecuteCapabilityResponse, Spec, provider};
use hya_bus::status::{STATUS_INVALID_ARGUMENT, STATUS_RESOURCE_EXHAUSTED};
use hya_bus::wire::handshake::DescribeResponse;
use hya_bus::{AttachmentData, BundleAuthor, CallContext, CallError, Packet, Router};

const ROUTES: [(u64, Contract); 3] = [(1, VERIFIER), (2, PLANNER), (3, SHOULD_STOP)];
const TARGET: &str = "finish the loop";
const SUMMARY: &str = "draft received";
const DIRECTIVE: &str = "check the draft";

fn spec(route: Contract) -> Spec {
    Spec {
        namespace: contract::NAMESPACE.into(),
        operation: route.operation.into(),
        major: contract::MAJOR,
        revision: contract::REVISION,
        schema_sha256: route.schema_sha256.to_vec(),
    }
}

struct Evaluator;

impl BundleAuthor for Evaluator {
    fn new() -> Self {
        Self
    }

    fn describe(&self) -> DescribeResponse {
        let mut desc = DescribeResponse::default();
        for (handle, route) in ROUTES {
            bus::offer(&mut desc, handle, route.operation, false, [spec(route)]);
        }
        desc
    }

    fn route(router: &mut Router<Self>) {
        hya_bus::register_interface!(router, provider);
    }
}

fn draft() -> contract::Verdict {
    contract::Verdict {
        score: 45,
        satisfied: false,
        evidence_quality: "claim_only".into(),
        critical_gaps: vec!["verification".into()],
        iteration_summary: SUMMARY.into(),
        reason: "draft only".into(),
    }
}

fn evaluate(route: Contract, bytes: &[u8]) -> Result<Vec<u8>, contract::Error> {
    if route == PLANNER {
        let plan = contract::Plan::decode(bytes)?;
        if plan.target != TARGET
            || plan.last != draft()
            || plan.history != [SUMMARY]
            || !plan.planner_notes.is_empty()
        {
            return Err(contract::Error::Invalid);
        }
        return contract::Directive {
            directive: DIRECTIVE.into(),
            continuity_brief: "use the checklist".into(),
            planner_notes: "waiting".into(),
            strategy_change: false,
            change_note: String::new(),
        }
        .encode();
    }
    let input = contract::Input::decode(bytes)?;
    if input.target != TARGET {
        return Err(contract::Error::Invalid);
    }
    let last = input.transcript.lines().last();
    if route == SHOULD_STOP {
        let stop = last == Some("[Assistant] checked")
            && input.transcript.contains(DIRECTIVE)
            && input.transcript.contains("use the checklist");
        return contract::Stop {
            stop,
            reason: "verified plan".into(),
        }
        .encode();
    }
    if last != Some("[Assistant] draft") {
        return Err(contract::Error::Invalid);
    }
    draft().encode()
}

impl provider::Handler<CallContext<'_>, AttachmentData> for Evaluator {
    async fn execute(
        &self,
        _: &CallContext<'_>,
        packet: Packet<ExecuteCapabilityRequest, AttachmentData>,
    ) -> Result<Packet<ExecuteCapabilityResponse, AttachmentData>, CallError> {
        let msg = packet.message;
        let (_, route) = ROUTES
            .into_iter()
            .find(|(handle, _)| *handle == msg.handle)
            .ok_or(STATUS_INVALID_ARGUMENT)?;
        if !packet.attachments.is_empty() || msg.exact != Some(spec(route)) {
            return Err(STATUS_INVALID_ARGUMENT.into());
        }
        let payload = evaluate(route, &msg.payload).map_err(|err| match err {
            contract::Error::TooLarge => STATUS_RESOURCE_EXHAUSTED,
            contract::Error::Invalid => STATUS_INVALID_ARGUMENT,
        })?;
        Ok(Packet::new(ExecuteCapabilityResponse {
            exact: msg.exact,
            payload,
            prepared_event_offers: Vec::new(),
        }))
    }
}

hya_bus::export_native_bundle_v3!(Evaluator, id = "test/loop-evaluator", version = "1.0.0");
