use std::collections::BTreeMap;

use hya_bus::{
    AttachmentData, BundleAuthor, Packet,
    dispatch::provider::oauth::{self, Handler},
    status::STATUS_NOT_FOUND,
    test_host::TestHost,
};
use serde_json::json;

use super::*;

mod auth_host {
    include!("../../../../provider-openai/native/core/tests/support/auth_host.rs");
}

const CLIENT: &str = "oaiapp_test";
const HOST_ID: &str = "urn:uuid:da238c8b-4760-4536-8e19-dfd16b843536";

fn login(client_id: Option<&str>) -> p::StartRequest {
    p::StartRequest {
        handle: u64::MAX,
        operation: OAuthOperation::OauthOperationLogin as i32,
        loopback: true,
        redirect_uri: Some("http://localhost:1455/auth/callback".into()),
        client_id: client_id.map(str::to_owned),
        host_id: Some(HOST_ID.into()),
        ..Default::default()
    }
}

fn refresh(client_id: Option<&str>) -> p::StartRequest {
    p::StartRequest {
        handle: u64::MAX,
        operation: OAuthOperation::OauthOperationRefresh as i32,
        credential_token: Some(44),
        client_id: client_id.map(str::to_owned),
        ..Default::default()
    }
}

fn callback(client_id: Option<&str>) -> p::AdvanceRequest {
    let redirect_params = client_id
        .into_iter()
        .map(|id| ("client_id".into(), id.into()))
        .collect();
    p::AdvanceRequest {
        flow: 7,
        redirect_token: Some(58),
        redirect_params,
    }
}

fn pending_login(flow: Option<ChatGptAuthFlow>) -> Login {
    let Some(ChatGptAuthFlow(Flow::Login(login))) = flow else {
        panic!("expected a pending login")
    };
    login
}

#[tokio::test]
async fn authorization_uses_dynamic_or_saved_client_and_loopback_ip() {
    let host = TestHost::new("hya/openai-oauth");
    let registration = ChatGptAuthFlow::registration().unwrap();
    assert_eq!(registration.oauth_type, "chatgpt-plan");
    assert_eq!(registration.default_model, "gpt-6.2-sol");
    assert_eq!(registration.default_base_url, RESOURCE);
    assert!(registration.supports_loopback && registration.loopback_only);
    assert_eq!(registration.http_origins, [AUTH_ORIGIN]);
    let mut previous_state = None;
    let mut previous_nonce = None;
    for (saved, expected, hint) in [
        (None, DYNAMIC_CLIENT, Some("Hya")),
        (Some(CLIENT), CLIENT, None),
    ] {
        let (pending, outcome) = ChatGptAuthFlow::start(&host.context(), 7, login(saved))
            .await
            .unwrap();
        let pending = pending_login(pending);
        let Outcome::Prompt(prompt) = outcome else {
            panic!("expected a prompt")
        };
        let url = Url::parse(&prompt.url).unwrap();
        let fields: BTreeMap<_, _> = url.query_pairs().into_owned().collect();
        assert_eq!(url.origin().ascii_serialization(), AUTH_ORIGIN);
        assert_eq!(url.path(), "/api/accounts/authorize");
        assert_eq!(fields["client_id"], expected);
        assert_eq!(fields.get("agent_name_hint").map(String::as_str), hint);
        assert!(!fields.contains_key("login_hint"));
        assert!(prompt.secret_query.is_empty());
        assert_eq!(fields["ext_agent_host_id"], HOST_ID);
        assert_eq!(
            fields["redirect_uri"],
            "http://127.0.0.1:1455/auth/callback"
        );
        assert_eq!(fields["scope"], SCOPE);
        assert_eq!(fields["response_type"], "code");
        assert_eq!(fields["resource"], RESOURCE);
        assert_eq!(fields["code_challenge_method"], "S256");
        assert!(!fields["code_challenge"].is_empty());
        assert_eq!(fields["nonce"], pending.nonce);
        assert_eq!(
            prompt.callback_state.as_deref(),
            Some(fields["state"].as_str())
        );
        assert!(prompt.loopback);
        assert_ne!(fields["nonce"], fields["state"]);
        assert_ne!(previous_nonce, Some(fields["nonce"].clone()));
        assert_ne!(previous_state, prompt.callback_state);
        previous_state = prompt.callback_state;
        previous_nonce = Some(fields["nonce"].clone());
    }
}

