//! Process-provider discovery, account persistence and OAuth through the app.
#![allow(clippy::unwrap_used, clippy::expect_used)]
use super::{
    auth::AuthCredential,
    config::{ConfigEditError, SavedProviderKey, provider_checks},
    provider_registry::ProviderKinds,
};
use crate::app::installed_bundle_refresh::ActiveBundles;
use crate::app::provider_loader::load_from_active;
use crate::bundle::{BundleSource, SourceFile, prepare::prepare_package};
use crate::provider::OAuthError;
use crate::provider::{OAuthLoginRequest, ReqwestOAuthHttpClient};
use std::{path::Path, sync::Arc, time::Duration};

// Start each mock in a private test process. Parallel native-loader
// fixtures and provider startup must not depend on one another's lifetime.
/// Loads two mock process providers: `cli-proc` declares
/// `endpoint: none`, `http-proc` declares nothing.
async fn endpoint_kinds() -> Arc<ProviderKinds> {
    const MOCK_PY: &str = r#"import json, sys
for line in sys.stdin:
    msg = json.loads(line)
    if msg.get("method") == "initialize":
        base = {"aliases": [], "description": "mock", "min_output_tokens": 1}
        sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": msg["id"], "result": {
            "protocol_version": 1,
            "plugin": {"id": "mock-endpoint", "version": "0.1.0", "kind": "bun"},
            "tools": [], "hooks": [],
            "providers": [
                dict(base, kind="cli-proc", endpoint="none", supports_subscription_auth=True),
                dict(base, kind="http-proc"),
            ],
        }}) + "\n")
        sys.stdout.flush()
    elif msg.get("method") == "shutdown":
        sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": msg["id"], "result": {}}) + "\n")
        sys.stdout.flush()
        break
"#;
    let prepared = prepare_package(BundleSource::new(
        "mock-endpoint",
        vec![
            SourceFile::new(
                "bundle.yaml",
                r#"kind: Bundle
schema_version: 2
identity:
  id: test/provider-endpoint
  version: 0.1.0
  publisher: test
namespace: mock-endpoint
runtime:
  kind: js
  mode: process
  command: [python3, '${BUNDLE_ROOT}/dist/main.py']
  capabilities: [providers]
assets:
  - { id: main, path: dist/main.py }
"#
                .as_bytes(),
            ),
            SourceFile::new("dist/main.py", MOCK_PY.as_bytes()),
        ],
    ))
    .unwrap();
    let active = ActiveBundles {
        installed: vec![prepared],
        ..Default::default()
    };
    load_from_active(&active).await.unwrap()
}

#[tokio::test]
async fn a_provider_whose_kind_declares_no_endpoint_needs_no_base_url() -> anyhow::Result<()> {
    let Some(_home) = crate::app::test_env::isolated_home(
        a_provider_whose_kind_declares_no_endpoint_needs_no_base_url,
    )?
    else {
        return Ok(());
    };
    let kinds = endpoint_kinds().await;
    provider_checks::assert_endpoint_policy(&kinds)
}

#[tokio::test]
async fn removing_the_endpoint_preserves_models_that_override_the_protocol() -> anyhow::Result<()> {
    let Some(_home) = crate::app::test_env::isolated_home(
        removing_the_endpoint_preserves_models_that_override_the_protocol,
    )?
    else {
        return Ok(());
    };
    use crate::app::provider_control::persist_provider_upsert;
    let kinds = endpoint_kinds().await;
    let dir = tempfile::tempdir().unwrap();
    let cfg = dir.path().join("config.toml");
    let models = dir.path().join("models.toml");
    let before = "schema_version = 1\n[providers.agy]\nkind = 'cli-proc'\nbase_url = 'https://models.example'\nmodels = [{id = 'web', kind = 'openai'}]\n";
    std::fs::write(&cfg, "schema_version = 3\n").unwrap();
    std::fs::write(&models, before).unwrap();
    let result = persist_provider_upsert(
        &cfg,
        "agy",
        "cli-proc",
        "",
        SavedProviderKey::Keep,
        None,
        None,
        &kinds,
    )
    .await;
    assert_eq!(std::fs::read_to_string(&models).unwrap(), before);
    assert!(matches!(result, Err(ConfigEditError::Invalid(e)) if e.contains("requires base_url")));
    Ok(())
}

