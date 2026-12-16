use async_trait::async_trait;
use futures::future::BoxFuture;
use std::{fmt, sync::Arc, time::Duration};
use thiserror::Error;

#[derive(Clone, PartialEq, Eq)]
pub struct OAuthCredential {
    pub oauth_type: String,
    pub client_id: Option<String>,
    pub access_token: String,
    pub refresh_token: String,
    pub expires_at: String,
    pub account_id: Option<String>,
    pub id_token: Option<String>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OAuthHttpResponse {
    pub status: u16,
    pub body: String,
}
#[derive(Clone, Debug)]
pub struct OAuthLoginRequest {
    pub client_id: Option<String>,
    pub login_hint: Option<String>,
    pub id_token_hint: Option<secrecy::SecretString>,
    pub loopback: bool,
    pub browser: Option<bool>,
    pub timeout: Duration,
    /// Shows the flow's steps to the person and collects their answers.
    pub interaction: Arc<dyn crate::provider::login::LoginInteraction>,
}

impl fmt::Debug for OAuthCredential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OAuthCredential")
            .field("oauth_type", &self.oauth_type)
            .field("client_id", &self.client_id)
            .field("access_token", &"[REDACTED]")
            .field("refresh_token", &"[REDACTED]")
            .field("expires_at", &self.expires_at)
            .field("account_id", &self.account_id)
            .field("id_token", &self.id_token.as_ref().map(|_| "[REDACTED]"))
            .finish()
    }
}

#[derive(Debug, Error)]
pub enum OAuthError {
    #[error(
        "OAuth credentials for provider '{provider}' require re-login ({reason}). Run: hya oauth login --provider {provider} --type {oauth_type}"
    )]
    NeedsLogin {
        provider: String,
        oauth_type: String,
        reason: String,
    },
    #[error(
        "OAuth credential type for provider '{provider}' changed from '{expected}' to '{actual}'; reload provider routes before refreshing"
    )]
    TypeMismatch {
        provider: String,
        expected: String,
        actual: String,
    },
    #[error(
        "provider '{provider}' OAuth grant is valid but not entitled for API access ({detail}). Re-login will not help; use an API key path or upgrade the subscription."
    )]
    Entitlement { provider: String, detail: String },
    #[error("OAuth network error: {0}")]
    Network(String),
    #[error("OAuth protocol error: {0}")]
    Protocol(String),
    #[error("OAuth timed out: {0}")]
    Timeout(String),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("config error: {0}")]
    Config(String),
}

impl OAuthError {
    pub fn needs_login(p: impl Into<String>, t: &str, r: impl Into<String>) -> Self {
        Self::NeedsLogin {
            provider: p.into(),
            oauth_type: t.into(),
            reason: r.into(),
        }
    }
}

#[async_trait]
pub trait OAuthHttpClient: Send + Sync {
    /// The `http(s)://` proxy this client sends through, for flows that
    /// do their own HTTP (a bundle process) and must use the same one.
    fn proxy(&self) -> Option<&str> {
        None
    }
    async fn post_form(
        &self,
        url: &str,
        form: &[(String, String)],
    ) -> Result<OAuthHttpResponse, OAuthError>;
    async fn post_json(
        &self,
        url: &str,
        body: &serde_json::Value,
    ) -> Result<OAuthHttpResponse, OAuthError>;
}

pub struct ReqwestOAuthHttpClient {
    client: reqwest::Client,
    proxy: Option<String>,
}
impl ReqwestOAuthHttpClient {
    pub fn new() -> Result<Self, OAuthError> {
        Self::with_proxy(None)
    }

    /// A client that sends through `proxy` (`http://` or `https://`)
    /// instead of the environment's proxy; `None` is [`Self::new`].
    ///
    /// * `proxy` - the provider's configured proxy URL.
    pub fn with_proxy(proxy: Option<&str>) -> Result<Self, OAuthError> {
        let builder = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .redirect(reqwest::redirect::Policy::none());
        Ok(Self {
            client: crate::provider::apply_proxy(builder, proxy)
                .map_err(OAuthError::Config)?
                .build()
                .map_err(|e| OAuthError::Network(e.to_string()))?,
            proxy: proxy.map(|p| p.trim().to_owned()),
        })
    }

    // `form`/`json` set Content-Type; adding it again would append a
    // duplicate header, which OAuth servers reject as `invalid_request`.
    async fn send(&self, req: reqwest::RequestBuilder) -> Result<OAuthHttpResponse, OAuthError> {
        let resp = req
            .header("Accept", "application/json")
            .send()
            .await
            .map_err(|e| OAuthError::Network(e.to_string()))?;
        let status = resp.status().as_u16();
        let bytes = crate::provider::catalog_discovery::read_bounded(
            resp,
            |e| OAuthError::Network(e.to_string()),
            || {
                OAuthError::Protocol(format!(
                    "OAuth upstream response exceeded {} bytes",
                    crate::provider::catalog_discovery::MAX_BODY_BYTES
                ))
            },
        )
        .await?;
        Ok(OAuthHttpResponse {
            status,
            body: String::from_utf8_lossy(&bytes).into_owned(),
        })
    }
}

#[async_trait]
impl OAuthHttpClient for ReqwestOAuthHttpClient {
    fn proxy(&self) -> Option<&str> {
        self.proxy.as_deref()
    }
    async fn post_form(
        &self,
        u: &str,
        f: &[(String, String)],
    ) -> Result<OAuthHttpResponse, OAuthError> {
        self.send(self.client.post(u).form(f)).await
    }
    async fn post_json(
        &self,
        u: &str,
        b: &serde_json::Value,
    ) -> Result<OAuthHttpResponse, OAuthError> {
        self.send(self.client.post(u).json(b)).await
    }
}

pub trait ProviderAuthFlow: Send + Sync {
    fn oauth_type(&self) -> &str;
    fn default_base_url(&self) -> &str;
    fn default_model(&self) -> &str;
    fn supports_loopback(&self) -> bool {
        false
    }
    /// Whether sign-in requires a browser on the server's machine.
    fn requires_loopback(&self) -> bool {
        false
    }
    fn supports_revoke(&self) -> bool {
        false
    }
    fn revoke<'a>(
        &'a self,
        _: &'a OAuthCredential,
        _: Arc<dyn OAuthHttpClient>,
    ) -> BoxFuture<'a, Result<(), OAuthError>> {
        Box::pin(async {
            Err(OAuthError::Protocol(
                "OAuth revocation is unsupported".into(),
            ))
        })
    }
    fn login<'a>(
        &'a self,
        request: OAuthLoginRequest,
        http: Arc<dyn OAuthHttpClient>,
    ) -> BoxFuture<'a, Result<OAuthCredential, OAuthError>>;
    fn refresh<'a>(
        &'a self,
        credential: &'a OAuthCredential,
        http: Arc<dyn OAuthHttpClient>,
    ) -> BoxFuture<'a, Result<OAuthCredential, OAuthError>>;
}