#[tokio::test]
async fn authorization_hints_only_target_saved_clients_and_keep_the_id_token_out_of_the_url() {
    let host = TestHost::new("hya/openai-oauth");
    let email = "test+account@example.com";
    let token = 802_722_529;
    for client in [None, Some(DYNAMIC_CLIENT), Some(CLIENT)] {
        let request = p::StartRequest {
            login_hint: Some(email.into()),
            id_token_hint: Some(token),
            ..login(client)
        };
        let (_, outcome) = ChatGptAuthFlow::start(&host.context(), 7, request)
            .await
            .unwrap();
        let Outcome::Prompt(prompt) = outcome else {
            panic!("expected a prompt")
        };
        assert!(!prompt.url.contains("id_token_hint"));
        assert!(!prompt.url.contains(&token.to_string()));
        let url = Url::parse(&prompt.url).unwrap();
        let fields: BTreeMap<_, _> = url.query_pairs().into_owned().collect();
        if client == Some(CLIENT) {
            assert_eq!(fields["login_hint"], email);
            assert!(!fields.contains_key("agent_name_hint"));
            assert_eq!(
                prompt.secret_query,
                [("id_token_hint".into(), token)].into()
            );
        } else {
            assert!(!fields.contains_key("login_hint"));
            assert!(prompt.secret_query.is_empty());
        }
    }
}

#[tokio::test]
async fn rejects_old_host_and_wrong_callback_path() {
    let host = TestHost::new("hya/openai-oauth");
    let mut request = login(None);
    request.host_id = None;
    let error = ChatGptAuthFlow::start(&host.context(), 7, request)
        .await
        .err()
        .unwrap();
    assert_eq!(error.code, STATUS_FAILED_PRECONDITION);
    assert!(error.message.contains("too old"));
    let mut request = login(None);
    request.redirect_uri = Some("http://localhost:1455/callback".into());
    let error = ChatGptAuthFlow::start(&host.context(), 7, request)
        .await
        .err()
        .unwrap();
    assert_eq!(error.code, STATUS_INVALID_ARGUMENT);
}

#[tokio::test]
async fn requires_an_issued_client_and_rejects_a_changed_client() {
    let host = TestHost::new("hya/openai-oauth");
    for (saved, callback_id, expected) in [
        (None, None, "incomplete"),
        (None, Some(""), "incomplete"),
        (None, Some(DYNAMIC_CLIENT), "incomplete"),
        (Some(CLIENT), Some("oaiapp_other"), "does not match"),
    ] {
        let (pending, _) = ChatGptAuthFlow::start(&host.context(), 7, login(saved))
            .await
            .unwrap();
        let error = pending
            .unwrap()
            .advance(&host.context(), callback(callback_id))
            .await
            .unwrap_err();
        assert_eq!(error.code, STATUS_INVALID_ARGUMENT);
        assert!(error.message.contains(expected), "{error}");
    }
}

#[tokio::test]
async fn exchange_form_reuses_the_exact_authorize_redirect_and_pkce_verifier() {
    let host = TestHost::new("hya/openai-oauth");
    let (pending, _) = ChatGptAuthFlow::start(&host.context(), 7, login(None))
        .await
        .unwrap();
    let pending = pending_login(pending);
    assert_eq!(
        pending.exchange_form(CLIENT, 58),
        [
            text("grant_type", "authorization_code"),
            text("client_id", CLIENT),
            secret("code", 58),
            text("code_verifier", &pending.verifier),
            text("redirect_uri", "http://127.0.0.1:1455/auth/callback"),
            text("resource", RESOURCE),
        ]
    );
}

