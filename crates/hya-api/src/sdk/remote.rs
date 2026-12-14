use super::{Http, Method, NB, SRes, Sdk, SdkError, Tx, api_err, enc, pb};
use reqwest::header::{HeaderMap, HeaderValue};
use std::{net::SocketAddr, time::Duration};

/// Endpoint returned by a supervised `hya remote bridge --json` child.
/// This type intentionally has no debug or serialization implementation.
pub struct RemoteTarget {
    base: String,
    http: Http,
}

fn invalid() -> SdkError {
    api_err("invalid_argument", "invalid local bridge credentials").into()
}
fn secret(value: &str) -> SRes<HeaderValue> {
    if value.is_empty() {
        return Err(invalid());
    }
    let mut v = HeaderValue::from_str(value).map_err(|_| invalid())?;
    v.set_sensitive(true);
    Ok(v)
}
impl RemoteTarget {
    /// Reject host names, proxy endpoints, URL credentials, user paths, and
    /// redirects. The token belongs exclusively to this loopback socket.
    pub fn new(base: &str, token: &str) -> SRes<Self> {
        let addr = base
            .strip_prefix("http://")
            .and_then(|s| s.parse::<SocketAddr>().ok())
            .ok_or_else(invalid)?;
        if !addr.ip().is_loopback()
            || addr.port() == 0
            || token.len() != 64
            || !token.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Err(invalid());
        }
        let mut headers = HeaderMap::new();
        headers.insert("x-hya-bridge-token", secret(token)?);
        let http = Http::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(5))
            .default_headers(headers)
            .build()?;
        Ok(Self {
            base: format!("http://{addr}"),
            http,
        })
    }
    #[must_use]
    pub fn sdk(&self) -> Sdk {
        Sdk(
            String::new(),
            Tx(
                self.base.clone(),
                self.http.clone(),
                Some(Duration::from_secs(45)),
                None,
            ),
        )
    }
}

impl Sdk {
    /// Only call after the user has explicitly confirmed a protected change.
    /// The returned handle sends its short-lived capability to management
    /// methods exclusively. The original SDK remains locked.
    pub async fn unlock_remote(&self) -> SRes<Self> {
        let challenge = self.begin_remote_unlock().await?;
        let confirmation = self.complete_remote_unlock(&challenge).await?;
        let header = secret(&confirmation.token)?;
        let Tx(base, http, timeout, _) = &self.1;
        Ok(Self(
            self.0.clone(),
            Tx(base.clone(), http.clone(), *timeout, Some(header)),
        ))
    }

    rest! { 1, SdkError;
        remote_me() -> pb::RemoteGrant : GET "/v2/remote/me";
        remote_status() -> pb::RemoteStatus : GET "/v2/remote/status";
        diagnose_remote() -> pb::RemoteStatus : POST "/v2/remote/diagnose", b = &pb::RemoteEmpty{};
        set_remote_settings(r: &pb::RemoteSettings) -> pb::RemoteStatus : PUT "/v2/remote/settings", b = r;
        begin_remote_unlock() -> pb::RemoteUnlock : POST "/v2/remote/unlock/challenge", b = &pb::RemoteEmpty{};
        complete_remote_unlock(r: &pb::RemoteUnlock) -> pb::RemoteUnlock : POST "/v2/remote/unlock", b = r;
        lock_remote() -> () : POST "/v2/remote/lock", b = &pb::RemoteEmpty{} => pb::RemoteEmpty, drop;
        create_pairing(r: &pb::CreatePairingRequest) -> pb::RemotePairing : POST "/v2/remote/pairings", b = r;
        get_pairing(id: &str) -> pb::RemotePairing : GET format!("/v2/remote/pairings/{}",enc(id));
        approve_pairing(r: &pb::ApprovePairingRequest) -> pb::RemotePairing : POST format!("/v2/remote/pairings/{}/approve",enc(&r.id)), b = r;
        cancel_pairing(id: &str) -> () : DELETE format!("/v2/remote/pairings/{}",enc(id)) => pb::RemoteEmpty, drop;
        remote_devices() -> pb::RemoteDevices : GET "/v2/remote/devices?page.limit=500";
        update_remote_grant(r: &pb::UpdateGrantRequest) -> pb::RemoteGrant : PATCH format!("/v2/remote/grants/{}",enc(&r.id)), b = r;
        revoke_remote_grant(id: &str) -> () : DELETE format!("/v2/remote/grants/{}",enc(id)) => pb::RemoteEmpty, drop;
        revoke_remote_device(id: &str) -> () : DELETE format!("/v2/remote/devices/{}",enc(id)) => pb::RemoteEmpty, drop;
        revoke_all_remote() -> () : POST "/v2/remote/revoke-all", b = &pb::RemoteEmpty{} => pb::RemoteEmpty, drop;
    }
}
