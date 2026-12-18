//! Automatic titles for interactive root sessions.

mod model_stream;
mod service;
mod title;

use std::sync::{Arc, OnceLock};

use hya_bus::dispatch::bundle::{hook, service as service_api};
use hya_bus::status::{STATUS_FAILED_PRECONDITION, STATUS_INVALID_ARGUMENT};
use hya_bus::wire::{
    self as w, bundle as b,
    handshake::{
        Concurrency, ConduitDeclaration, DescribeResponse, Export, Registration, registration,
    },
};
use hya_bus::{
    AttachmentData, BundleAuthor, CallContext, CallError, NegotiateContext, Packet, Router,
    SessionId,
};

use service::TitleService;

const TITLE_SERVICE: u64 = 1;
const OBSERVATIONS: &str = "title-observations";
const EVENT_KINDS: &[&str] = &["session_created", "session_titled", "message_started"];

struct SessionTitle {
    service: Arc<TitleService>,
    observe: OnceLock<u64>,
}

impl BundleAuthor for SessionTitle {
    fn new() -> Self {
        Self {
            // SAFETY: TitleService owns the endpoint and joins its jobs before STOP.
            service: Arc::new(TitleService::new(unsafe {
                hya_bus_transport::model_stream::take_entry_stream()
            })),
            observe: OnceLock::new(),
        }
    }

    fn describe(&self) -> DescribeResponse {
        let event_kinds = EVENT_KINDS
            .iter()
            .map(|kind| (*kind).to_owned())
            .collect::<Vec<_>>();
        DescribeResponse {
            concurrency: Concurrency::Concurrent as i32,
            requires: ["SessionStore", "CatalogReader", "ModelCaller"]
                .map(|name| hya_bus::wire::handshake::InterfaceRequirement {
                    interface: format!("hya.native.v3.host.{name}"),
                    min_revision: 1,
                    min_host_release: None,
                })
                .into(),
            exports: vec![Export {
                interface: "hya.native.v3.bundle.Service".into(),
                interface_id: service_api::ID,
                revision: service_api::REVISION,
                handle: TITLE_SERVICE,
                name: "session-title".into(),
                ..Default::default()
            }],
            conduits: vec![ConduitDeclaration {
                name: OBSERVATIONS.into(),
                direction: w::Direction::HostToBundle as i32,
                class: w::DeliveryClass::LosslessOrdered as i32,
                message_type: "hya.native.v3.stream.HookObservation".into(),
                session_byte_cap: 65536,
                filter: None,
            }],
            registrations: vec![Registration {
                handle: 2,
                interface_id: hook::ID,
                descriptor: Some(registration::Descriptor::Hook(b::HookRegistration {
                    interests: vec![
                        b::HookInterest {
                            point: b::HookPoint::EventObserve as i32,
                            mode: b::HookMode::Observe as i32,
                            event_kinds,
                            observe_conduit: OBSERVATIONS.into(),
                            ..Default::default()
                        },
                        b::HookInterest {
                            point: b::HookPoint::SessionEnd as i32,
                            mode: b::HookMode::Observe as i32,
                            observe_conduit: OBSERVATIONS.into(),
                            ..Default::default()
                        },
                        b::HookInterest {
                            point: b::HookPoint::SessionRestore as i32,
                            mode: b::HookMode::Intercept as i32,
                            ..Default::default()
                        },
                        b::HookInterest {
                            point: b::HookPoint::HeadlessRun as i32,
                            mode: b::HookMode::Intercept as i32,
                            ..Default::default()
                        },
                    ],
                    health_service_handle: Some(TITLE_SERVICE),
                    ..Default::default()
                })),
            }],
            ..Default::default()
        }
    }

    fn negotiate(&self, context: &NegotiateContext) -> Result<(), CallError> {
        let conduit = context
            .conduits
            .iter()
            .find(|grant| grant.name == OBSERVATIONS)
            .and_then(|grant| grant.conduit.as_ref())
            .ok_or(STATUS_FAILED_PRECONDITION)?;
        self.observe
            .set(conduit.id)
            .map_err(|_| STATUS_FAILED_PRECONDITION.into())
    }

    fn route(router: &mut Router<Self>) {
        hya_bus::register_interface!(router, service_api);
        hya_bus::register_interface!(router, hook);
    }
}

impl hook::Handler<CallContext<'_>, AttachmentData> for SessionTitle {
    async fn intercept(
        &self,
        _: &CallContext<'_>,
        request: Packet<b::InterceptRequest, AttachmentData>,
    ) -> Result<Packet<b::InterceptResponse, AttachmentData>, CallError> {
        let session = request
            .message
            .session
            .as_deref()
            .ok_or(STATUS_INVALID_ARGUMENT)?;
        let session = session
            .parse::<SessionId>()
            .map_err(|_| STATUS_INVALID_ARGUMENT)?;
        if request.message.point() == b::HookPoint::SessionRestore
            || matches!(request.message.input, Some(b::intercept_request::Input::Headless(input))
                if input.phase() == b::HeadlessPhase::Start)
        {
            self.service.suppress(session);
        }
        Ok(Packet::default())
    }
}

hya_bus_transport::export_streaming_service!(
    SessionTitle,
    id = "hya/session-title",
    version = "0.2.7"
);

#[cfg(test)]
mod tests;