async fn mock_oauth_kinds(redirect_file: &Path) -> Arc<ProviderKinds> {
    let server_py = format!(
        r#"import json, sys
REDIRECT_FILE = {redirect_file:?}

def reply(rid, result=None, error=None):
    frame = {{"jsonrpc": "2.0", "id": rid}}
    if error is not None:
        frame["error"] = error
    else:
        frame["result"] = result
    sys.stdout.write(json.dumps(frame) + "\n")
    sys.stdout.flush()

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    rid = msg.get("id")
    method = msg.get("method")
    params = msg.get("params") or {{}}
    if method == "initialize":
        reply(rid, {{
            "protocol_version": 1,
            "plugin": {{"id": "mock-oauth-prov", "version": "0.1.0", "kind": "bun"}},
            "hooks": [],
            "tools": [],
            "providers": [{{
                "kind": "mock-oauth-anthropic",
                "aliases": [],
                "description": "Mock OAuth process provider",
                "min_output_tokens": 1,
                "prompt_cache": True,
                "tool_images": True,
                "reasoning_replay": "none",
                "reasoning_variant_labels": [],
                "supports_subscription_auth": True,
                "oauth": {{
                    "oauth_type": "mock-claude-plan",
                    "default_base_url": "https://api.anthropic.com/v1",
                    "default_model": "claude-sonnet-4-6",
                    "supports_loopback": True,
                    "supports_manual_code": True,
                    "supports_revoke": False,
                    "loopback_path": "/callback",
                    "authorize_origins": ["https://claude.ai"]
                }}
            }}, {{
                "kind": "mock-revocable",
                "description": "Mock revocable OAuth process provider",
                "oauth": {{
                    "oauth_type": "mock-revocable",
                    "default_base_url": "https://api.anthropic.com/v1",
                    "default_model": "claude-sonnet-4-6",
                    "supports_manual_code": True,
                    "supports_revoke": True,
                    "authorize_origins": ["https://claude.ai"]
                }}
            }}]
        }})
    elif method == "provider/oauth_start":
        assert params["oauth_type"] == "mock-claude-plan"
        if params["loopback"]:
            with open(REDIRECT_FILE, "w") as f:
                f.write(params["redirect_uri"] + "\nstate-xyz\n")
        else:
            assert "redirect_uri" not in params
        reply(rid, {{
            "flow_id": "flow-1",
            "authorize_url": "https://claude.ai/oauth/authorize?state=state-xyz",
            "state": "state-xyz",
            "loopback": params["loopback"]
        }})
    elif method == "provider/oauth_exchange":
        assert params["flow_id"] == "flow-1"
        assert params["code"] == "cb-code-99"
        assert params["state"] == "state-xyz"
        reply(rid, {{
            "credential": {{
                "oauth_type": "mock-claude-plan",
                "client_id": "cid-1",
                "access_token": "sk-ant-oat01-initial",
                "refresh_token": "sk-ant-ort01-initial",
                "expires_at": "2000-01-01T00:00:00Z",
                "account_id": "acct-42"
            }}
        }})
    elif method == "provider/oauth_refresh":
        if params["refresh_token"] == "sk-ant-ort01-revoked":
            reply(rid, {{
                "error": {{"kind": "needs_login", "message": "invalid_grant"}}
            }})
        elif params["refresh_token"] == "temporary-outage":
            reply(rid, {{
                "error": {{"kind": "network", "message": "token endpoint unavailable"}}
            }})
        else:
            assert params["refresh_token"] in ("sk-ant-ort01-initial", "malformed-expiry")
            reply(rid, {{
                "credential": {{
                    "oauth_type": "mock-claude-plan",
                    "client_id": "cid-1",
                    "access_token": "sk-ant-oat01-refreshed",
                    "refresh_token": "sk-ant-ort01-rotated",
                    "expires_at": "tomorrow" if params["refresh_token"] == "malformed-expiry" else "2099-01-02T00:00:00Z"
                }}
            }})
    elif method == "provider/oauth_revoke":
        assert params["oauth_type"] == "mock-revocable"
        if params["refresh_token"] == "fail":
            reply(rid, {{"ok": False, "error": {{"kind": "network"}}}})
        else:
            assert params["refresh_token"] == "success"
            reply(rid, {{"ok": True}})
    elif method == "provider/models":
        cred = params.get("credential") or {{}}
        assert cred.get("token") == "sk-ant-oat01-refreshed"
        assert cred.get("oauth_type") == "mock-claude-plan"
        assert cred.get("account_id") == "acct-42"
        if params["provider_id"] == "catalog-relay":
            assert params["base_url"] == "https://relay.invalid/v1"
            headers = params["headers"]
            assert len(headers) == 2
            assert {{name.lower(): value for name, value in headers.items()}} == {{
                "x-tenant": "account",
                "x-provider": "keep"
            }}
        reply(rid, {{
            "auth": "credentialed",
            "models": [{{"id": "claude-sonnet-4-6"}}],
            "error": None
        }})
    elif method == "shutdown":
        reply(rid, {{}})
        break
"#,
        redirect_file = redirect_file.display().to_string(),
    );

    let prepared = prepare_package(BundleSource::new(
        "mock-oauth-prov",
        vec![
            SourceFile::new(
                "bundle.yaml",
                r#"kind: Bundle
schema_version: 2
identity:
  id: test/mock-oauth-anthropic
  version: 0.1.0
  publisher: test
namespace: mock-oauth-prov
runtime:
  kind: js
  mode: process
  command: [python3, '${BUNDLE_ROOT}/dist/main.py']
  capabilities: [providers]
assets:
  - { id: main, path: dist/main.py }
"#
                .as_bytes(),
            ),
            SourceFile::new("dist/main.py", server_py.as_bytes()),
        ],
    ))
    .unwrap();
    let active = ActiveBundles {
        installed: vec![prepared],
        ..Default::default()
    };
    load_from_active(&active).await.unwrap()
}

