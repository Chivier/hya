//! Assertions over private provider parsing and discovery, with a supplied registry.
#![allow(clippy::unwrap_used, clippy::expect_used)]
use super::*;
use crate::provider::{OAuthCredential, OAuthHttpClient, OAuthLoginRequest};
pub(in crate::app) fn assert_endpoint_policy(kinds: &ProviderKinds) -> anyhow::Result<()> {
    assert!(kinds.endpoint_optional("cli-proc"));
    assert!(!kinds.endpoint_optional("http-proc"));
    assert!(!kinds.endpoint_optional("openai"));

    // The file parses without base_url; the kind decides once known.
    let file = parse_models(
            "schema_version = 1\n[providers.agy]\nkind = \"cli-proc\"\n\n[providers.web]\nkind = \"http-proc\"\n",
        )
        .unwrap();
    let parsed = resolve_providers_filtered(&file, None, None, false).unwrap();
    assert!(parsed.iter().all(|p| p.base_url.is_empty()));
    assert_eq!(require_endpoint(kinds, "agy", "cli-proc", ""), Ok(()));
    assert_eq!(
        require_endpoint(kinds, "web", "http-proc", ""),
        Err("provider web requires base_url".into())
    );
    assert_eq!(
        require_endpoint(kinds, "web", "http-proc", "https://x.example"),
        Ok(())
    );

    // A per-model HTTP codec still needs an endpoint.
    let file = parse_models(
            "schema_version = 1\n[providers.agy]\nkind = 'cli-proc'\nmodels = [{ id = 'web', kind = 'openai' }]\n",
        ).unwrap();
    let parsed = resolve_providers_filtered(&file, None, None, false).unwrap();
    let plan = plan_one(
        &parsed[0],
        &ProviderCred::default(),
        kinds.protocol("cli-proc").unwrap(),
        &[],
        None,
        kinds,
    );
    assert!(matches!(plan, Err(e) if e.to_string().contains("requires base_url")));

    // A present base_url is still checked while parsing.
    let bad = parse_models(
        "schema_version = 1\n[providers.agy]\nkind = \"cli-proc\"\nbase_url = \"ftp://x\"\n",
    )
    .unwrap();
    assert!(resolve_providers_filtered(&bad, None, None, false).is_err());
    Ok(())
}

