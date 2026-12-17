//! Process-level E2E harness: real `hya` binary + scripted local `FakeLlm`.

mod backend;
mod error;
mod fake_llm;

// Feature-unification pins shared with `hya-backend` so `hya-e2e` does not
// build duplicate hashes of workspace transitive crates.
use {allocator_api2 as _, async_trait as _, hashbrown as _, log as _, mio as _, zeroize as _};

use hya_api::sdk::Client;
use hya_api::v2 as pb;
use hya_native_v3_wire::domain::{Envelope, SessionId};

pub use backend::{
    BackendProcess, BackendSpec, default_backend_bin, parse_listen_url, test_command,
    unique_temp_dir,
};
pub use error::E2eError;
pub use fake_llm::{FakeLlm, FakeState, Route, ScriptStep};

/// Live `FakeLlm` paired with an isolated [`BackendProcess`] and HTTP/SDK clients.
pub struct E2eEnv {
    /// Scripted model server.
    pub fake: FakeLlm,
    /// Isolated workspace and optional running `hya server`.
    pub backend: BackendProcess,
    /// Typed `hya-sdk` client.
    pub client: Client,
    /// Raw HTTP client for `/v2` wire assertions.
    pub http: reqwest::Client,
}

/// Headless [`E2eEnv`] alias whose [`BackendProcess`] does not spawn `hya server`.
pub type HeadlessEnv = E2eEnv;

impl E2eEnv {
    /// Start `FakeLlm` and materialize `spec` (call [`Self::reopen`] to spawn `hya server`).
    pub async fn start(mut spec: BackendSpec, scripts: Vec<ScriptStep>) -> Result<Self, E2eError> {
        let fake = FakeLlm::start(scripts).await?;
        spec.fake_base_url = fake.base_url.clone();
        let backend = tokio::task::spawn_blocking(move || BackendProcess::headless(&spec))
            .await
            .map_err(|e| E2eError::Msg(e.to_string()))??;
        let client = Client::new(backend.url.clone());
        Ok(Self {
            fake,
            backend,
            client,
            http: reqwest::Client::new(),
        })
    }

    /// Restart `hya server` on the same store and project.
    pub fn reopen(&mut self) -> Result<(), E2eError> {
        self.backend.reopen()?;
        self.client = Client::new(self.backend.url.clone());
        Ok(())
    }
}

/// Replay opaque raw envelope lines from `/v2/sessions/{id}/events`.
pub async fn load_raw_events(
    client: &Client,
    session: SessionId,
    since_seq: Option<u64>,
) -> Result<Vec<Envelope>, E2eError> {
    let req = pb::ListEventsRequest {
        session: session.to_string(),
        since_seq: since_seq.unwrap_or(0),
        include_raw: true,
        ..Default::default()
    };
    let resp = client
        .list_events_request(&req)
        .await
        .map_err(|e| E2eError::Msg(e.to_string()))?;
    resp.raw_envelopes
        .iter()
        .map(|l| serde_json::from_str(l).map_err(|e| E2eError::Msg(e.to_string())))
        .collect()
}
