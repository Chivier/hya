//! Network bundle service and tool visibility interception.

use hya_bus::conversion::json as attach_json;
use hya_bus::dispatch::bundle::{hook, service};
use hya_bus::wire::{self as w, bundle as b};
use hya_bus::{AttachmentData, CallContext, CallError, Packet};
use serde_json::json;

use crate::NetworkService;

impl service::Handler<CallContext<'_>, AttachmentData> for NetworkService {
    async fn start(
        &self,
        context: &CallContext<'_>,
        _: Packet<b::ExportRef, AttachmentData>,
    ) -> Result<Packet<w::Empty, AttachmentData>, CallError> {
        self.plane.reload_from_host(context).await?;
        self.plane.set_running(true);
        Ok(Packet::default())
    }

    async fn stop(
        &self,
        _: &CallContext<'_>,
        _: Packet<b::StopRequest, AttachmentData>,
    ) -> Result<Packet<w::Empty, AttachmentData>, CallError> {
        self.plane.set_running(false);
        Ok(Packet::default())
    }

    async fn health(
        &self,
        _: &CallContext<'_>,
        _: Packet<b::ExportRef, AttachmentData>,
    ) -> Result<Packet<b::HealthResponse, AttachmentData>, CallError> {
        let cfg = self.plane.config();
        let running = self.plane.is_running();
        let mut reply = Packet::new(b::HealthResponse {
            healthy: running,
            status: if running { "ready" } else { "stopped" }.into(),
            details: None,
        });
        reply.message.details = Some(attach_json(
            &mut reply,
            &json!({
                "webfetch": { "enabled": cfg.webfetch.enabled },
                "websearch": {
                    "enabled": cfg.websearch.enabled,
                    "provider": cfg.websearch.provider.id(),
                    "has_endpoint_override": cfg.websearch.endpoint.is_some(),
                    "has_key": cfg.websearch.key.as_deref().is_some_and(|key| !key.is_empty()),
                },
            }),
        )?);
        Ok(reply)
    }
}

impl hook::Handler<CallContext<'_>, AttachmentData> for NetworkService {
    async fn intercept(
        &self,
        _: &CallContext<'_>,
        request: Packet<b::InterceptRequest, AttachmentData>,
    ) -> Result<Packet<b::InterceptResponse, AttachmentData>, CallError> {
        let mut reply = Packet::<b::InterceptResponse, AttachmentData>::default();
        if matches!(
            request.message.input,
            Some(b::intercept_request::Input::Visibility(_))
        ) {
            let cfg = self.plane.config();
            let tools: Vec<_> = [
                ("webfetch", cfg.webfetch.enabled),
                ("websearch", cfg.websearch.enabled),
            ]
            .into_iter()
            .filter(|(_, enabled)| !enabled)
            .map(|(name, _)| name.into())
            .collect();
            if !tools.is_empty() {
                reply.message.outcome = Some(b::intercept_response::Outcome::Visibility(
                    b::VisibilityOutcome {
                        decision: b::VisibilityDecision::Hide as i32,
                        tools,
                    },
                ));
            }
        }
        Ok(reply)
    }
}
