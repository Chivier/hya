//! Shared scenario DSL and fixture helpers for Track P integration tests.
#![allow(dead_code, clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};
use std::process::Output;
use std::time::{Duration, Instant};

use hya_api::sdk::Client;
use hya_api::v2 as pb;
pub use hya_e2e::{
    BackendProcess, BackendSpec, E2eEnv, E2eError, FakeLlm, HeadlessEnv, ScriptStep,
    default_backend_bin, load_raw_events, parse_listen_url, unique_temp_dir,
};
use hya_native_v3_wire::domain::{Envelope, SessionId};
use reqwest::Method;
use serde_json::{Value, json};

pub const MCP_ECHO_SCRIPT_REL: &str = "fixtures/mcp_echo.py";

pub fn text_step(s: impl Into<String>) -> ScriptStep {
    ScriptStep::Text(s.into())
}

pub fn http_error_step(status: u16) -> ScriptStep {
    ScriptStep::HttpError(status)
}

pub fn tool_step(name: impl Into<String>, arguments: Value) -> ScriptStep {
    ScriptStep::ToolCalls(vec![(name.into(), arguments)])
}

pub async fn wait_until<F, Fut>(
    label: &str,
    timeout: Duration,
    mut check: F,
) -> Result<(), E2eError>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<bool, E2eError>>,
{
    let start = Instant::now();
    loop {
        if check().await? {
            return Ok(());
        }
        if start.elapsed() > timeout {
            return Err(E2eError::Msg(format!("timeout waiting for {label}")));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

pub fn fake_requests_from(requests: &[Value], from_index: usize) -> String {
    requests
        .iter()
        .skip(from_index)
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn mcp_echo_script() -> &'static str {
    r#"#!/usr/bin/env python3
import json, sys, time
for line in sys.stdin:
    req = json.loads(line)
    if "id" not in req: continue
    m = req.get("method")
    if m == "initialize":
        res = {"protocolVersion": "2024-11-05", "capabilities": {"tools": {}}, "serverInfo": {"name": "echo", "version": "0.0.1"}, "instructions": "Echo back what you send."}
    elif m == "tools/list":
        res = {"tools": [
            {"name": "ping", "description": "Ping echo", "inputSchema": {"type": "object", "properties": {"msg": {"type": "string"}}}},
            {"name": "slow", "description": "Sleep N seconds", "inputSchema": {"type": "object", "properties": {"seconds": {"type": "number"}}}},
        ]}
    elif m == "tools/call":
        args = (req.get("params") or {}).get("arguments") or {}
        if req["params"].get("name") == "slow":
            time.sleep(float(args.get("seconds", 1)))
            txt = f"slept:{args.get('seconds', 1)}"
        else:
            txt = f"echo:{args.get('msg', 'pong')}"
        res = {"content": [{"type": "text", "text": txt}], "isError": False}
    else:
        res = {}
    print(json.dumps({"jsonrpc": "2.0", "id": req["id"], "result": res}), flush=True)
"#
}

pub fn materialize_public_bundle(dest_dir: &Path) -> Result<PathBuf, E2eError> {
    std::fs::create_dir_all(dest_dir)?;
    let src = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../hya-backend/tests/fixtures/bundle/packages/valid_public_bundle_copy.7z");
    let dest = dest_dir.join("demo.hyabundle");
    std::fs::copy(src.canonicalize().unwrap_or(src), &dest)?;
    Ok(dest)
}

pub trait FakeExt {
    fn state(&self) -> std::sync::MutexGuard<'_, hya_e2e::FakeState>;

    fn request_count(&self) -> usize {
        self.state().requests.len()
    }

    fn request_text_from(&self, offset: usize) -> String {
        let tail = self
            .state()
            .requests
            .get(offset..)
            .unwrap_or_default()
            .to_vec();
        fake_requests_from(&tail, 0)
    }
    fn requests(&self) -> Vec<Value> {
        self.state().requests.clone()
    }
    fn remaining_scripts(&self) -> usize {
        self.state().scripts.len()
    }
    fn push_scripts(&self, steps: impl IntoIterator<Item = ScriptStep>) {
        self.state().scripts.extend(steps);
    }
    fn route(&self, marker: impl Into<String>, steps: Vec<ScriptStep>) {
        self.state()
            .routes
            .push((marker.into(), false, steps.into(), Vec::new()));
    }
    fn route_session(
        &self,
        prompt: impl Into<String>,
        steps: impl IntoIterator<Item = ScriptStep>,
    ) {
        self.state()
            .routes
            .push((prompt.into(), true, steps.into_iter().collect(), Vec::new()));
    }
    fn route_remaining(&self, marker: &str) -> Option<usize> {
        self.state()
            .routes
            .iter()
            .find(|r| r.0 == marker)
            .map(|r| r.2.len())
    }
    fn route_requests(&self, marker: &str) -> Option<Vec<Value>> {
        self.state()
            .routes
            .iter()
            .find(|r| r.0 == marker)
            .map(|r| r.3.clone())
    }
    fn set_usage(&self, prompt: u64, completion: u64, reasoning: u64) {
        self.state().usage = Some(json!({
            "prompt_tokens": prompt,
            "completion_tokens": completion,
            "total_tokens": prompt + completion,
            "completion_tokens_details": {"reasoning_tokens": reasoning},
        }));
    }
    fn set_title_reply(&self, title: impl Into<String>) {
        self.state().title_reply = Some(title.into());
    }
    fn title_requests(&self) -> Vec<Value> {
        self.state().title_requests.clone()
    }
}

impl FakeExt for FakeLlm {
    fn state(&self) -> std::sync::MutexGuard<'_, hya_e2e::FakeState> {
        self.state.lock().unwrap()
    }
}

#[track_caller]
pub fn assert_success(output: &Output) {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

pub trait BackendExt {
    fn project(&self) -> PathBuf;
    fn db(&self) -> PathBuf;
    fn xdg_config_home(&self) -> PathBuf;
    fn xdg_data_home(&self) -> PathBuf;
    fn workdir_str(&self) -> String;
    fn cli(&self, args: &[&str]) -> Result<Output, E2eError>;
    fn bundle_cli(&self, args: &[&str]) -> Result<Output, E2eError>;
    fn wait_stderr_line(&self, prefix: &str, timeout: Duration) -> Result<String, E2eError>;
}

impl BackendExt for BackendProcess {
    fn project(&self) -> PathBuf {
        self.root.join("project")
    }
    fn db(&self) -> PathBuf {
        self.root.join("sessions.db")
    }
    fn xdg_config_home(&self) -> PathBuf {
        self.root.join("config")
    }
    fn xdg_data_home(&self) -> PathBuf {
        self.root.join("data")
    }
    fn workdir_str(&self) -> String {
        self.project().display().to_string()
    }
    fn cli(&self, args: &[&str]) -> Result<Output, E2eError> {
        Ok(self.std_command().args(args).output()?)
    }
    fn bundle_cli(&self, args: &[&str]) -> Result<Output, E2eError> {
        self.cli(args)
    }
    fn wait_stderr_line(&self, prefix: &str, timeout: Duration) -> Result<String, E2eError> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(l) = self
                .stderr
                .lock()
                .unwrap()
                .iter()
                .find(|l| l.starts_with(prefix))
            {
                return Ok(l.clone());
            }
            if Instant::now() >= deadline {
                return Err(E2eError::Msg(format!("timeout waiting for `{prefix}`")));
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

pub struct E2eEnvBuilder {
    scripts: Vec<ScriptStep>,
    routes: Vec<(String, Vec<ScriptStep>)>,
    bare: bool,
    yolo: bool,
    agent: String,
    binary: Option<PathBuf>,
    permission_model: String,
    code_mode: Option<String>,
    mcp: Vec<(String, Vec<String>)>,
    project_files: Vec<(String, Vec<u8>)>,
    preinstall_bundles: Vec<PathBuf>,
    additional_models: Vec<String>,
    extra_env: Vec<(String, String)>,
    serve_args: Vec<String>,
    enabled_builtin_bundles: Option<Vec<String>>,
}

impl Default for E2eEnvBuilder {
    fn default() -> Self {
        Self {
            scripts: Vec::new(),
            routes: Vec::new(),
            bare: false,
            yolo: true,
            agent: "hya-bare".into(),
            binary: None,
            permission_model: "bypass".into(),
            code_mode: None,
            mcp: Vec::new(),
            project_files: Vec::new(),
            preinstall_bundles: Vec::new(),
            additional_models: Vec::new(),
            extra_env: Vec::new(),
            serve_args: Vec::new(),
            enabled_builtin_bundles: None,
        }
    }
}

impl E2eEnvBuilder {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn scripts(mut self, scripts: Vec<ScriptStep>) -> Self {
        self.scripts = scripts;
        self
    }
    pub fn route(mut self, marker: impl Into<String>, steps: Vec<ScriptStep>) -> Self {
        self.routes.push((marker.into(), steps));
        self
    }
    pub fn bare(mut self, bare: bool) -> Self {
        self.bare = bare;
        self
    }
    pub fn yolo(mut self, yolo: bool) -> Self {
        self.yolo = yolo;
        self
    }
    pub fn permission_model(mut self, model: impl Into<String>) -> Self {
        self.permission_model = model.into();
        self
    }
    pub fn code_mode(mut self, mode: impl Into<String>) -> Self {
        self.code_mode = Some(mode.into());
        self
    }
    pub fn agent(mut self, agent: impl Into<String>) -> Self {
        self.agent = agent.into();
        self
    }
    pub fn binary(mut self, path: PathBuf) -> Self {
        self.binary = Some(path);
        self
    }
    pub fn backend_env(mut self, k: impl Into<String>, v: impl Into<String>) -> Self {
        self.extra_env.push((k.into(), v.into()));
        self
    }
    pub fn serve_arg(mut self, arg: impl Into<String>) -> Self {
        self.serve_args.push(arg.into());
        self
    }
    pub fn builtin_bundles(mut self, ids: &[&str]) -> Self {
        self.enabled_builtin_bundles = Some(ids.iter().map(|id| (*id).to_owned()).collect());
        self
    }
    pub fn with_mcp_echo(mut self) -> Self {
        self.project_files.push((
            MCP_ECHO_SCRIPT_REL.into(),
            mcp_echo_script().as_bytes().to_vec(),
        ));
        self.mcp.push((
            "echo".into(),
            vec!["python3".into(), MCP_ECHO_SCRIPT_REL.into()],
        ));
        self
    }
    pub fn skill_file(self, relative: impl Into<String>, body: impl Into<String>) -> Self {
        self.project_file(relative, body.into().into_bytes())
    }
    pub fn project_file(mut self, relative: impl Into<String>, body: impl Into<Vec<u8>>) -> Self {
        self.project_files.push((relative.into(), body.into()));
        self
    }
    pub fn additional_models<I: IntoIterator<Item = S>, S: Into<String>>(
        mut self,
        models: I,
    ) -> Self {
        self.additional_models
            .extend(models.into_iter().map(Into::into));
        self
    }
    pub fn preinstall_bundle(mut self, package: PathBuf) -> Self {
        self.preinstall_bundles.push(package);
        self
    }

    async fn build_inner(self, serve: bool) -> Result<E2eEnv, E2eError> {
        let mut global_args = Vec::new();
        if self.bare {
            global_args.push("--bare".into());
        }
        if self.yolo {
            global_args.push("--yolo".into());
        }
        let mut env_vars = self.extra_env;
        if !self.mcp.is_empty() {
            env_vars.push(("HYA_DEFER_SIDEPLANES".into(), "0".into()));
        }
        let spec = BackendSpec {
            binary: self.binary.unwrap_or_else(default_backend_bin),
            fake_base_url: String::new(),
            global_args,
            serve_args: self.serve_args,
            env: env_vars,
        };
        let mut env = E2eEnv::start(spec, self.scripts).await?;
        for (marker, steps) in self.routes {
            env.fake.route(marker, steps);
        }
        let project = env.backend.project();
        for (rel, body) in self.project_files {
            let p = project.join(rel);
            if let Some(parent) = p.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(p, body)?;
        }
        let cfg_dir = env.backend.xdg_config_home().join("hya");
        if self.permission_model != "bypass" {
            let canon = std::fs::canonicalize(&project).unwrap_or_else(|_| project.clone());
            std::fs::write(
                cfg_dir.join("permissions.toml"),
                format!(
                    "schema_version = 1\ndefault_mode = {}\n\n[projects.{}]\ntrust = \"all\"\n",
                    serde_json::to_string(&self.permission_model).unwrap(),
                    serde_json::to_string(&canon.to_string_lossy()).unwrap(),
                ),
            )?;
        }
        if !self.additional_models.is_empty() {
            let mut m = std::fs::read_to_string(cfg_dir.join("models.toml"))?;
            for id in self.additional_models {
                m.push_str(&format!(
                    "\n[[providers.fake.models]]\nid = {}\n",
                    serde_json::to_string(&id).unwrap()
                ));
            }
            std::fs::write(cfg_dir.join("models.toml"), m)?;
        }
        if !self.mcp.is_empty()
            || self.code_mode.is_some()
            || self.enabled_builtin_bundles.is_some()
        {
            let mut mcp_toml = if self.mcp.is_empty() {
                "[mcp]\n".to_string()
            } else {
                String::new()
            };
            for (name, argv) in &self.mcp {
                let parts: Vec<String> = argv
                    .iter()
                    .map(|a| {
                        let abs = project.join(a);
                        let s = if abs.is_file() {
                            abs.display().to_string()
                        } else {
                            a.clone()
                        };
                        serde_json::to_string(&s).unwrap()
                    })
                    .collect();
                mcp_toml.push_str(&format!(
                    "[mcp.{name}]\ncommand = [{}]\nenabled = true\n",
                    parts.join(", ")
                ));
            }
            let tools_toml = self
                .code_mode
                .as_ref()
                .map(|m| {
                    format!(
                        "\n[tools.code]\nmode = {}\n",
                        serde_json::to_string(m).unwrap()
                    )
                })
                .unwrap_or_default();
            let bundles_toml = self
                .enabled_builtin_bundles
                .as_ref()
                .map(|ids| {
                    let list: Vec<_> = ids
                        .iter()
                        .map(|id| serde_json::to_string(id).unwrap())
                        .collect();
                    format!(
                        "\n[bundles.builtin]\nprofile = \"bare\"\nenable = [{}]\n",
                        list.join(", ")
                    )
                })
                .unwrap_or_default();
            std::fs::write(
                cfg_dir.join("config.toml"),
                format!(
                    "schema_version = 3\ndefault_model = \"fake/model\"\n\n{mcp_toml}\n[plugins]\n{tools_toml}{bundles_toml}"
                ),
            )?;
        }
        for pkg in self.preinstall_bundles {
            let out = env
                .backend
                .cli(&["bundle", "install", "-y", pkg.to_str().unwrap()])?;
            if !out.status.success() {
                return Err(E2eError::Msg(format!(
                    "preinstall {} failed: {}",
                    pkg.display(),
                    String::from_utf8_lossy(&out.stderr)
                )));
            }
        }
        if serve {
            let mut be = env.backend;
            let be = tokio::task::spawn_blocking(move || {
                be.reopen()?;
                Ok::<_, E2eError>(be)
            })
            .await
            .map_err(|e| E2eError::Msg(e.to_string()))??;
            env.client = Client::new(be.url.clone());
            env.backend = be;
        }
        Ok(env)
    }

    pub async fn build(self) -> Result<E2eEnv, E2eError> {
        self.build_inner(true).await
    }

    pub async fn build_headless(self) -> Result<HeadlessEnv, E2eError> {
        self.build_inner(false).await
    }
}

#[allow(async_fn_in_trait)]
pub trait EnvExt {
    fn command(&self) -> tokio::process::Command;
    fn exec_command(&self, db_name: &str) -> tokio::process::Command;
    async fn create_session(&self) -> Result<SessionId, E2eError>;
    async fn create_session_with_agent(&self, agent: &str) -> Result<SessionId, E2eError>;
    async fn create_child_session(
        &self,
        parent: SessionId,
        agent: &str,
    ) -> Result<SessionId, E2eError>;
    async fn prompt(
        &self,
        session: SessionId,
        text: impl Into<String>,
    ) -> Result<pb::TurnInfo, E2eError>;
    async fn events(
        &self,
        session: SessionId,
        since_seq: Option<u64>,
    ) -> Result<Vec<Envelope>, E2eError>;
    fn read_project_file(&self, relative: &str) -> Result<String, E2eError>;
    fn project_path(&self, relative: &str) -> PathBuf;
    async fn get_json(&self, path: &str) -> Result<Value, E2eError>;
    async fn post_json(&self, path: &str, body: &Value) -> Result<Value, E2eError>;
    async fn patch_json(&self, path: &str, body: &Value) -> Result<Value, E2eError>;
    async fn list_permissions(&self) -> Result<Value, E2eError>;
    async fn reply_permission(&self, request_id: &str, reply: &str) -> Result<(), E2eError>;
    async fn wait_permission_id(&self, timeout: Duration) -> Result<String, E2eError>;
    async fn prompt_with_permission_reply(
        &self,
        session: SessionId,
        text: impl Into<String>,
        reply: &str,
        timeout: Duration,
    ) -> Result<pb::TurnInfo, E2eError>;
    async fn list_sessions(&self) -> Result<pb::ListSessionsResponse, E2eError>;
    async fn list_agents(&self) -> Result<Value, E2eError>;
    async fn session_context(&self, session: &SessionId) -> Result<Value, E2eError>;
    async fn session_todos(&self, session: &SessionId) -> Result<Value, E2eError>;
    async fn wait_session_idle(
        &self,
        session: &SessionId,
        timeout: Duration,
    ) -> Result<(), E2eError>;
    async fn wait_mcp_connected(&self, name: &str, timeout: Duration) -> Result<Value, E2eError>;
    fn diagnostics(&self) -> String;
}

impl EnvExt for E2eEnv {
    fn command(&self) -> tokio::process::Command {
        let mut cmd = tokio::process::Command::from(self.backend.std_command());
        cmd.kill_on_drop(true);
        cmd
    }
    fn exec_command(&self, db_name: &str) -> tokio::process::Command {
        let mut cmd = self.command();
        cmd.args(["--yolo", "--model", "fake/model", "--db"])
            .arg(self.backend.root.join(db_name))
            .arg("exec");
        cmd
    }
    async fn create_session(&self) -> Result<SessionId, E2eError> {
        self.create_session_with_agent("hya-bare").await
    }
    async fn create_session_with_agent(&self, agent: &str) -> Result<SessionId, E2eError> {
        create_session_for(self, agent, String::new()).await
    }
    async fn create_child_session(
        &self,
        parent: SessionId,
        agent: &str,
    ) -> Result<SessionId, E2eError> {
        create_session_for(self, agent, parent.to_string()).await
    }
    async fn prompt(
        &self,
        session: SessionId,
        text: impl Into<String>,
    ) -> Result<pb::TurnInfo, E2eError> {
        self.client
            .prompt_text(&session.to_string(), text)
            .await
            .map_err(|e| E2eError::Msg(e.to_string()))
    }
    async fn events(
        &self,
        session: SessionId,
        since_seq: Option<u64>,
    ) -> Result<Vec<Envelope>, E2eError> {
        load_raw_events(&self.client, session, since_seq).await
    }
    fn read_project_file(&self, relative: &str) -> Result<String, E2eError> {
        Ok(std::fs::read_to_string(
            self.backend.project().join(relative),
        )?)
    }
    fn project_path(&self, relative: &str) -> PathBuf {
        self.backend.project().join(relative)
    }
    async fn get_json(&self, path: &str) -> Result<Value, E2eError> {
        req_json(self, Method::GET, path, None).await
    }
    async fn post_json(&self, path: &str, body: &Value) -> Result<Value, E2eError> {
        req_json(self, Method::POST, path, Some(body)).await
    }
    async fn patch_json(&self, path: &str, body: &Value) -> Result<Value, E2eError> {
        req_json(self, Method::PATCH, path, Some(body)).await
    }
    async fn list_permissions(&self) -> Result<Value, E2eError> {
        Ok(self
            .get_json("/v2/interactions?type=INTERACTION_TYPE_PERMISSION")
            .await?
            .get("interactions")
            .cloned()
            .unwrap_or_else(|| json!([])))
    }
    async fn reply_permission(&self, request_id: &str, reply: &str) -> Result<(), E2eError> {
        let (allowed, persist) = match reply {
            "once" => (true, false),
            "always" => (true, true),
            _ => (false, false),
        };
        let _ = self
            .post_json(
                &format!("/v2/interactions/{request_id}/respond"),
                &json!({"permission": {"allowed": allowed, "persist": persist}}),
            )
            .await?;
        Ok(())
    }
    async fn wait_permission_id(&self, timeout: Duration) -> Result<String, E2eError> {
        wait_until("permission request", timeout, || async {
            Ok(self
                .list_permissions()
                .await?
                .as_array()
                .and_then(|r| r.first())
                .and_then(|r| r["id"].as_str())
                .is_some())
        })
        .await?;
        self.list_permissions()
            .await?
            .as_array()
            .and_then(|r| r.first())
            .and_then(|r| r["id"].as_str())
            .map(str::to_owned)
            .ok_or_else(|| E2eError::Msg("permission id missing".into()))
    }
    async fn prompt_with_permission_reply(
        &self,
        session: SessionId,
        text: impl Into<String>,
        reply: &str,
        timeout: Duration,
    ) -> Result<pb::TurnInfo, E2eError> {
        let replier = async {
            self.reply_permission(&self.wait_permission_id(timeout).await?, reply)
                .await
        };
        let (p, r) = tokio::join!(self.prompt(session, text), replier);
        match (p, r) {
            (Ok(t), _) => Ok(t),
            (Err(_), Err(e)) | (Err(e), Ok(())) => Err(e),
        }
    }
    async fn list_sessions(&self) -> Result<pb::ListSessionsResponse, E2eError> {
        self.client
            .list_sessions()
            .await
            .map_err(|e| E2eError::Msg(e.to_string()))
    }
    async fn list_agents(&self) -> Result<Value, E2eError> {
        self.get_json("/v2/agents").await
    }
    async fn session_context(&self, session: &SessionId) -> Result<Value, E2eError> {
        let m = self
            .get_json(&format!("/v2/sessions/{session}/messages"))
            .await?;
        Ok(json!({"data": m.get("messages").cloned().unwrap_or_else(|| json!([]))}))
    }
    async fn session_todos(&self, session: &SessionId) -> Result<Value, E2eError> {
        self.get_json(&format!("/v2/sessions/{session}/todo")).await
    }
    async fn wait_session_idle(
        &self,
        session: &SessionId,
        timeout: Duration,
    ) -> Result<(), E2eError> {
        let key = session.to_string();
        wait_until("session idle", timeout, || async {
            Ok(!self
                .list_sessions()
                .await?
                .sessions
                .iter()
                .any(|r| r.id == key && r.busy))
        })
        .await
    }
    async fn wait_mcp_connected(&self, name: &str, timeout: Duration) -> Result<Value, E2eError> {
        wait_until(&format!("mcp {name} connected"), timeout, || async {
            let s = self.get_json("/v2/mcp").await.unwrap_or(Value::Null);
            Ok(s["servers"].as_array().is_some_and(|rows| {
                rows.iter()
                    .any(|r| r["name"] == name && r["state"] == "MCP_SERVER_STATE_CONNECTED")
            }))
        })
        .await?;
        self.get_json("/v2/mcp").await
    }
    fn diagnostics(&self) -> String {
        format!(
            "url={} project={} fake_requests={} remaining_scripts={}",
            self.backend.url,
            self.backend.project().display(),
            self.fake.request_count(),
            self.fake.remaining_scripts(),
        )
    }
}

async fn create_session_for(
    env: &E2eEnv,
    agent: &str,
    parent: String,
) -> Result<SessionId, E2eError> {
    let resp = env
        .client
        .create_session(&pb::CreateSessionRequest {
            agent: agent.into(),
            model: "fake/model".into(),
            workdir: Some(env.backend.workdir_str()),
            parent,
            ..Default::default()
        })
        .await
        .map_err(|e| E2eError::Msg(e.to_string()))?;
    resp.session
        .and_then(|s| s.id.parse().ok())
        .ok_or_else(|| E2eError::Msg("missing session id".into()))
}

async fn req_json(
    env: &E2eEnv,
    method: Method,
    path: &str,
    body: Option<&Value>,
) -> Result<Value, E2eError> {
    let mut req = env
        .http
        .request(method.clone(), format!("{}{path}", env.backend.url));
    if let Some(b) = body {
        req = req.json(b);
    }
    let resp = req.send().await.map_err(|e| E2eError::Msg(e.to_string()))?;
    let status = resp.status();
    let text = resp
        .text()
        .await
        .map_err(|e| E2eError::Msg(e.to_string()))?;
    if !status.is_success() {
        return Err(E2eError::Msg(format!(
            "{method} {path} -> {status}: {text}"
        )));
    }
    if text.trim().is_empty() {
        Ok(Value::Null)
    } else {
        serde_json::from_str(&text).map_err(|e| E2eError::Msg(e.to_string()))
    }
}
