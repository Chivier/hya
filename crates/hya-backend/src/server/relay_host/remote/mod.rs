//! One independently revocable room per device grant. Invitation connectors
//! terminate here, never in the HTTP router. Only activated grants survive restart.
use super::*;
use crate::{
    private_store::Vault,
    relay_net::{
        device::{self, IdentityProvider, Ready, Ticket, Verified, now},
        secure,
    },
};
use anyhow::{Context as _, Result, anyhow, ensure};
use hya_api::v2 as pb;
use std::{collections::BTreeMap, sync::Weak};
use tokio::sync::Mutex as AsyncMutex;

#[derive(Clone, Debug)]
pub(crate) struct Principal {
    pub session: String,
    pub grant: pb::RemoteGrant,
    pub cancel: CancellationToken,
    /// This exact HTTP transport is returning its own revocation receipt.
    pub(super) finish_reply: Arc<AtomicBool>,
}
impl Principal {
    pub fn owner(&self) -> bool {
        self.grant.role() == pb::RemoteRole::Owner
    }
    pub fn valid(&self) -> bool {
        !self.cancel.is_cancelled() && valid_until(self.grant.expires_at)
    }
}
fn valid_until(until: u64) -> bool {
    until == 0 || now() < until
}
fn identifier() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

#[derive(Serialize, Deserialize, Clone)]
struct Authorization {
    grant: pb::RemoteGrant,
    identity: String,
    #[serde(default)]
    forks: Vec<String>,
}
#[derive(Serialize, Deserialize, Clone)]
struct Store {
    host_id: String,
    #[serde(default = "default_identity_provider")]
    identity_provider: String,
    revision: u64,
    enabled: bool,
    endpoint: String,
    worker_key: Option<String>,
    tls: secure::Identity,
    grants: BTreeMap<String, Authorization>,
}
fn default_identity_provider() -> String {
    device::LocalDevice.id().into()
}
impl Store {
    // Expiry is checked on read, even between the deadline and the next
    // persistent write, or when loading a profile after a long shutdown.
    fn active_grants(&self) -> impl Iterator<Item = &pb::RemoteGrant> {
        self.grants
            .values()
            .map(|a| &a.grant)
            .filter(|g| valid_until(g.expires_at))
    }
    fn new(provider: &str) -> Result<Self> {
        Ok(Self {
            host_id: identifier(),
            identity_provider: provider.into(),
            revision: 1,
            enabled: false,
            endpoint: String::new(),
            worker_key: None,
            tls: secure::Identity::generate()?,
            grants: BTreeMap::new(),
        })
    }
}

struct Invite {
    status: pb::RemotePairing,
    spec: pb::CreatePairingRequest,
    subject: Option<String>,
    approved: CancellationToken,
    issued: Option<String>,
}
struct Pending {
    authorization: Authorization,
    invite: String,
    expires: u64,
    ticket: Ticket,
}
struct Live {
    store: Store,
    rooms: BTreeMap<String, RelayHost>,
    invites: BTreeMap<String, Invite>,
    pending: BTreeMap<String, Pending>,
    unlock: BTreeMap<String, pb::RemoteUnlock>,
    stopped: bool,
}
impl Live {
    fn retire(&mut self, id: &str) {
        self.unlock.retain(|k, _| !k.starts_with(id));
        if let Some(r) = self.rooms.remove(id) {
            lock(&r.inner.shared).streams.cancel();
            tokio::spawn(async move {
                r.shutdown().await;
            });
        }
    }
    fn remove_invite(&mut self, id: &str) {
        if let Some(inv) = self.invites.remove(id) {
            inv.approved.cancel();
            self.retire(id);
            if let Some(g) = inv.issued
                && self.pending.remove(&g).is_some()
            {
                self.retire(&g);
            }
        }
    }
    fn clear(&mut self) {
        for id in self.rooms.keys().cloned().collect::<Vec<_>>() {
            self.retire(&id)
        }
        self.invites.clear();
        self.pending.clear();
        self.unlock.clear();
    }
    fn status(&self) -> pb::RemoteStatus {
        pb::RemoteStatus {
            enabled: self.store.enabled,
            relay_provider: if self.store.worker_key.is_some() {
                "cloudflare"
            } else {
                "server"
            }
            .into(),
            endpoint: self.store.endpoint.clone(),
            identity_provider: self.store.identity_provider.clone(),
            revision: self.store.revision,
            devices: self
                .store
                .active_grants()
                .map(|g| &g.device_id)
                .collect::<std::collections::BTreeSet<_>>()
                .len() as u32,
            connected_rooms: self
                .rooms
                .values()
                .filter(|r| r.status().state == RelayState::Connected)
                .count() as u32,
            security_profile: device::PROFILE.into(),
            host_id: self.store.host_id.clone(),
        }
    }
}

