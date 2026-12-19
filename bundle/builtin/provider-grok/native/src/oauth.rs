//! xAI OAuth device authorization over the host control plane.
use std::time::{Duration, Instant};

use hya_bus::{
    CallContext, CallError,
    status::{STATUS_DEADLINE_EXCEEDED, STATUS_INVALID_ARGUMENT},
    wire::provider::{self as p, OAuthOperation, o_auth_step_response::Outcome},
};
use hya_provider_openai_core::{
    codec::abi::Auth,
    oauth_support::{json_str, missing, post, save, secret, text},
};

const CLIENT_ID: &str = "b1a00492-073a-47ea-816f-4c329264a828";
const DEVICE_CODE_URL: &str = "https://auth.x.ai/oauth2/device/code";
const TOKEN_URL: &str = "https://auth.x.ai/oauth2/token";
const SCOPE: &str = "openid profile email offline_access grok-cli:access api:access conversations:read conversations:write";
const DEVICE_GRANT: &str = "urn:ietf:params:oauth:grant-type:device_code";

/// Pending Grok Build device-code flow.
pub struct GrokAuthFlow {
    device: u64,
    interval: u64,
    deadline: Option<Instant>,
}

impl Auth for GrokAuthFlow {
    fn registration() -> Option<p::OAuthRegistration> {
        Some(p::OAuthRegistration {
            oauth_type: "grok-build".into(),
            default_base_url: "https://cli-chat-proxy.grok.com/v1".into(),
            default_model: "grok-4.5".into(),
            protocol_handle: 1,
            http_origins: vec!["https://auth.x.ai".into(), "https://accounts.x.ai".into()],
            ..Default::default()
        })
    }

    async fn start(
        context: &CallContext<'_>,
        flow: u64,
        input: p::StartRequest,
    ) -> Result<(Option<Self>, Outcome), CallError> {
        match input.operation() {
            OAuthOperation::OauthOperationRefresh => {
                let token = input.credential_token.ok_or(STATUS_INVALID_ARGUMENT)?;
                let response = post(
                    context,
                    flow,
                    TOKEN_URL,
                    vec![
                        text("grant_type", "refresh_token"),
                        text("client_id", CLIENT_ID),
                        secret("refresh_token", token),
                    ],
                    None,
                    &[],
                )
                .await?;
                Ok((
                    None,
                    save(context, flow, response, Some(token), None).await?,
                ))
            }
            OAuthOperation::OauthOperationLogin if !input.loopback => {
                let response = post(
                    context,
                    flow,
                    DEVICE_CODE_URL,
                    vec![text("client_id", CLIENT_ID), text("scope", SCOPE)],
                    None,
                    &["device_code"],
                )
                .await?
                .success()?;
                let device = *response
                    .tokens
                    .get("device_code")
                    .ok_or_else(|| missing("device_code"))?;
                let url = json_str(&response.body, "verification_uri_complete")
                    .or_else(|| json_str(&response.body, "verification_uri"))
                    .unwrap_or("https://accounts.x.ai/device");
                let interval = response.body["interval"].as_u64().unwrap_or(5).max(1);
                let deadline = response.body["expires_in"]
                    .as_u64()
                    .map(|seconds| {
                        Instant::now()
                            .checked_add(Duration::from_secs(seconds))
                            .ok_or(STATUS_INVALID_ARGUMENT)
                    })
                    .transpose()?;
                Ok((
                    Some(Self {
                        device,
                        interval,
                        deadline,
                    }),
                    Outcome::Prompt(p::OAuthPrompt {
                        url: url.into(),
                        verification_code: json_str(&response.body, "user_code").map(str::to_owned),
                        ..Default::default()
                    }),
                ))
            }
            _ => Err(STATUS_INVALID_ARGUMENT.into()),
        }
    }