#[tokio::test]
async fn callback_saves_credentials_only_with_valid_grant_and_claims() {
    let host = TestHost::new("hya/openai-oauth");
    for (field, value, expected) in [
        (
            "scope",
            json!("openid profile"),
            "plan usage was not granted",
        ),
        ("aud", json!("oaiapp_other"), "audience"),
        ("nonce", json!("wrong"), "nonce"),
        ("exp", json!(0), "unexpired"),
        ("iss", json!("https://example.com"), "issuer"),
        ("sub", json!(""), "subject"),
        ("aud", json!(CLIENT), ""),
        ("aud", json!([CLIENT]), ""),
    ] {
        let (pending, _) = ChatGptAuthFlow::start(&host.context(), 7, login(Some(CLIENT)))
            .await
            .unwrap();
        let pending = pending_login(pending);
        let mut body = json!({
            "scope": SCOPE,
            "expires_in": 3600,
            "id_token_claims": {
                "iss": AUTH_ORIGIN, "aud": CLIENT, "nonce": pending.nonce,
                "sub": "fixture-account", "exp": now_millis() / 1000 + 3600,
            }
        });
        if field == "scope" {
            body[field] = value;
        } else {
            body["id_token_claims"][field] = value;
        }
        auth_host::post(
            &host,
            200,
            body,
            &[
                ("access_token", 31),
                ("refresh_token", 32),
                ("id_token", 33),
            ],
        );
        if expected.is_empty() {
            auth_host::receipt(&host, Some("fixture-account"));
            let outcome = pending
                .advance(&host.context(), callback(None))
                .await
                .unwrap();
            assert!(
                matches!(outcome, Outcome::Credential(receipt) if receipt.credential_handle == 98)
            );
        } else {
            let error = pending
                .advance(&host.context(), callback(None))
                .await
                .unwrap_err();
            assert!(error.message.contains(expected), "{error}");
        }
    }
}

#[tokio::test]
async fn refresh_sends_issued_client_and_uses_prior_refresh_token_if_omitted() {
    let host = TestHost::new("hya/openai-oauth");
    assert_eq!(
        refresh_form(CLIENT, 44),
        [
            text("grant_type", "refresh_token"),
            text("client_id", CLIENT),
            secret("refresh_token", 44),
            text("resource", RESOURCE),
        ]
    );
    auth_host::post(
        &host,
        200,
        json!({"expires_in": 3600}),
        &[("access_token", 31)],
    );
    auth_host::receipt(&host, None);
    let step = crate::Bundle::new()
        .start(&host.context(), Packet::new(refresh(Some(CLIENT))))
        .await
        .unwrap()
        .message;
    assert!(
        matches!(step.outcome, Some(Outcome::Credential(receipt)) if receipt.credential_handle == 98)
    );
}

#[tokio::test]
async fn refresh_without_client_id_requests_sign_in_again() {
    let host = TestHost::new("hya/openai-oauth");
    let error = ChatGptAuthFlow::start(&host.context(), 7, refresh(None))
        .await
        .err()
        .unwrap();
    assert_eq!(error.code, STATUS_FAILED_PRECONDITION);
    assert!(error.message.contains("Sign in with ChatGPT again"));
}

fn revoke(client_id: Option<&str>) -> Packet<p::RevokeRequest, AttachmentData> {
    Packet::new(p::RevokeRequest {
        handle: u64::MAX,
        credential_token: 44,
        client_id: client_id.map(str::to_owned),
    })
}

fn poll(flow: u64) -> Packet<p::AdvanceRequest, AttachmentData> {
    Packet::new(p::AdvanceRequest {
        flow,
        ..Default::default()
    })
}

fn empty_revoke_response(host: &TestHost) {
    host.script(
        oauth_host::POST,
        Ok(Packet::new(p::PostResponse {
            status: 200,
            ..Default::default()
        })),
    )
    .unwrap();
}

#[test]
fn advertises_oauth_revision_three_and_requires_oauth_host_revision_two() {
    let description = crate::Bundle::new().describe();
    let export = description
        .exports
        .iter()
        .find(|item| item.interface_id == oauth::ID)
        .unwrap();
    assert_eq!(export.revision, 3);
    assert_eq!(description.requires.len(), 1);
    assert_eq!(
        description.requires[0].interface,
        "hya.native.v3.provider.OAuthHost"
    );
    assert_eq!(description.requires[0].min_revision, 2);
    assert!(ChatGptAuthFlow::registration().unwrap().supports_revoke);
}