pub(crate) struct Manager {
    parent: Weak<Inner>,
    vault: Option<Vault>,
    live: AsyncMutex<Live>,
    provider: Arc<dyn IdentityProvider>,
}
pub(super) struct Endpoint {
    manager: Weak<Manager>,
    id: String,
    invitation: bool,
    tls: secure::Identity,
    pub(super) worker_key: Option<String>,
}
impl Endpoint {
    pub(super) async fn accept(
        &self,
        io: secure::Tunnel,
        cancel: CancellationToken,
    ) -> Result<Option<(secure::PairedStream, Principal)>> {
        let manager = self.manager.upgrade().context("host stopped")?;
        let (mut secured, proof) = tokio::time::timeout(Duration::from_secs(20), async {
            let mut secured = self.tls.accept(io).await?;
            let proof = device::authenticate(
                &mut secured,
                &self.id,
                self.invitation,
                manager.provider.as_ref(),
            )
            .await?;
            Ok::<_, std::io::Error>((secured, proof))
        })
        .await??;
        if self.invitation {
            let ready = manager.claim(&self.id, proof, &mut secured).await?;
            device::send(&mut secured, &ready).await?;
            // Relay streams may reset buffered writes on drop. Keep the stream
            // alive until the peer has received the provisioning response.
            let _ =
                tokio::time::timeout(Duration::from_secs(10), device::read::<Ready>(&mut secured))
                    .await;
            return Ok(None);
        }
        let session = format!("{}:{}", self.id, proof.session);
        let (grant, host_id) = manager.activate(&self.id, proof).await?;
        device::send(
            &mut secured,
            &Ready {
                id: self.id.clone(),
                host_id,
                ticket: String::new(),
            },
        )
        .await?;
        Ok(Some((
            secured,
            Principal {
                session,
                grant,
                cancel,
                finish_reply: Arc::new(AtomicBool::new(false)),
            },
        )))
    }
}