pub(in crate::app) async fn assert_discovery_and_refresh(
    tmp: &Path,
    redirect_file: PathBuf,
    kinds: &ProviderKinds,
) -> (JsonFileCredentialStore, OAuthCredential) {
    assert!(kinds.supports_oauth("mock-oauth-anthropic"));
    let oauth_kind = kinds.oauth_kind("mock-claude-plan").unwrap();
    assert_eq!(oauth_kind.flow.oauth_type(), "mock-claude-plan");
    assert!(oauth_kind.flow.supports_loopback());
    assert!(!oauth_kind.flow.requires_loopback());
    assert!(!oauth_kind.flow.supports_revoke());

    // Discovery honors OAuth account-level base_url and case-insensitive header overrides.
    {
        let relay_path = tmp.join("relay-auth.json");
        let relay_provider = ParsedProvider {
            id: "catalog-relay".into(),
            kind: "mock-oauth-anthropic".into(),
            base_url: "https://provider.invalid/v1".into(),
            headers: [
                ("x-tenant".into(), "default".into()),
                ("x-provider".into(), "keep".into()),
            ]
            .into(),
            ..Default::default()
        };
        JsonFileCredentialStore::new(relay_path.clone())
            .save_account(
                &relay_provider.id,
                &AuthCredential::OAuth(crate::provider::OAuthCredential {
                    oauth_type: "mock-claude-plan".into(),
                    client_id: Some("cid-1".into()),
                    access_token: "sk-ant-oat01-refreshed".into(),
                    refresh_token: "sk-ant-ort01-rotated".into(),
                    expires_at: "2099-01-02T00:00:00Z".into(),
                    account_id: Some("acct-42".into()),
                    id_token: None,
                }),
                crate::app::auth::SaveAccountOptions {
                    base_url: Some("https://relay.invalid/v1".into()),
                    headers: [("X-Tenant".into(), "account".into())].into(),
                    ..Default::default()
                },
            )
            .unwrap();
        let relay_cred = ProviderCred {
            saved: Some(relay_path),
            ..Default::default()
        };
        let protocol = kinds.protocol(&relay_provider.kind).unwrap().clone();
        let result = discover(kinds, &relay_provider, &relay_cred, protocol).await;
        assert_eq!(result.result, PCR::Models, "{:?}", result.error);
        assert_eq!(result.rows.unwrap()[0].id, "claude-sonnet-4-6");
    }

    let redirect_file_bg = redirect_file.clone();
    let callback_task = tokio::spawn(async move {
        for _ in 0..100 {
            if let Ok(content) = std::fs::read_to_string(&redirect_file_bg) {
                let mut lines = content.lines();
                if let (Some(uri), Some(state)) = (lines.next(), lines.next()) {
                    let url = format!("{uri}?code=cb-code-99&state={state}");
                    let resp = reqwest::get(&url).await.unwrap();
                    assert_eq!(resp.status(), 200);
                    return;
                }
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("timed out waiting for loopback redirect URI");
    });

    let http = Arc::new(crate::provider::ReqwestOAuthHttpClient::new().unwrap());
    let cred = oauth_kind
        .flow
        .login(
            OAuthLoginRequest {
                client_id: None,
                login_hint: None,
                id_token_hint: None,
                loopback: true,
                browser: Some(false),
                timeout: Duration::from_secs(15),
                interaction: std::sync::Arc::new(crate::provider::login::TerminalLoginInteraction),
            },
            Arc::clone(&http) as Arc<dyn OAuthHttpClient>,
        )
        .await
        .unwrap();
    callback_task.await.unwrap();
    assert_eq!(cred.access_token, "sk-ant-oat01-initial");
    assert_eq!(cred.refresh_token, "sk-ant-ort01-initial");
    assert_eq!(cred.account_id.as_deref(), Some("acct-42"));

    let path = tmp.join("auth.json");
    let store = JsonFileCredentialStore::new(path.clone());
    let provider = ParsedProvider {
        id: "anthropic".into(),
        kind: "mock-oauth-anthropic".into(),
        base_url: "https://api.anthropic.com/v1".into(),
        ..Default::default()
    };
    let account = store
        .save(&provider.id, &AuthCredential::OAuth(cred.clone()))
        .unwrap();
    let saved = ProviderCred {
        saved: Some(path.clone()),
        ..Default::default()
    };
    let protocol = kinds.protocol(&provider.kind).unwrap().clone();
    let result = discover(kinds, &provider, &saved, protocol).await;
    assert_eq!(result.result, PCR::Models, "{:?}", result.error);
    assert_eq!(result.rows.unwrap()[0].id, "claude-sonnet-4-6");

    let stored = store.load(&provider.id).unwrap().unwrap();
    let refreshed = stored.oauth().unwrap();
    assert_eq!(refreshed.access_token, "sk-ant-oat01-refreshed");
    assert_eq!(refreshed.refresh_token, "sk-ant-ort01-rotated");
    assert_eq!(refreshed.account_id.as_deref(), Some("acct-42"));

    // Verify probing independently refreshes a selected expired account.
    store
        .save(&provider.id, &AuthCredential::OAuth(cred.clone()))
        .unwrap();
    let models = tmp.join("models.toml");
    std::fs::write(&models, DEFAULT_MODELS_TOML).unwrap();
    let target = resolve_probe_target(
        kinds,
        Some(&path),
        Some(&models),
        &provider.id,
        &account.to_string(),
    )
    .await
    .unwrap();
    let route = target.credential.unwrap();
    assert_eq!(route.token.expose_secret(), "sk-ant-oat01-refreshed");
    assert_eq!(route.oauth_type.as_deref(), Some("mock-claude-plan"));

    let mut malformed = cred.clone();
    malformed.refresh_token = "malformed-expiry".into();
    let err = oauth_kind
        .flow
        .refresh(&malformed, Arc::clone(&http) as Arc<dyn OAuthHttpClient>)
        .await
        .unwrap_err();
    assert!(
        matches!(err, OAuthError::Protocol(msg) if msg.contains("expires_at must be RFC 3339"))
    );

    for (refresh_token, expected_auth, message) in [
        (
            "temporary-outage",
            PAS::Credentialed,
            "token endpoint unavailable",
        ),
        ("sk-ant-ort01-revoked", PAS::AuthRequired, "invalid_grant"),
    ] {
        let mut expired = cred.clone();
        expired.refresh_token = refresh_token.into();
        store
            .save(&provider.id, &AuthCredential::OAuth(expired))
            .unwrap();
        let saved = ProviderCred {
            token: Some(cred.access_token.clone()),
            ..saved.clone()
        };
        let protocol = kinds.protocol(&provider.kind).unwrap().clone();
        let outcome = discover(kinds, &provider, &saved, protocol).await;
        assert_eq!(outcome.auth, expected_auth);
        assert_eq!(outcome.result, PCR::Unavailable);
        assert!(outcome.rows.is_none());
        assert!(outcome.error.unwrap().contains(message));
    }

    (store, cred)
}
