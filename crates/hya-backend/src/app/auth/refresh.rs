//! Refresh a saved account using the caller's provider and proxy selection.
use super::{AuthCredential, CachedAuth, OAuthCredential};
use crate::provider::{
    OAuthError, OAuthHttpClient, ProviderAuthFlow, ReqwestOAuthHttpClient, SecretString,
};
use std::sync::{Arc, OnceLock};

const DEFAULT_SKEW: chrono::TimeDelta = chrono::TimeDelta::minutes(5);

fn default_oauth_http() -> Result<Arc<dyn OAuthHttpClient>, OAuthError> {
    static CLIENT: OnceLock<Arc<dyn OAuthHttpClient>> = OnceLock::new();
    if let Some(c) = CLIENT.get() {
        return Ok(Arc::clone(c));
    }
    let built: Arc<dyn OAuthHttpClient> = Arc::new(ReqwestOAuthHttpClient::new()?);
    Ok(Arc::clone(CLIENT.get_or_init(|| built)))
}

/// The HTTP client for a provider's OAuth calls: the shared one, or one that
/// sends through the provider's `proxy`.
///
/// * `proxy` - the provider's `proxy` URL.
pub(crate) fn oauth_http(proxy: Option<&str>) -> Result<Arc<dyn OAuthHttpClient>, OAuthError> {
    match proxy {
        None => default_oauth_http(),
        Some(p) => Ok(Arc::new(ReqwestOAuthHttpClient::with_proxy(Some(p))?)),
    }
}

fn verify_type(p: &str, exp: &str, act: &str) -> Result<(), OAuthError> {
    if act != exp {
        Err(OAuthError::TypeMismatch {
            provider: p.into(),
            expected: exp.into(),
            actual: act.into(),
        })
    } else {
        Ok(())
    }
}

fn needs_login(p: &str, ot: &str) -> OAuthError {
    OAuthError::NeedsLogin {
        provider: p.into(),
        oauth_type: ot.into(),
        reason: "no saved credentials".into(),
    }
}

fn unwrap_usable<'a>(
    cred: &'a AuthCredential,
    p: &str,
    exp: &str,
) -> Result<Result<SecretString, &'a OAuthCredential>, OAuthError> {
    match cred {
        AuthCredential::Api { token } => Ok(Ok(SecretString::new(token.clone()))),
        AuthCredential::OAuth(o) => {
            verify_type(p, exp, &o.oauth_type)?;
            Ok(Err(o))
        }
        AuthCredential::SignedOut(_) => unreachable!("cached usable credential"),
    }
}

#[cfg(test)]
pub(crate) async fn ensure_token(
    auth: &CachedAuth,
    p: &str,
    flow: &dyn ProviderAuthFlow,
    stale: Option<&str>,
) -> Result<SecretString, OAuthError> {
    ensure_token_for(auth, p, None, flow, stale, None).await
}

pub(crate) async fn ensure_token_for(
    auth: &CachedAuth,
    p: &str,
    account_ref: Option<&str>,
    flow: &dyn ProviderAuthFlow,
    stale: Option<&str>,
    proxy: Option<&str>,
) -> Result<SecretString, OAuthError> {
    let exp = flow.oauth_type();
    let initial = match auth.credential_for(p, account_ref, stale.is_some())? {
        Some(c) => c,
        None => auth
            .credential_for(p, account_ref, true)?
            .ok_or_else(|| needs_login(p, exp))?,
    };
    let account_id = initial.id();
    if stale.is_none() {
        match unwrap_usable(initial.credential(), p, exp)? {
            Ok(tok) => return Ok(tok),
            Err(o) if !initial.expired(DEFAULT_SKEW)? => {
                return Ok(SecretString::new(o.access_token.clone()));
            }
            Err(_) => {}
        }
    }
    let lock = auth.refresh_lock_for(p, account_id);
    let _guard = lock.lock().await;
    let id_str = account_id.to_string();
    let latest = auth
        .credential_for(p, Some(id_str.as_str()), stale.is_some())?
        .ok_or_else(|| needs_login(p, exp))?;
    let oauth = match unwrap_usable(latest.credential(), p, exp)? {
        Ok(tok) => return Ok(tok),
        Err(o) => o,
    };
    let needs_refresh = match stale {
        Some(s) => s == oauth.access_token,
        None => latest.expired(DEFAULT_SKEW)?,
    };
    if !needs_refresh {
        return Ok(SecretString::new(oauth.access_token.clone()));
    }
    let outcome = match flow.refresh(oauth, oauth_http(proxy)?).await {
        Ok(mut c) => {
            verify_type(p, exp, &c.oauth_type)?;
            if c.account_id.is_none() {
                c.account_id = oauth.account_id.clone();
            }
            let access = SecretString::new(c.access_token.clone());
            if auth
                .store()
                .save_refresh_for(p, Some(account_id), oauth, c)?
            {
                return Ok(access);
            }
            needs_login(p, exp)
        }
        Err(mut err) => {
            match &mut err {
                OAuthError::NeedsLogin { provider, .. } => *provider = p.into(),
                OAuthError::TypeMismatch { provider, .. }
                | OAuthError::Entitlement { provider, .. } => {
                    *provider = p.into();
                    return Err(err);
                }
                _ => return Err(err),
            }
            err
        }
    };
    match auth
        .credential_for(p, Some(id_str.as_str()), true)?
        .as_deref()
        .map(|entry| unwrap_usable(entry.credential(), p, exp))
        .transpose()?
    {
        Some(Ok(tok)) => Ok(tok),
        Some(Err(cur)) if cur.access_token != oauth.access_token => {
            Ok(SecretString::new(cur.access_token.clone()))
        }
        _ => Err(outcome),
    }
}