impl RelayHost {
    /// Install an account or custom identity verifier before the first
    /// registration. Persisted grants stay bound to one identity namespace.
    pub fn set_identity_provider(&self, provider: Arc<dyn IdentityProvider>) -> Result<()> {
        ensure!(
            !provider.id().is_empty(),
            "identity provider requires an id"
        );
        let remote = Manager::load(self, provider)?;
        self.inner
            .remote
            .set(Ok(remote))
            .map_err(|_| anyhow::anyhow!("remote access already initialized"))
    }
    pub(crate) fn remote(&self) -> Result<Arc<Manager>> {
        self.inner
            .remote
            .get_or_init(|| {
                Manager::load(self, Arc::new(device::LocalDevice)).map_err(|e| e.to_string())
            })
            .clone()
            .map_err(anyhow::Error::msg)
    }
    pub(crate) async fn resume_remote(&self) -> Result<()> {
        let m = self.remote()?;
        let mut live = m.live.lock().await;
        m.restore(&mut live).await
    }
    pub(crate) async fn stop_remote(&self) {
        if let Some(Ok(m)) = self.inner.remote.get() {
            let mut live = m.live.lock().await;
            live.stopped = true;
            live.clear();
        }
    }
}
impl Manager {
    fn load(parent: &RelayHost, provider: Arc<dyn IdentityProvider>) -> Result<Arc<Self>> {
        let vault = parent.inner.config.identity_path.as_ref().map(|p| {
            let mut raw = p.as_os_str().to_owned();
            raw.push(".remote");
            Vault::new(raw.into())
        });
        let store = match vault
            .as_ref()
            .map(Vault::load::<Store>)
            .transpose()?
            .flatten()
        {
            Some(s) => s,
            None => Store::new(provider.id())?,
        };
        ensure!(
            store.identity_provider == provider.id(),
            "identity provider mismatch"
        );
        Ok(Arc::new(Self {
            parent: Arc::downgrade(&parent.inner),
            vault,
            provider,
            live: AsyncMutex::new(Live {
                store,
                rooms: BTreeMap::new(),
                invites: BTreeMap::new(),
                pending: BTreeMap::new(),
                unlock: BTreeMap::new(),
                stopped: false,
            }),
        }))
    }
    fn commit(&self, live: &mut Live, mut store: Store) -> Result<()> {
        ensure!(!live.stopped, "host is shutting down");
        // A write can prune a grant before its timer runs. Cancel its
        // connections here as well, so the timer cannot miss the room.
        store.grants.retain(|id, a| {
            if valid_until(a.grant.expires_at) {
                true
            } else {
                live.retire(id);
                false
            }
        });
        store.revision += 1;
        if let Some(v) = &self.vault {
            v.save(&store)?;
        }
        live.store = store;
        Ok(())
    }
    fn start<'a>(
        self: &'a Arc<Self>,
        live: &'a mut Live,
        id: String,
        identity: RelayIdentity,
        invite: bool,
        expires: u64,
    ) -> futures::future::BoxFuture<'a, Result<Ticket>> {
        Box::pin(async move {
            ensure!(
                live.store.enabled && !live.stopped,
                "remote access disabled"
            );
            let parent = self.parent.upgrade().context("host stopped")?;
            let server = lock(&parent.service).clone().context("host not serving")?;
            let host = RelayHost::new(RelayHostConfig {
                identity_path: None,
                handshake_timeout: Duration::from_secs(15),
                ..parent.config.clone()
            });
            host.set_service(server);
            let endpoint = Endpoint {
                manager: Arc::downgrade(self),
                id: id.clone(),
                invitation: invite,
                tls: live.store.tls.clone(),
                worker_key: live.store.worker_key.clone(),
            };
            host.inner
                .endpoint
                .set(endpoint)
                .map_err(|_| anyhow!("endpoint already set"))?;
            let mut cfg = RelaySettings::new(live.store.endpoint.clone());
            let worker = live.store.worker_key.is_some();
            if worker {
                cfg.transport = Transport::Ws
            }
            let link = host
                .connect_with_override_identity(cfg, Some((Arc::new(identity), false)))
                .await?;
            let ticket = Ticket::new(
                &link,
                live.store.tls.pin(),
                worker,
                id.clone(),
                expires,
                invite,
            );
            live.rooms.insert(id.clone(), host);
            if expires != 0 {
                let weak = Arc::downgrade(self);
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_secs(expires.saturating_sub(now()))).await;
                    if let Some(m) = weak.upgrade() {
                        let mut l = m.live.lock().await;
                        if invite {
                            l.remove_invite(&id)
                        } else if let Some(a) = l.store.grants.get(&id)
                            && !valid_until(a.grant.expires_at)
                        {
                            l.retire(&id);
                        }
                    }
                });
            }
            Ok(ticket)
        })
    }
    async fn restore(self: &Arc<Self>, l: &mut Live) -> Result<()> {
        // Grants can be edited offline. Enabling remote access later
        // brings up the rooms using the latest committed revision.
        if !l.store.enabled {
            return Ok(());
        }
        let grants = l.store.grants.clone();
        for (id, a) in grants {
            if valid_until(a.grant.expires_at) && !l.rooms.contains_key(&id) {
                self.start(
                    l,
                    id,
                    RelayIdentity::from_json(&a.identity).map_err(anyhow::Error::msg)?,
                    false,
                    a.grant.expires_at,
                )
                .await?;
            }
        }
        Ok(())
    }
    pub async fn status(&self) -> pb::RemoteStatus {
        self.live.lock().await.status()
    }
    pub async fn configure(
        self: &Arc<Self>,
        s: pb::RemoteSettings,
        caller: Option<&Principal>,
    ) -> Result<pb::RemoteStatus> {
        let mut l = self.live.lock().await;
        let mut next = l.store.clone();
        ensure!(
            s.expected_revision.is_none_or(|r| r == next.revision),
            "settings changed"
        );
        ensure!(
            s.identity_provider.is_empty() || s.identity_provider == self.provider.id(),
            "unknown identity provider"
        );
        if s.enabled {
            let addr = parse_proxy_url(&s.endpoint)
                .map_err(|_| anyhow!("enter a valid relay server URL"))?;
            ensure!(
                addr.is_secure() || matches!(addr.host(), "localhost" | "127.0.0.1" | "[::1]"),
                "HTTPS required outside loopback"
            );
            let worker = match s.relay_provider.as_str() {
                "" | "server" => false,
                "cloudflare" => true,
                _ => anyhow::bail!("unknown relay provider"),
            };
            let same_target =
                addr.base_url() == next.endpoint && worker == next.worker_key.is_some();
            ensure!(
                same_target || next.active_grants().next().is_none(),
                "revoke active grants before changing provider"
            );
            next.worker_key = if worker {
                ensure!(addr.is_secure(), "Cloudflare requires HTTPS");
                if s.registration_key.is_empty() {
                    ensure!(same_target, "Worker registration key required");
                    next.worker_key
                } else {
                    ensure!(
                        (32..=256).contains(&s.registration_key.len())
                            && s.registration_key.bytes().all(|c| c.is_ascii_graphic()),
                        "invalid Worker registration key"
                    );
                    Some(s.registration_key)
                }
            } else {
                None
            };
            next.endpoint = addr.base_url();
        }
        next.enabled = s.enabled;
        self.commit(&mut l, next)?;
        if let Some(p) = caller {
            p.finish_reply.store(true, Ordering::Release);
        }
        l.clear();
        self.restore(&mut l).await?;
        Ok(l.status())
    }
    pub async fn issue(
        self: &Arc<Self>,
        spec: pb::CreatePairingRequest,
    ) -> Result<pb::RemotePairing> {
        let mut l = self.live.lock().await;
        ensure!(l.invites.len() < 32, "too many outstanding invitations");
        match spec.role() {
            pb::RemoteRole::Owner => ensure!(
                spec.scope.is_none() && spec.allow_shell.is_none() && spec.allow_bash.is_none(),
                "owner cannot have restrictions"
            ),
            pb::RemoteRole::Visitor => ensure!(
                spec.scope
                    .as_ref()
                    .and_then(|s| s.resource.as_ref())
                    .is_some(),
                "visitor needs a session or project"
            ),
            _ => anyhow::bail!("role required"),
        }
        let ttl = match spec.invite_ttl_seconds {
            0 => 120,
            n if n <= 600 => n,
            _ => anyhow::bail!("invitation exceeds 600 seconds"),
        };
        let expires = now() + u64::from(ttl);
        let id = identifier();
        let ticket = self
            .start(
                &mut l,
                id.clone(),
                RelayIdentity::generate().map_err(anyhow::Error::msg)?,
                true,
                expires,
            )
            .await?;
        let mut status = pb::RemotePairing {
            id: id.clone(),
            expires_at: expires,
            state: "issued".into(),
            ..Default::default()
        };
        let room = l.rooms.get(&id).context("room missing")?.clone();
        l.invites.insert(
            id.clone(),
            Invite {
                status: status.clone(),
                spec,
                subject: None,
                approved: CancellationToken::new(),
                issued: None,
            },
        );
        drop(l);
        if let Err(e) = wait_registered(&room).await {
            self.live.lock().await.remove_invite(&id);
            return Err(e);
        }
        ensure!(
            valid_until(expires) && self.live.lock().await.invites.contains_key(&id),
            "invitation expired"
        );
        status.offer = ticket.url();
        Ok(status)
    }
    pub async fn pairing(&self, id: &str, approve: Option<&str>) -> Result<pb::RemotePairing> {
        let mut l = self.live.lock().await;
        let inv = l.invites.get_mut(id).context("invitation not found")?;
        ensure!(valid_until(inv.status.expires_at), "invitation expired");
        if let Some(req) = approve {
            ensure!(
                inv.status.state == "pending" && !req.is_empty() && inv.status.request_id == req,
                "no matching pending request"
            );
            inv.status.state = "approved".into();
            inv.approved.cancel();
        }
        Ok(inv.status.clone())
    }
    pub async fn diagnose(self: &Arc<Self>) -> Result<()> {
        let device = device::Device::new("Hya diagnostic".into())?;
        let test = self
            .issue(pb::CreatePairingRequest {
                role: pb::RemoteRole::Owner as i32,
                invite_ttl_seconds: 45,
                require_confirmation: true,
                ..Default::default()
            })
            .await?;
        {
            let mut live = self.live.lock().await;
            let invitation = live
                .invites
                .get_mut(&test.id)
                .context("diagnostic cancelled")?;
            invitation.status.state = "diagnostic".into();
        }
        let result = device.diagnose(&test.offer).await;
        self.cancel(&test.id).await;
        result.context("end-to-end diagnostic failed")
    }
    pub async fn cancel(&self, id: &str) {
        self.live.lock().await.remove_invite(id)
    }
    async fn claim(
        self: &Arc<Self>,
        id: &str,
        proof: Verified,
        peer: &mut secure::PairedStream,
    ) -> Result<Ready> {
        let mut l = self.live.lock().await;
        let inv = l.invites.get_mut(id).context("invalid invitation")?;
        let expires = inv.status.expires_at;
        ensure!(valid_until(expires), "invitation expired");
        if inv.status.state == "diagnostic" {
            return Ok(Ready {
                id: id.into(),
                ..Default::default()
            });
        }
        if let Some(subject) = &inv.subject {
            ensure!(subject == &proof.subject, "already claimed");
            let grant = inv.issued.clone().context("claim in progress")?;
            let p = l.pending.get(&grant).context("already activated")?;
            ensure!(valid_until(p.expires), "activation expired");
            return Ok(Ready {
                id: grant,
                host_id: l.store.host_id.clone(),
                ticket: p.ticket.url(),
            });
        }
        inv.subject = Some(proof.subject.clone());
        inv.status.device_label = proof.label.clone();
        inv.status.confirmation_code = proof.confirmation;
        inv.status.request_id = identifier();
        let spec = inv.spec.clone();
        if spec.require_confirmation {
            inv.status.state = "pending".into();
            let wait = inv.approved.clone();
            drop(l);
            // The next frame must come from us. An EOF or premature input
            // before approval withdraws this request. Keep the original
            // deadline and require a new proof, code and request id on retry.
            let disconnected = tokio::select! {
                () = wait.cancelled() => false,
                _ = tokio::io::AsyncReadExt::read_u8(peer) => true,
                () = tokio::time::sleep(Duration::from_secs(expires.saturating_sub(now()))) =>
                    anyhow::bail!("invitation expired"),
            };
            l = self.live.lock().await;
            if disconnected
                && let Some(inv) = l.invites.get_mut(id)
                && inv.status.state == "pending"
            {
                inv.subject = None;
                inv.status.state = "issued".into();
                inv.status.request_id.clear();
                inv.status.device_label.clear();
                inv.status.confirmation_code.clear();
                anyhow::bail!("pairing request withdrawn");
            }
            ensure!(
                l.invites
                    .get(id)
                    .is_some_and(|i| i.status.state == "approved"),
                "invitation cancelled"
            );
        }
        ensure!(valid_until(expires), "invitation expired");
        ensure!(
            l.pending.len() + l.store.active_grants().count() < 128,
            "too many paired devices"
        );
        let gid = identifier();
        let grant = pb::RemoteGrant {
            id: gid.clone(),
            device_id: proof.subject,
            device_label: proof.label,
            role: spec.role,
            scope: spec.scope,
            allow_shell: spec.allow_shell.unwrap_or_default(),
            allow_bash: spec.allow_bash.unwrap_or_default(),
            revision: 1,
            created_at: now(),
            expires_at: expiry(spec.grant_ttl_seconds),
        };
        let identity = RelayIdentity::generate().map_err(anyhow::Error::msg)?;
        let secret = identity.to_json().map_err(anyhow::Error::msg)?;
        let ticket = self
            .start(&mut l, gid.clone(), identity, false, grant.expires_at)
            .await?;
        let ready = Ready {
            id: gid.clone(),
            host_id: l.store.host_id.clone(),
            ticket: ticket.url(),
        };
        let room = l.rooms.get(&gid).context("room missing")?.clone();
        let inv = l.invites.get_mut(id).context("cancelled")?;
        inv.status.state = "provisioned".into();
        inv.issued = Some(gid.clone());
        l.pending.insert(
            gid,
            Pending {
                authorization: Authorization {
                    grant,
                    identity: secret,
                    forks: vec![],
                },
                invite: id.into(),
                expires: expires.min(now() + 60),
                ticket,
            },
        );
        drop(l);
        wait_registered(&room).await?;
        Ok(ready)
    }
    async fn activate(&self, id: &str, proof: Verified) -> Result<(pb::RemoteGrant, String)> {
        let mut l = self.live.lock().await;
        ensure!(
            l.store.enabled && !l.stopped && l.rooms.contains_key(id),
            "access disabled"
        );
        if let Some(p) = l.pending.get(id) {
            ensure!(
                valid_until(p.expires)
                    && valid_until(p.authorization.grant.expires_at)
                    && p.authorization.grant.device_id == proof.subject,
                "invalid activation"
            );
            let invite = p.invite.clone();
            let mut store = l.store.clone();
            store.grants.insert(id.into(), p.authorization.clone());
            self.commit(&mut l, store)?;
            l.pending.remove(id);
            l.retire(&invite);
            if let Some(i) = l.invites.get_mut(&invite) {
                i.status.state = "claimed".into();
                i.status.confirmation_code.clear();
            }
        }
        let a = l.store.grants.get(id).context("grant revoked")?;
        ensure!(
            valid_until(a.grant.expires_at) && a.grant.device_id == proof.subject,
            "invalid grant"
        );
        Ok((a.grant.clone(), l.store.host_id.clone()))
    }
    pub async fn forks(&self, p: &Principal) -> Result<Vec<String>> {
        let l = self.live.lock().await;
        let a = l.store.grants.get(&p.grant.id).context("grant revoked")?;
        ensure!(
            p.valid() && a.grant.revision == p.grant.revision,
            "grant changed"
        );
        Ok(a.forks.clone())
    }
    pub async fn include_fork(&self, p: &Principal, target: String) -> Result<()> {
        let mut l = self.live.lock().await;
        let mut store = l.store.clone();
        let a = store.grants.get_mut(&p.grant.id).context("grant revoked")?;
        ensure!(
            p.valid() && a.grant.revision == p.grant.revision,
            "grant changed"
        );
        ensure!(
            matches!(
                a.grant.scope.as_ref().and_then(|s| s.resource.as_ref()),
                Some(pb::remote_scope::Resource::SessionId(_))
            ),
            "invalid fork scope"
        );
        a.forks.push(target);
        self.commit(&mut l, store)
    }
    pub async fn devices(&self) -> Vec<pb::RemoteGrant> {
        let l = self.live.lock().await;
        l.store.active_grants().cloned().collect()
    }
    pub async fn revoke(
        &self,
        grant: Option<&str>,
        device: Option<&str>,
        caller: Option<&Principal>,
    ) -> Result<()> {
        let mut l = self.live.lock().await;
        let mut store = l.store.clone();
        let mut ids = vec![];
        store.grants.retain(|id, a| {
            let remove =
                grant.is_none_or(|g| id == g) && device.is_none_or(|d| d == a.grant.device_id);
            if remove {
                ids.push(id.clone())
            }
            !remove
        });
        self.commit(&mut l, store)?;
        if let Some(p) = caller
            && ids.contains(&p.grant.id)
        {
            p.finish_reply.store(true, Ordering::Release);
        }
        for id in ids {
            l.retire(&id)
        }
        if grant.is_none() && device.is_none() {
            l.clear()
        }
        if let Some(d) = device {
            let ids = l
                .invites
                .iter()
                .filter(|(_, i)| i.subject.as_deref() == Some(d))
                .map(|(id, _)| id.clone())
                .collect::<Vec<_>>();
            for id in ids {
                l.remove_invite(&id)
            }
        }
        Ok(())
    }
    pub async fn update(self: &Arc<Self>, req: pb::UpdateGrantRequest) -> Result<pb::RemoteGrant> {
        let mut l = self.live.lock().await;
        let mut store = l.store.clone();
        let a = store.grants.get_mut(&req.id).context("unknown grant")?;
        ensure!(
            a.grant.role() == pb::RemoteRole::Visitor
                && a.grant.revision == req.expected_revision
                && valid_until(a.grant.expires_at),
            "grant changed or not a visitor"
        );
        if let Some(v) = req.allow_bash {
            a.grant.allow_bash = v
        }
        if let Some(v) = req.allow_shell {
            a.grant.allow_shell = v
        }
        if let Some(v) = req.grant_ttl_seconds {
            a.grant.expires_at = expiry(v)
        }
        a.grant.revision += 1;
        let grant = a.grant.clone();
        self.commit(&mut l, store)?;
        l.retire(&req.id);
        self.restore(&mut l).await?;
        Ok(grant)
    }
    pub async fn unlock(&self, id: &str, challenge: Option<&str>) -> Result<pb::RemoteUnlock> {
        let mut l = self.live.lock().await;
        l.unlock.retain(|_, v| valid_until(v.expires_at));
        ensure!(
            l.unlock.contains_key(id) || l.unlock.len() < 256,
            "too many unlock attempts"
        );
        let u = if let Some(c) = challenge {
            ensure!(
                l.unlock.remove(id).is_some_and(|v| !c.is_empty()
                    && v.challenge == c
                    && valid_until(v.expires_at)),
                "confirmation expired"
            );
            pb::RemoteUnlock {
                token: identifier(),
                expires_at: now() + 300,
                ..Default::default()
            }
        } else {
            pb::RemoteUnlock {
                challenge: identifier(),
                expires_at: now() + 60,
                ..Default::default()
            }
        };
        l.unlock.insert(id.into(), u.clone());
        Ok(u)
    }
    pub async fn unlocked(&self, id: &str, token: &str) -> bool {
        !token.is_empty()
            && self
                .live
                .lock()
                .await
                .unlock
                .get(id)
                .is_some_and(|u| u.token == token && valid_until(u.expires_at))
    }
    pub async fn lock(&self, id: &str) {
        self.live.lock().await.unlock.remove(id);
    }
}
fn expiry(ttl: u32) -> u64 {
    if ttl == 0 { 0 } else { now() + u64::from(ttl) }
}
async fn wait_registered(host: &RelayHost) -> Result<()> {
    let mut confirmed = host.inner.confirmed_token.subscribe();
    tokio::time::timeout(Duration::from_secs(15), confirmed.wait_for(Option::is_some))
        .await
        .context("relay registration timed out")??;
    Ok(())
}