#[tokio::test]
async fn revoke_succeeds_on_an_empty_200() {
    let host = TestHost::new("hya/openai-oauth");
    let bundle = crate::Bundle::new();
    empty_revoke_response(&host);
    let step = bundle
        .revoke(&host.context(), revoke(Some(CLIENT)))
        .await
        .unwrap()
        .message;
    assert!(matches!(step.outcome, Some(Outcome::Revoked(_))));
    let error = bundle
        .advance(&host.context(), poll(step.flow))
        .await
        .unwrap_err();
    assert_eq!(error.code, STATUS_NOT_FOUND);
}

#[tokio::test]
async fn revoke_retries_503_then_succeeds_on_the_same_flow() {
    let host = TestHost::new("hya/openai-oauth");
    let bundle = crate::Bundle::new();
    auth_host::post(&host, 503, json!(null), &[]);
    empty_revoke_response(&host);
    let step = bundle
        .revoke(&host.context(), revoke(Some(CLIENT)))
        .await
        .unwrap()
        .message;
    assert_eq!(step.outcome, Some(Outcome::PollAfterMillis(1000)));
    let next = bundle
        .advance(&host.context(), poll(step.flow))
        .await
        .unwrap()
        .message;
    assert_eq!(next.flow, step.flow);
    assert!(matches!(next.outcome, Some(Outcome::Revoked(_))));
    let error = bundle
        .advance(&host.context(), poll(step.flow))
        .await
        .unwrap_err();
    assert_eq!(error.code, STATUS_NOT_FOUND);
}

#[tokio::test]
async fn revoke_gives_up_after_four_attempts() {
    let host = TestHost::new("hya/openai-oauth");
    let bundle = crate::Bundle::new();
    for _ in 0..4 {
        host.script(oauth_host::POST, Err(STATUS_UNAVAILABLE.into()))
            .unwrap();
    }
    let mut step = bundle
        .revoke(&host.context(), revoke(Some(CLIENT)))
        .await
        .unwrap()
        .message;
    for delay in [1000, 2000] {
        assert_eq!(step.outcome, Some(Outcome::PollAfterMillis(delay)));
        step = bundle
            .advance(&host.context(), poll(step.flow))
            .await
            .unwrap()
            .message;
    }
    assert_eq!(step.outcome, Some(Outcome::PollAfterMillis(4000)));
    let error = bundle
        .advance(&host.context(), poll(step.flow))
        .await
        .unwrap_err();
    assert_eq!(error.code, STATUS_UNAVAILABLE);
    let error = bundle
        .advance(&host.context(), poll(step.flow))
        .await
        .unwrap_err();
    assert_eq!(error.code, STATUS_NOT_FOUND);
}

#[tokio::test]
async fn revoke_reports_a_400_without_echoing_the_token() {
    let host = TestHost::new("hya/openai-oauth");
    let bundle = crate::Bundle::new();
    for (code, expected) in [
        ("invalid_request", "invalid_request"),
        ("fixture-refresh", "unknown_error"),
    ] {
        auth_host::post(
            &host,
            400,
            json!({"error": code, "error_description": "invalid token fixture-refresh"}),
            &[],
        );
        let error = bundle
            .revoke(&host.context(), revoke(Some(CLIENT)))
            .await
            .unwrap_err();
        assert_eq!(
            error.message,
            format!("ChatGPT revocation failed: HTTP 400: {expected}")
        );
        assert!(error.detail.is_empty());
    }
}

#[tokio::test]
async fn revoke_requires_an_issued_client_id() {
    let host = TestHost::new("hya/openai-oauth");
    let bundle = crate::Bundle::new();
    for client in [None, Some(""), Some(DYNAMIC_CLIENT)] {
        let error = bundle
            .revoke(&host.context(), revoke(client))
            .await
            .unwrap_err();
        assert_eq!(error.code, STATUS_FAILED_PRECONDITION);
    }
}