#[tokio::test]
async fn manual_oauth_login_times_out_and_runtime_exits_with_stdin_open() {
    const CHILD: &str = "HYA_TEST_IDLE_OAUTH_STDIN";
    if std::env::var_os(CHILD).is_none() {
        let mut child = tokio::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                std::thread::current().name().unwrap(),
                "--nocapture",
            ])
            .env(CHILD, "1")
            .stdin(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let _open_stdin = child.stdin.take().unwrap();
        let output = tokio::time::timeout(Duration::from_secs(5), child.wait_with_output())
            .await
            .expect("login runtime did not shut down while stdin was open")
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{stderr}");
        assert!(stderr.contains("Paste code#state or the full callback URL"));
        return;
    }

    let tmp = tempfile::tempdir().unwrap();
    let kinds = mock_oauth_kinds(&tmp.path().join("redirect.txt")).await;
    let flow = kinds.auth_flow("mock-claude-plan").unwrap();
    let err = flow
        .login(
            OAuthLoginRequest {
                client_id: None,
                login_hint: None,
                id_token_hint: None,
                loopback: false,
                browser: Some(false),
                timeout: Duration::from_millis(40),
                interaction: std::sync::Arc::new(crate::provider::login::TerminalLoginInteraction),
            },
            Arc::new(ReqwestOAuthHttpClient::new().unwrap()),
        )
        .await
        .unwrap_err();
    assert!(matches!(err, OAuthError::Timeout(_)));
}

#[tokio::test]
async fn process_oauth_discovery_refreshes_expired_login_before_model_rpc() {
    let tmp = tempfile::tempdir().unwrap();
    let redirect_file = tmp.path().join("redirect.txt");
    let kinds = mock_oauth_kinds(&redirect_file).await;
    let (store, cred) =
        provider_checks::assert_discovery_and_refresh(tmp.path(), redirect_file, &kinds).await;
    for (oauth_type, token, expected_warning) in [
        ("unavailable", "unused", Some("flow was unavailable")),
        ("mock-claude-plan", "unused", None),
        (
            "mock-revocable",
            "fail",
            Some("revocation was not confirmed"),
        ),
        ("mock-revocable", "success", None),
        ("chatgpt-plan", "unused", Some("ChatGPT Settings")),
    ] {
        let mut credential = cred.clone();
        credential.oauth_type = oauth_type.into();
        credential.refresh_token = token.into();
        let id = store
            .save("logout-test", &AuthCredential::OAuth(credential))
            .unwrap();
        let logout = store.begin_logout("logout-test", id).unwrap().unwrap();
        let warning = crate::app::oauth::logout_with_http(logout, false, Some(&kinds), || {
            assert_eq!(oauth_type, "mock-revocable");
            Ok(Arc::new(
                crate::provider::ReqwestOAuthHttpClient::new().unwrap(),
            ))
        })
        .await
        .unwrap();
        match expected_warning {
            Some(expected) => assert!(warning.unwrap().contains(expected)),
            None => assert_eq!(warning, None),
        }
        assert!(matches!(
            store.load("logout-test").unwrap(),
            Some(AuthCredential::SignedOut(_))
        ));
    }
}