    async fn advance(
        &mut self,
        context: &CallContext<'_>,
        input: p::AdvanceRequest,
    ) -> Result<Outcome, CallError> {
        if self
            .deadline
            .is_some_and(|deadline| Instant::now() >= deadline)
        {
            return Err(STATUS_DEADLINE_EXCEEDED.into());
        }
        let response = post(
            context,
            input.flow,
            TOKEN_URL,
            vec![
                text("grant_type", DEVICE_GRANT),
                text("client_id", CLIENT_ID),
                secret("device_code", self.device),
            ],
            None,
            &[],
        )
        .await?;
        match json_str(&response.body, "error") {
            Some("authorization_pending") => {}
            Some("slow_down") => self.interval = self.interval.saturating_add(5).min(30),
            _ if response.tokens.contains_key("access_token") => {
                return save(context, input.flow, response, None, None).await;
            }
            _ if !(200..300).contains(&response.status) => return Err(response.error()),
            _ => {}
        }
        Ok(Outcome::PollAfterMillis(self.interval.saturating_mul(1000)))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use hya_bus::{BundleAuthor, Packet, dispatch::provider::oauth::Handler, test_host::TestHost};
    use serde_json::json;

    mod auth_host {
        include!("../../../provider-openai/native/core/tests/support/auth_host.rs");
    }

    fn refresh() -> p::StartRequest {
        p::StartRequest {
            handle: u64::MAX,
            operation: p::OAuthOperation::OauthOperationRefresh as i32,
            credential_token: Some(44),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn parses_token_expiry_from_public_host_metadata() {
        let host = TestHost::new("hya/provider-grok");
        auth_host::post(
            &host,
            200,
            json!({"expires_in": 3600}),
            &[("access_token", 30), ("refresh_token", 32)],
        );
        auth_host::receipt(&host, None);
        let (_, outcome) = GrokAuthFlow::start(&host.context(), 7, refresh())
            .await
            .unwrap();
        assert!(
            matches!(outcome, Outcome::Credential(receipt) if receipt.credential_handle == 98 && receipt.expires_at_millis.is_some())
        );
    }

    #[tokio::test]
    async fn requires_refresh_token() {
        let host = TestHost::new("hya/provider-grok");
        auth_host::post(
            &host,
            200,
            json!({"expires_in": 60}),
            &[("device_code", 24)],
        );
        let (state, _) = GrokAuthFlow::start(
            &host.context(),
            7,
            p::StartRequest {
                operation: p::OAuthOperation::OauthOperationLogin as i32,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let mut state = state.unwrap();
        auth_host::post(
            &host,
            200,
            json!({"expires_in": 60}),
            &[("access_token", 31)],
        );
        let error = state
            .advance(
                &host.context(),
                p::AdvanceRequest {
                    flow: 7,
                    ..Default::default()
                },
            )
            .await
            .unwrap_err();
        assert!(error.to_string().contains("refresh_token"));
    }

    #[tokio::test]
    async fn grok_refresh_refuses_another_auth_handle_without_network_call() {
        let host = TestHost::new("hya/provider-grok");
        let bundle = crate::Bundle::new();
        let error = bundle
            .start(
                &host.context(),
                Packet::new(p::StartRequest {
                    handle: 2,
                    ..refresh()
                }),
            )
            .await
            .unwrap_err();
        assert_eq!(error.code, hya_bus::status::STATUS_NOT_FOUND);
    }

    #[tokio::test]
    async fn grok_refresh_bounds_and_sanitizes_upstream_errors() {
        let host = TestHost::new("hya/provider-grok");
        for (status, code) in [(500, "server_error"), (403, "forbidden")] {
            auth_host::post(
                &host,
                status,
                json!({
                    "error": code, "error_description": "X".repeat(500), "unrelated": "never-reflect",
                }),
                &[],
            );
            let result = GrokAuthFlow::start(&host.context(), 7, refresh()).await;
            let message = result.err().unwrap().to_string();
            assert!(message.contains(code));
            assert!(!message.contains("never-reflect"));
            assert!(message.len() < 240);
        }
    }

    #[tokio::test]
    async fn grok_device_slow_down_then_stores_rotated_credentials() {
        let host = TestHost::new("hya/provider-grok");
        let bundle = crate::Bundle::new();
        let context = host.context();
        auth_host::post(
            &host,
            200,
            json!({
                "verification_uri":"https://accounts.x.ai/device","user_code":"CODE","interval":1,
            }),
            &[("device_code", 37)],
        );
        let start = bundle
            .start(
                &context,
                Packet::new(p::StartRequest {
                    operation: p::OAuthOperation::OauthOperationLogin as i32,
                    credential_token: None,
                    ..refresh()
                }),
            )
            .await
            .unwrap()
            .message;
        assert!(
            matches!(start.outcome, Some(Outcome::Prompt(prompt)) if prompt.verification_code.as_deref() == Some("CODE"))
        );
        let flow = start.flow;
        auth_host::post(&host, 400, json!({"error":"slow_down"}), &[]);
        let reply = bundle
            .advance(
                &context,
                Packet::new(p::AdvanceRequest {
                    flow,
                    ..Default::default()
                }),
            )
            .await
            .unwrap()
            .message;
        assert_eq!(reply.outcome, Some(Outcome::PollAfterMillis(6000)));
        auth_host::post(
            &host,
            200,
            json!({"expires_in": 60}),
            &[("access_token", 41), ("refresh_token", 42)],
        );
        auth_host::receipt(&host, None);
        let reply = bundle
            .advance(
                &context,
                Packet::new(p::AdvanceRequest {
                    flow,
                    ..Default::default()
                }),
            )
            .await
            .unwrap()
            .message;
        assert!(matches!(reply.outcome, Some(Outcome::Credential(_))));
    }
}
