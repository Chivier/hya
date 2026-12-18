//! Native ABI v3 CLI driver and Global and Session BundleApi endpoints.

use hya_bus::conversion::{decode_body, json as attach_json};
use hya_bus::dispatch::bundle::{bundle_api, driver};
use hya_bus::serde_json::{Value, json};
use hya_bus::status::{STATUS_INVALID_ARGUMENT, STATUS_NOT_FOUND};
use hya_bus::wire::{
    self as w, bundle as b,
    handshake::{Concurrency, DescribeResponse, Export, Registration, registration},
};
use hya_bus::{AttachmentData, BundleAuthor, CallContext, CallError, Packet, Router};

type Reply<M> = Result<Packet<M, AttachmentData>, CallError>;

struct Example;

impl BundleAuthor for Example {
    fn new() -> Self {
        Self
    }

    fn describe(&self) -> DescribeResponse {
        DescribeResponse {
            concurrency: Concurrency::Concurrent as i32,
            exports: vec![Export {
                interface: "hya.native.v3.bundle.Driver".into(),
                interface_id: driver::ID,
                revision: driver::REVISION,
                handle: 1,
                name: "echo".into(),
                ..Default::default()
            }],
            registrations: vec![Registration {
                handle: 2,
                interface_id: bundle_api::ID,
                descriptor: Some(registration::Descriptor::Api(b::ApiRegistration {
                    endpoints: vec![
                        b::Endpoint {
                            id: "status".into(),
                            method: w::HttpMethod::Post as i32,
                            scope: b::ApiScope::Global as i32,
                            path: "/status".into(),
                            description: "Report the example bundle's status.".into(),
                        },
                        b::Endpoint {
                            id: "session".into(),
                            method: w::HttpMethod::Post as i32,
                            scope: b::ApiScope::Session as i32,
                            path: "/session".into(),
                            description: "Report the session the call is bound to.".into(),
                        },
                    ],
                })),
            }],
            ..Default::default()
        }
    }

    fn route(router: &mut Router<Self>) {
        hya_bus::register_interface!(router, driver);
        hya_bus::register_interface!(router, bundle_api);
    }
}

impl driver::Handler<CallContext<'_>, AttachmentData> for Example {
    async fn run(
        &self,
        _: &CallContext<'_>,
        request: Packet<b::RunRequest, AttachmentData>,
    ) -> Reply<b::RunResponse> {
        let args: Value = decode_body(&request, &request.message.args)?.unwrap_or_default();
        let text = args["text"].as_str().ok_or_else(|| CallError {
            code: STATUS_INVALID_ARGUMENT,
            message: "`text` is required".into(),
            detail: Vec::new(),
        })?;
        let text = if args["loud"].as_bool() == Some(true) {
            text.to_uppercase()
        } else {
            text.to_owned()
        };
        let mut stdout = String::new();
        for _ in 0..args["times"].as_u64().unwrap_or(1) {
            stdout.push_str(&text);
            stdout.push('\n');
        }
        Ok(Packet::new(b::RunResponse {
            stdout,
            ..Default::default()
        }))
    }
}

impl bundle_api::Handler<CallContext<'_>, AttachmentData> for Example {
    async fn handle(
        &self,
        _: &CallContext<'_>,
        request: Packet<b::HandleRequest, AttachmentData>,
    ) -> Reply<w::BundleApiResult> {
        let body: Value = decode_body(&request, &request.message.body)?.unwrap_or_default();
        let args = &body["args"];
        let stdout = match request.message.api.as_str() {
            "session" => {
                // Exercise a routed call beyond the ordinary client request timeout.
                let delay = args["delay_ms"].as_u64().unwrap_or(0);
                std::thread::sleep(std::time::Duration::from_millis(delay));
                let session = request.message.session.as_deref().unwrap_or_default();
                let cwd = body["cwd"].as_str().unwrap_or_default();
                format!("session {session}\ncwd {cwd}\n")
            }
            "status" => {
                let name = args["name"].as_str().unwrap_or("example");
                format!("{name}: ok\n")
            }
            _ => return Err(STATUS_NOT_FOUND.into()),
        };
        let mut reply = Packet::new(w::BundleApiResult {
            status: 200,
            ..Default::default()
        });
        reply.message.body = Some(attach_json(
            &mut reply,
            &json!({ "stdout": stdout, "stderr": "", "exit_code": 0 }),
        )?);
        Ok(reply)
    }
}

hya_bus::export_native_bundle_v3!(Example, id = "hya/cli-driver-example", version = "0.2.7");

#[cfg(test)]
mod tests {
    use super::*;
    use bundle_api::Handler as _;
    use driver::Handler as _;
    use hya_bus::test_host::TestHost;

    #[tokio::test]
    async fn driver_and_session_endpoint_use_v3_attachments() -> Result<(), CallError> {
        let host = TestHost::new("hya/cli-driver-example");
        let ctx = host.context();
        let mut driver = Packet::<b::RunRequest, AttachmentData>::default();
        driver.message.args = Some(attach_json(
            &mut driver,
            &json!({"text": "go", "times": 2, "loud": true}),
        )?);
        assert_eq!(Example.run(&ctx, driver).await?.message.stdout, "GO\nGO\n");

        let mut request = Packet::new(b::HandleRequest {
            api: "session".into(),
            session: Some("session-test".into()),
            ..Default::default()
        });
        request.message.body = Some(attach_json(&mut request, &json!({"cwd": "/project"}))?);
        let reply = Example.handle(&ctx, request).await?;
        let body: Option<Value> = decode_body(&reply, &reply.message.body)?;
        assert_eq!(
            body,
            Some(json!({
                "stdout": "session session-test\ncwd /project\n",
                "stderr": "",
                "exit_code": 0,
            }))
        );
        Ok(())
    }
}
