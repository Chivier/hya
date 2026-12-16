//! Headless execution: signals, runtime composition, JSONL streaming, routed SDK, and drivers.
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::io::{Read as _, Write};
use std::time::Duration;

use anyhow::{Context as _, Result, bail, ensure};
use hya_api::sdk::{Sdk, SdkError};
use hya_api::v2 as pb;
use hya_native_v3_wire::domain::{Envelope, Event, FinishCause, Projection, SessionId};
use tokio::signal::unix::{Signal, SignalKind, signal};
use tokio::sync::{broadcast, oneshot};
use tokio_util::sync::CancellationToken;

use crate::app::{BuiltSessionEngine, open_store, prepare_driver, run_headless_lead};
use crate::cli_args::Cli;
use crate::engine::{AgentSpec, CreateSession, render_transcript};
use crate::plugin::child_io::exit_with_child_cleanup;
use crate::store::{SessionStore, StoreError};
use crate::{bundle_cli, daemon, jobj};

const POLL: Duration = Duration::from_millis(250);
const SIGQUIT_EXIT_CODE: i32 = 128 + libc::SIGQUIT;

#[derive(Clone, Debug, Default)]
pub(crate) struct RunFlags {
    pub(crate) model: Option<String>,
    pub(crate) yolo: bool,
    pub(crate) runtime: crate::app::RuntimeFlags,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum StopSignal {
    Interrupt,
    Terminate,
}
impl StopSignal {
    fn cause(self) -> FinishCause {
        if self == Self::Interrupt {
            FinishCause::UserCancel
        } else {
            FinishCause::Shutdown
        }
    }
    fn code(self) -> i32 {
        if self == Self::Interrupt { 130 } else { 143 }
    }
}
pub(crate) fn exit_stopped(s: StopSignal) -> ! {
    let _ = std::io::stdout().flush();
    exit_with_child_cleanup(s.code());
}
pub(crate) fn exit_if_stopped(s: Option<StopSignal>) {
    if let Some(s) = s {
        exit_stopped(s);
    }
}

pub(crate) struct Signals {
    int: Signal,
    term: Signal,
    quit: Signal,
    hup: Option<Signal>,
}
pub(crate) type StopSignals = Signals;
pub(crate) type HangupSignals = Signals;

impl Signals {
    pub(crate) fn install() -> Result<Self> {
        Ok(Self {
            int: signal(SignalKind::interrupt())?,
            term: signal(SignalKind::terminate())?,
            quit: signal(SignalKind::quit())?,
            hup: signal(SignalKind::hangup()).ok(),
        })
    }
    pub(crate) async fn recv(&mut self) -> StopSignal {
        if self.recv_sig().await == libc::SIGINT {
            StopSignal::Interrupt
        } else {
            StopSignal::Terminate
        }
    }
    pub(crate) async fn recv_sig(&mut self) -> i32 {
        tokio::select! {
            _ = self.quit.recv() => exit_with_child_cleanup(SIGQUIT_EXIT_CODE),
            _ = self.int.recv() => libc::SIGINT,
            _ = self.term.recv() => libc::SIGTERM,
            _ = async { if let Some(h) = &mut self.hup { h.recv().await; } else { std::future::pending::<()>().await; } } => libc::SIGHUP,
        }
    }
    pub(crate) async fn guard_drain<T>(
        &mut self,
        st: &SessionStore,
        already: bool,
        fut: impl Future<Output = T>,
    ) -> T {
        tokio::select! {
            biased;
            sig = self.recv() => {
                if already && sig == StopSignal::Interrupt {
                    eprintln!("hya: interrupted again; exiting without finishing the drain");
                }
                let _ = std::io::stdout().flush();
                crate::tool::deadline::shutdown_background_jobs().await;
                st.drain_and_report_exit(Duration::ZERO).await;
                exit_stopped(sig);
            }
            out = fut => out,
        }
    }
    pub(crate) async fn drain_store_on_exit(&mut self, st: &SessionStore, already: bool) {
        self.guard_drain(
            st,
            already,
            st.drain_and_report_exit(crate::store::EXIT_DRAIN_TIMEOUT),
        )
        .await;
    }
}

struct HeadlessRt {
    built: BuiltSessionEngine,
    agent: AgentSpec,
    default_agent: Option<String>,
    explicit_model: bool,
    responder: tokio::task::JoinHandle<()>,
    session: Option<SessionId>,
}
impl Drop for HeadlessRt {
    fn drop(&mut self) {
        self.responder.abort();
    }
}

#[derive(Clone, Copy)]
enum Launch {
    FreshRun,
    Configured,
    Offline,
}

impl HeadlessRt {
    async fn start(store: SessionStore, flags: RunFlags, launch: Launch) -> Result<Self> {
        let (explicit_model, exit_store) = (flags.model.is_some(), store.clone());
        let res = async {
            let (mut rt, yolo, proj_plugins) = if matches!(launch, Launch::Offline) {
                let sel = crate::app::builtin_selection_for(
                    flags.runtime.bare,
                    flags.runtime.bundles.as_deref(),
                )?;
                let kinds = std::sync::Arc::new(crate::app::provider_kinds::ProviderKinds::core());
                let mut rt = crate::app::offline_runtime(flags.model, kinds)
                    .with_active_permissions()?
                    .with_flags(flags.runtime);
                rt.settings.set_builtin_bundles(sel);
                (rt, false, false)
            } else {
                crate::app::config::first_run_config_bootstrap(false)?;
                let rt = crate::app::resolve_runtime(flags.model, flags.runtime).await?;
                crate::app::startup_trace::mark("runtime_resolved", None);
                (rt, flags.yolo, true)
            };
            if matches!(launch, Launch::FreshRun) {
                rt.settings.permission_mode = crate::app::config::RuntimePermissionMode::Headless;
            }
            let rt = rt.with_yolo(yolo);
            let agent = crate::app::agent_for_runtime(&rt, None)?;
            let build = crate::app::EngineBuild {
                pure: rt.pure,
                project_plugins: proj_plugins,
                ..Default::default()
            };
            let built = crate::app::build_session_engine(
                store,
                rt.router,
                &agent,
                rt.mcp,
                rt.plugins,
                (rt.permission, rt.settings),
                build,
            )
            .await?;
            Ok::<_, anyhow::Error>((built, agent, rt.default_agent))
        }
        .await;
        let (mut built, agent, default_agent) = match res {
            Ok(v) => v,
            Err(e) => {
                exit_store
                    .drain_and_report_exit(crate::store::EXIT_DRAIN_TIMEOUT)
                    .await;
                return Err(e);
            }
        };
        let asks = match built.take_asks().context("asks receiver missing") {
            Ok(a) => a,
            Err(e) => {
                built.shutdown().await?;
                return Err(e);
            }
        };
        let _ = built.take_questions();
        let responder = crate::app::permission::spawn_reject_responder(asks);
        Ok(Self {
            built,
            agent,
            default_agent,
            explicit_model,
            responder,
            session: None,
        })
    }

    async fn open_session(&mut self, session: Option<SessionId>, cmd: &str) -> Result<SessionId> {
        let eng = self.built.engine();
        let s = if let Some(s) = session {
            ensure!(
                eng.read_projection_shared(s).await?.session.id.is_some(),
                "{cmd} Session `{s}` was not found"
            );
            let (scope, wd) = eng.catalog_place_for_session(s).await?;
            eng.validate_scope_trust(&wd, scope.roots())?;
            s
        } else {
            let a = &mut self.agent;
            a.workdir = crate::engine::catalog_scope::canonical_project_path(&a.workdir)?;
            eng.validate_scope_trust(&a.workdir, &[])?;
            let st = eng.store();
            let proj = match crate::engine::catalog_scope::resolve_project(st, &a.workdir).await? {
                Some(p) => p,
                None => {
                    st.ensure_project_for_path(&a.workdir.to_string_lossy())
                        .await?
                        .0
                }
            };
            let roots: Vec<_> = proj.roots.into_iter().map(Into::into).collect();
            eng.validate_scope_trust(&a.workdir, &roots)?;
            a.name = crate::app::resolve_headless_agent_name(
                &eng,
                &a.workdir,
                None,
                self.default_agent.as_deref(),
            )
            .await?;
            let model = if self.explicit_model {
                a.model.clone()
            } else {
                self.built.effective_root_model(a, &a.workdir).await?
            };
            eng.create(CreateSession {
                parent: None,
                agent: a.name.clone(),
                model,
                workdir: a.workdir.to_string_lossy().into_owned(),
                project: Some(proj.id),
                kind: hya_native_v3_wire::domain::SessionKind::Project,
                additional_roots: Vec::new(),
            })
            .await?
        };
        eng.headless_run_lines(s, crate::tool::host_runtime::HeadlessRunPhase::Start)
            .await;
        self.session = Some(s);
        eng.notify_runtime_restored().await?;
        Ok(s)
    }

    async fn run_work<T>(
        &self,
        sigs: &mut Signals,
        cancel: &CancellationToken,
        work: impl Future<Output = T>,
    ) -> (T, Option<StopSignal>) {
        tokio::pin!(work);
        let stop = tokio::select! { out = &mut work => return (out, None), s = sigs.recv() => s };
        eprintln!("hya: stopping — draining in-flight turns (Ctrl-C again to exit now)");
        self.built.engine().begin_drain(stop.cause());
        cancel.cancel();
        let st = self.built.engine().store().clone();
        let out = tokio::select! {
            (out, _, ()) = async { tokio::join!(&mut work, self.built.drain_turns(stop.cause()), crate::tool::deadline::shutdown_background_jobs()) } => out,
            _ = sigs.quit.recv() => exit_with_child_cleanup(SIGQUIT_EXIT_CODE),
            _ = sigs.int.recv() => {
                eprintln!("hya: interrupted again; exiting without finishing the drain");
                let _ = std::io::stdout().flush();
                crate::tool::deadline::shutdown_background_jobs().await;
                st.drain_and_report_exit(Duration::ZERO).await;
                exit_stopped(StopSignal::Interrupt);
            }
        };
        (out, Some(stop))
    }

    async fn shutdown(&mut self) -> Result<()> {
        self.responder.abort();
        if let Some(s) = self.session.take() {
            self.built
                .engine()
                .headless_run_lines(s, crate::tool::host_runtime::HeadlessRunPhase::End)
                .await;
        }
        self.built
            .shutdown()
            .await
            .context("shutdown headless runtime")
    }
}

pub(crate) fn apply_trust_override(cli: &Cli) -> crate::app::config::ProjectTrustStatus {
    let t = cli
        .trust
        .as_deref()
        .and_then(crate::app::config::ProjectTrust::parse);
    crate::app::config::set_cli_trust_override(t);
    t
}
pub(crate) fn preflight_project_trust(cli: &Cli) -> Result<()> {
    crate::admin::preflight_trust(&std::env::current_dir()?, apply_trust_override(cli))
}

struct JsonStream<W: Write> {
    out: W,
    root: SessionId,
    tree: Option<(HashSet<SessionId>, HashSet<SessionId>, SessionStore)>,
    printed: HashSet<u64>,
    lag_fault: Option<String>,
}

impl<W: Write> JsonStream<W> {
    fn new(out: W, root: SessionId, tree_store: Option<SessionStore>) -> Self {
        let tree = tree_store.map(|s| (HashSet::from([root]), HashSet::new(), s));
        Self {
            out,
            root,
            tree,
            printed: HashSet::new(),
            lag_fault: None,
        }
    }
    fn print(&mut self, env: &Envelope) -> std::io::Result<bool> {
        let ok = env.seq.0 != 0
            && match &self.tree {
                None => env.event.session() == Some(self.root),
                Some((ss, _, _)) => env.event.session().is_some_and(|id| ss.contains(&id)),
            };
        if !ok || !self.printed.insert(env.seq.0) {
            return Ok(false);
        }
        writeln!(
            self.out,
            "{}",
            serde_json::to_string(env).map_err(|e| std::io::Error::other(e.to_string()))?
        )?;
        Ok(true)
    }
    fn replayed(&mut self, env: &Envelope) -> std::io::Result<()> {
        if let Some((ss, _, _)) = &mut self.tree
            && let Some(id) = env.event.session()
        {
            ss.insert(id);
        }
        self.print(env)?;
        Ok(())
    }
    async fn replay(&self, st: &SessionStore, bounded: bool) -> Result<Vec<Envelope>, StoreError> {
        let (t, is_tree) = (st.read_timeout(), self.tree.is_some());
        let fut = async {
            if is_tree {
                st.replay_tree(self.root).await
            } else {
                st.replay(self.root).await
            }
        };
        if !bounded {
            return fut.await;
        }
        let op = if is_tree { "replay_tree" } else { "replay" };
        tokio::time::timeout(t, fut)
            .await
            .map_err(|_| StoreError::StorageTimeout {
                operation: op,
                timeout: t,
            })?
    }
    async fn live(&mut self, env: &Envelope) -> std::io::Result<()> {
        if let Some((ss, out_s, st)) = &mut self.tree
            && let Some(id) = env.event.session()
            && env.seq.0 != 0
            && !ss.contains(&id)
            && !out_s.contains(&id)
        {
            let (mut path, mut cur, t) = (HashSet::new(), id, st.read_timeout());
            let mem = tokio::time::timeout(t, async {
                loop {
                    if ss.contains(&cur) {
                        return Ok::<_, StoreError>(Some(true));
                    }
                    if out_s.contains(&cur) || !path.insert(cur) {
                        return Ok(Some(false));
                    }
                    match st.replay_page(cur, 0, 1).await?.first().map(|e| &e.event) {
                        Some(Event::SessionCreated {
                            parent: Some(p), ..
                        }) => cur = *p,
                        Some(Event::SessionCreated { parent: None, .. }) => return Ok(Some(false)),
                        _ => return Ok(None),
                    }
                }
            })
            .await
            .map_err(|_| StoreError::StorageTimeout {
                operation: "tree child creation",
                timeout: t,
            });
            match mem.and_then(|r| r) {
                Ok(Some(true)) => ss.extend(path),
                Ok(Some(false)) => out_s.extend(path),
                Ok(None) => {}
                Err(e) if e.is_storage_fault() => {
                    self.lag_fault.get_or_insert_with(|| e.to_string());
                    return Ok(());
                }
                Err(e) => return Err(std::io::Error::other(e)),
            }
        }
        self.print(env)?;
        Ok(())
    }
    async fn run_bus(
        mut self,
        mut rx: broadcast::Receiver<Envelope>,
        mut done: oneshot::Receiver<()>,
        st: SessionStore,
    ) -> std::io::Result<Self> {
        if let Ok(envs) = self.replay(&st, false).await {
            for e in &envs {
                self.replayed(e)?;
            }
        }
        loop {
            tokio::select! {
                biased;
                r = rx.recv() => match r {
                    Ok(e) => self.live(&e).await?,
                    Err(broadcast::error::RecvError::Lagged(_)) => match self.replay(&st, true).await {
                        Ok(envs) => for e in &envs { self.replayed(e)?; },
                        Err(e) if e.is_storage_fault() => { self.lag_fault.get_or_insert_with(|| e.to_string()); }
                        Err(_) => {}
                    },
                    Err(broadcast::error::RecvError::Closed) => break,
                },
                _ = &mut done => break,
            }
        }
        while let Ok(e) = rx.try_recv() {
            self.live(&e).await?;
        }
        Ok(self)
    }
    async fn finish(mut self, st: &SessionStore) -> Result<()> {
        let (mut warn, mut fatal) = (self.lag_fault.take(), None);
        match self.replay(st, true).await {
            Ok(envs) => {
                for e in &envs {
                    self.replayed(e)?;
                }
            }
            Err(e) if e.is_storage_fault() => {
                warn.get_or_insert_with(|| e.to_string());
            }
            Err(e) => fatal = Some(e),
        }
        let flush = self.out.flush();
        if let Some(r) = warn {
            eprintln!("warning: json replay unavailable ({r}); event stream may be incomplete");
        }
        if let Some(e) = fatal {
            return Err(e.into());
        }
        Ok(flush?)
    }
}

fn sdk_err(e: SdkError) -> anyhow::Error {
    match e {
        SdkError::Api { code, message } => anyhow::anyhow!("{code}: {message}"),
        o => anyhow::anyhow!("{o}"),
    }
}
fn sdk_client(url: &str) -> Result<(Sdk, String)> {
    let wd = std::env::current_dir()?.to_string_lossy().into_owned();
    Ok((
        Sdk::for_local_daemon(url.trim_end_matches('/'), wd.clone())?,
        wd,
    ))
}
async fn create_remote_session(sdk: &Sdk, wd: &str, model: Option<String>) -> Result<String> {
    let req = pb::CreateSessionRequest {
        model: model.unwrap_or_default(),
        workdir: Some(wd.into()),
        ..Default::default()
    };
    let s = sdk.create_session(req).await.map_err(sdk_err)?;
    ensure!(!s.id.is_empty(), "the server created no session");
    Ok(s.id)
}

pub(crate) struct Asks {
    root: String,
    in_tree: HashMap<String, bool>,
    answered: HashSet<String>,
}
impl Asks {
    pub(crate) fn new(root: String) -> Self {
        Self {
            in_tree: HashMap::from([(root.clone(), true)]),
            root,
            answered: HashSet::new(),
        }
    }
    pub(crate) async fn belongs(&mut self, sdk: &Sdk, session: &str) -> bool {
        let (mut chain, mut cur) = (Vec::new(), session.to_owned());
        let verdict = loop {
            if let Some(&k) = self.in_tree.get(&cur) {
                break k;
            }
            if cur.is_empty() || chain.len() > 64 {
                break false;
            }
            chain.push(cur.clone());
            match sdk.get_session(&cur).await {
                Ok(r) if !r.parent.is_empty() => cur = r.parent,
                _ => break cur == self.root,
            }
        };
        for s in chain {
            self.in_tree.insert(s, verdict);
        }
        verdict
    }
    async fn reject_pending(&mut self, sdk: &Sdk) {
        let Ok(pending) = sdk.list_interactions().await else {
            return;
        };
        for i in pending {
            if self.answered.contains(&i.id) || !self.belongs(sdk, &i.session).await {
                continue;
            }
            if i.group.is_some() {
                let r = pb::PermissionGroupResponse {
                    decision: pb::PermissionGroupDecision::DenyGroup as i32,
                    ..Default::default()
                };
                if let Err(e) = sdk.respond_permission_group(&i, r).await {
                    eprintln!("hya: could not deny permission group {}: {e}", i.id);
                    continue;
                }
            } else {
                let r = if i.r#type == pb::InteractionType::Question as i32 {
                    pb::respond_interaction_request::Response::Question(pb::QuestionResponse {
                        rejected: true,
                        ..Default::default()
                    })
                } else {
                    pb::respond_interaction_request::Response::Permission(pb::PermissionResponse {
                        allowed: false,
                        persist: false,
                    })
                };
                let _ = sdk.respond_interaction(&i.id, r).await;
            }
            self.answered.insert(i.id);
        }
    }
}

async fn replay_remote(sdk: &Sdk, id: &str, since: u64) -> Result<(Vec<Envelope>, u64)> {
    let r = sdk.list_raw_events(id, since).await.map_err(sdk_err)?;
    let envs = r
        .raw_envelopes
        .iter()
        .map(|l| serde_json::from_slice(l.as_bytes()).context("decode envelope"))
        .collect::<Result<Vec<_>>>()?;
    Ok((envs, r.next_seq.max(since)))
}

async fn routed_exec(
    url: &str,
    prompt: String,
    model: Option<String>,
    yolo: bool,
    json: bool,
    session: Option<String>,
    cont: bool,
) -> Result<()> {
    let (sdk, wd) = sdk_client(url)?;
    let id = if let Some(ex) = session {
        ex
    } else if cont {
        let mut page = None;
        let mut latest = None;
        loop {
            let resp = sdk.list_sessions(page).await.map_err(sdk_err)?;
            let roots = resp
                .sessions
                .into_iter()
                .filter(|s| s.parent.is_empty() && s.workdir == wd);
            latest = latest.into_iter().chain(roots).max_by_key(|s| {
                s.time_created
                    .as_ref()
                    .map_or((0, 0), |t| (t.seconds, t.nanos))
            });
            let Some(info) = resp.page.filter(|p| p.has_more) else {
                break;
            };
            page = Some(pb::PageRequest {
                cursor: info.next_cursor,
                ..Default::default()
            });
        }
        latest
            .map(|s| s.id)
            .with_context(|| format!("no active session found for {wd} to --continue"))?
    } else {
        create_remote_session(&sdk, &wd, model).await?
    };
    let sid: SessionId = id.parse()?;
    if yolo {
        let req = pb::UpdateSessionRequest {
            session: id.clone(),
            permission_mode: Some("yolo".into()),
            ..Default::default()
        };
        sdk.update_session(req).await.map_err(sdk_err)?;
    }
    let kind = pb::create_turn_request::Kind::Prompt(pb::PromptTurn {
        text: prompt,
        ..Default::default()
    });
    let turn = sdk.create_turn(&id, kind).await.map_err(sdk_err)?.id;
    let mut sigs = Signals::install()?;
    let mut printer = json.then(|| JsonStream::new(std::io::stdout(), sid, None));
    let (mut since, mut asks, mut stop, mut idle) = (0u64, Asks::new(id.clone()), None, 0u8);
    let info = loop {
        if let Some(p) = printer.as_mut() {
            let (envs, next) = replay_remote(&sdk, &id, since).await?;
            for e in &envs {
                p.print(e)?;
            }
            p.out.flush()?;
            since = next;
        }
        asks.reject_pending(&sdk).await;
        tokio::select! {
            info = sdk.wait_turn(&id, &turn, POLL) => {
                let info = info.map_err(sdk_err)?;
                if matches!(pb::TurnState::try_from(info.state), Ok(pb::TurnState::Finished | pb::TurnState::Failed | pb::TurnState::Cancelled)) { break info; }
                idle = if sdk.get_session(&id).await.map_or(true, |r| r.busy) { 0 } else { idle.saturating_add(1) };
                if idle >= 4 { break info; }
            }
            sig = sigs.recv() => {
                if sig == StopSignal::Interrupt && stop.is_some() {
                    eprintln!("hya: interrupted again; exiting (the turn keeps closing on the server)");
                    exit_stopped(StopSignal::Interrupt);
                }
                if stop.is_none() {
                    stop = Some(sig);
                    if sig == StopSignal::Interrupt { eprintln!("hya: stopping — cancelling the turn on the server (Ctrl-C again to exit now)"); }
                    let _ = sdk.cancel_turn(&id, &turn).await;
                }
            }
        }
    };
    let failed = info.state == pb::TurnState::Failed as i32;
    if let Some(mut p) = printer.take() {
        for e in &replay_remote(&sdk, &id, 0).await?.0 {
            p.print(e)?;
        }
        p.out.flush()?;
    } else if !failed {
        print!(
            "{}",
            render_transcript(&Projection::from_events(
                &replay_remote(&sdk, &id, 0).await?.0
            ))
        );
    }
    exit_if_stopped(stop);
    if failed {
        bail!(
            "run turn: {}",
            if info.error_message.is_empty() {
                info.error_code
            } else {
                info.error_message
            }
        );
    }
    ensure!(
        info.state != pb::TurnState::Cancelled as i32,
        "run turn: the turn was cancelled on the server"
    );
    ensure!(
        info.state == pb::TurnState::Finished as i32,
        "run turn: the turn did not finish on the server (state {})",
        pb::TurnState::try_from(info.state).map_or("unknown", |s| s.as_str_name())
    );
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ExecOutput {
    Transcript,
    Json,
    TreeJson,
}

pub(crate) struct ExecRun {
    pub(crate) prompt: String,
    pub(crate) actions: Option<crate::cli_args::ActionOutput>,
    pub(crate) output: ExecOutput,
    pub(crate) time_budget: Option<u64>,
    pub(crate) trust_override: bool,
    pub(crate) session: Option<String>,
    pub(crate) continue_session: bool,
}

pub(crate) fn read_prompt_arg(mut prompt: String) -> Result<String> {
    if prompt == "-" {
        prompt.clear();
        std::io::stdin().read_to_string(&mut prompt)?;
        if prompt.ends_with('\n') {
            prompt.pop();
        }
        ensure!(!prompt.is_empty(), "empty exec prompt on stdin");
    }
    Ok(prompt)
}

async fn race_start<T>(
    sigs: &mut Signals,
    st: &SessionStore,
    fut: impl Future<Output = Result<T>>,
) -> Result<T> {
    tokio::select! {
        r = fut => r,
        stop = sigs.recv() => {
            eprintln!("hya: stopping — draining store before exit");
            sigs.drain_store_on_exit(st, true).await;
            crate::tool::deadline::shutdown_background_jobs().await;
            exit_stopped(stop);
        }
    }
}

pub(crate) async fn exec_entry(run: ExecRun, db: &str, flags: RunFlags) -> Result<()> {
    match daemon::claim_or_memory(db, "exec").await? {
        daemon::Writer::Server(srv) => {
            for (bad, msg) in [
                (
                    run.trust_override,
                    "--trust is local to the process that runs the session",
                ),
                (
                    run.output == ExecOutput::TreeJson,
                    "--include-subagents requires an in-process JSON stream",
                ),
                (
                    flags.runtime.bare,
                    "--bare cannot apply to a running server (it loaded its own bundle profile)",
                ),
                (
                    flags.runtime.bundles.is_some(),
                    "--bundles cannot apply to a running server (it loaded its own bundle profile)",
                ),
                (
                    flags.runtime.pure,
                    "--pure cannot apply to a running server (it loaded its own context)",
                ),
                (
                    run.time_budget.is_some(),
                    "--time-budget cannot apply to a running server (its clock is not this run's)",
                ),
                (
                    flags.yolo && (run.session.is_some() || run.continue_session),
                    "--yolo cannot apply to an existing session on a running server",
                ),
            ] {
                if bad {
                    daemon::exit_unroutable("exec", db, &srv, msg);
                }
            }
            routed_exec(
                &srv.url,
                run.prompt,
                flags.model,
                flags.yolo,
                run.output == ExecOutput::Json,
                run.session,
                run.continue_session,
            )
            .await
        }
        daemon::Writer::Direct(store) => {
            let existing = if let Some(id) = run.session {
                Some(id.parse::<SessionId>()?)
            } else if run.continue_session {
                let cwd = std::env::current_dir()?.to_string_lossy().into_owned();
                let mut list = store.list_sessions().await?;
                list.sort_by_key(|a| std::cmp::Reverse(a.started_millis));
                let mut fb = None;
                for row in list {
                    let p = store.read_projection_shared(row.session).await?;
                    if p.session.parent.is_some() || p.session.archived_at_millis().is_some() {
                        continue;
                    }
                    if p.session.workdir.as_deref() == Some(cwd.as_str()) {
                        fb = Some(row.session);
                        break;
                    }
                    fb.get_or_insert(row.session);
                }
                Some(fb.context("no active session found to --continue")?)
            } else {
                None
            };
            cmd_exec(
                run.prompt,
                store,
                flags,
                run.output,
                run.time_budget,
                existing,
                run.actions,
            )
            .await
        }
    }
}

async fn cmd_exec(
    prompt: String,
    store: SessionStore,
    flags: RunFlags,
    output: ExecOutput,
    budget: Option<u64>,
    existing: Option<SessionId>,
    actions: Option<crate::cli_args::ActionOutput>,
) -> Result<()> {
    let mut sigs = Signals::install()?;
    if let Some(secs) = budget {
        crate::tool::deadline::install(Duration::from_secs(secs));
    }
    let es = store.clone();
    let launch = if existing.is_some() {
        Launch::Configured
    } else {
        Launch::FreshRun
    };
    let mut rt = match race_start(&mut sigs, &es, HeadlessRt::start(store, flags, launch)).await {
        Ok(r) => r,
        Err(e) => {
            sigs.guard_drain(
                &es,
                false,
                crate::tool::deadline::shutdown_background_jobs(),
            )
            .await;
            return Err(e);
        }
    };
    let session = match race_start(&mut sigs, &es, rt.open_session(existing, "headless")).await {
        Ok(s) => s,
        Err(e) => {
            let _ = rt.shutdown().await;
            return Err(e);
        }
    };
    let body = async {
        let engine = rt.built.engine();
        let focused =
            actions.map(|mode| engine.for_actions(mode == crate::cli_args::ActionOutput::Tables));
        let eng = focused.as_ref().unwrap_or(&engine);
        let mut jp = (output != ExecOutput::Transcript).then(|| {
            let ts = (output == ExecOutput::TreeJson).then(|| eng.store().clone());
            let (tx, rx) = oneshot::channel();
            let js = JsonStream::new(std::io::stdout(), session, ts);
            (
                tokio::spawn(js.run_bus(eng.bus().subscribe(), rx, eng.store().clone())),
                tx,
            )
        });
        let cancel = CancellationToken::new();
        let (turn, stop) = rt
            .run_work(
                &mut sigs,
                &cancel,
                run_headless_lead(eng, session, &rt.agent, cancel.clone(), prompt),
            )
            .await;
        let stopped = stop.is_some();
        sigs.guard_drain(
            &es,
            stopped,
            crate::tool::deadline::shutdown_background_jobs(),
        )
        .await;
        if !stopped {
            let cause = if turn.is_err() {
                FinishCause::LeaderFailed
            } else {
                FinishCause::Shutdown
            };
            sigs.guard_drain(&es, false, rt.built.drain_turns(cause))
                .await;
        }
        if let Some((task, tx)) = jp.take() {
            let st = eng.store().clone();
            sigs.guard_drain(&es, stopped, async move {
                let _ = tx.send(());
                task.await
                    .map_err(|e| anyhow::anyhow!("json stream task failed: {e}"))??
                    .finish(&st)
                    .await
            })
            .await?;
        } else if turn.is_ok() {
            let proj = sigs
                .guard_drain(&es, stopped, eng.read_projection_shared(session))
                .await?;
            print!("{}", render_transcript(&proj));
            let _ = std::io::stdout().flush();
        }
        Ok::<_, anyhow::Error>((turn, stop))
    }
    .await;
    let stopped = body.as_ref().ok().is_some_and(|(_, s)| s.is_some());
    let shut = sigs.guard_drain(&es, stopped, rt.shutdown()).await;
    sigs.guard_drain(
        &es,
        stopped,
        crate::tool::deadline::shutdown_background_jobs(),
    )
    .await;
    let (turn, stop) = body?;
    shut?;
    exit_if_stopped(stop);
    turn?;
    Ok(())
}

pub(crate) async fn cmd_driver(
    driver: &str,
    args: serde_json::Value,
    flags: RunFlags,
) -> Result<()> {
    let mut sigs = Signals::install()?;
    let st = open_store("").await?;
    let mut rt = race_start(
        &mut sigs,
        &st,
        HeadlessRt::start(st.clone(), flags, Launch::FreshRun),
    )
    .await?;
    let session = match rt.open_session(None, "headless").await {
        Ok(s) => s,
        Err(e) => {
            let _ = rt.shutdown().await;
            return Err(e);
        }
    };
    let cancel = CancellationToken::new();
    let req = crate::tool::host_runtime::DriverRequest {
        session,
        agent: Some(rt.agent.name.clone()),
        model: Some(rt.agent.model.clone()),
        workdir: rt.agent.workdir.clone(),
        args,
    };
    let res = match prepare_driver(&rt.built, driver, req, cancel.clone()) {
        Ok(w) => Ok(rt.run_work(&mut sigs, &cancel, w).await),
        Err(e) => Err(e),
    };
    let shut = rt.shutdown().await;
    let (report, stop) = res?;
    shut?;
    exit_if_stopped(stop);
    finish_driver_report(&report.with_context(|| format!("run driver {driver}"))?);
    Ok(())
}

pub(crate) async fn cmd_database_api(
    cli: &Cli,
    bundle: &str,
    api: &str,
    db_cfg: &bundle_cli::Database,
    args: serde_json::Value,
    flags: RunFlags,
) -> Result<()> {
    let db_path = crate::resolve_default_db(cli.db.as_deref())?;
    crate::store::validate_database_arg(&db_path)?;
    let cmd = db_cfg.command.as_str();
    if db_cfg.read {
        let cwd = std::env::current_dir()?;
        let proj = if !db_path.is_empty() && std::path::Path::new(&db_path).try_exists()? {
            crate::engine::catalog_scope::resolve_project(
                &crate::admin::open_ro_store(&db_path).await?,
                &cwd,
            )
            .await?
        } else {
            None
        };
        let roots: Vec<_> = match &proj {
            Some(p) if !p.roots.is_empty() => p.roots.iter().map(Into::into).collect(),
            _ => vec![cwd.clone()],
        };
        let body = jobj! { "args": args, "cwd": cwd.to_string_lossy() };
        let r = &flags.runtime;
        if let Some(reply) = crate::app::invoke_read_only_bundle_api_for(
            bundle,
            api,
            body,
            cwd.clone(),
            roots,
            r.bare,
            r.bundles.as_deref(),
            r.pure,
        )
        .await?
        {
            return print_api_report(bundle, api, reply.body);
        }
        let store = open_store("").await?;
        match proj {
            Some(p) => {
                store.create_project(&p.name, &p.roots).await?;
            }
            None => {
                store
                    .ensure_project_for_path(&cwd.to_string_lossy())
                    .await?;
            }
        }
        return cmd_bundle_api(bundle, api, args, store, None, cmd, flags, true).await;
    }
    let session = db_cfg
        .session(&args)
        .map(|id| {
            id.parse::<SessionId>()
                .with_context(|| format!("parse {cmd} Session id"))
        })
        .transpose()?;
    let claimed = if session.is_some() {
        daemon::claim(&db_path, cmd).await?
    } else {
        daemon::claim_or_memory(&db_path, cmd).await?
    };
    match claimed {
        daemon::Writer::Server(srv) => {
            if cli.trust.is_some() {
                daemon::exit_unroutable(
                    cmd,
                    &db_path,
                    &srv,
                    "--trust is local to the process that runs the session",
                );
            }
            if let Some(r) = db_cfg.refusal(&args, cli) {
                daemon::exit_unroutable(cmd, &db_path, &srv, r);
            }
            let failed = |e: SdkError| anyhow::anyhow!("{bundle} {api}: {}", sdk_err(e));
            let (sdk, wd) = sdk_client(&srv.url)?;
            let sid = session.map(|s| s.to_string());
            if let Some(s) = &sid {
                sdk.get_session(s).await.map_err(sdk_err)?;
            }
            let ep = sdk
                .list_bundle_apis(sid.as_deref())
                .await
                .map_err(failed)?
                .apis
                .into_iter()
                .find(|e| e.bundle == bundle && e.api == api)
                .with_context(|| format!("bundle `{bundle}` serves no API endpoint `{api}`"))?;
            let method = reqwest::Method::from_bytes(ep.method.as_bytes())?;
            let body = jobj! { "args": args, "cwd": wd };
            let reply = if ep.scope != crate::engine::ApiScope::Session.as_str() {
                sdk.invoke_global_bundle_api_unbounded(bundle, method, &ep.path, None, Some(&body))
                    .await
                    .map_err(failed)?
            } else {
                let s = match sid {
                    Some(s) => s,
                    None => create_remote_session(&sdk, &wd, flags.model).await?,
                };
                let mut asks = Asks::new(s.clone());
                tokio::select! {
                    r = sdk.invoke_session_bundle_api_unbounded(&s, bundle, method, &ep.path, None, Some(&body)) => r.map_err(failed)?,
                    _ = async { loop { asks.reject_pending(&sdk).await; tokio::time::sleep(POLL).await; } } => unreachable!(),
                }
            };
            print_api_report(bundle, api, reply)
        }
        daemon::Writer::Direct(store) => {
            cmd_bundle_api(bundle, api, args, store, session, cmd, flags, false).await
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn cmd_bundle_api(
    bundle: &str,
    api: &str,
    args: serde_json::Value,
    store: SessionStore,
    session: Option<SessionId>,
    cmd: &str,
    flags: RunFlags,
    offline: bool,
) -> Result<()> {
    let body = jobj! { "args": args, "cwd": std::env::current_dir()?.to_string_lossy() };
    let (es, mut sigs) = (store.clone(), Signals::install()?);
    let (mut rt, call, created) = race_start(&mut sigs, &es, async {
        let launch = if offline {
            Launch::Offline
        } else {
            Launch::Configured
        };
        let mut rt = HeadlessRt::start(store, flags, launch).await?;
        let prep = async {
            let ep = rt
                .built
                .engine()
                .bundle_apis()
                .await
                .into_iter()
                .find(|p| p.bundle == bundle)
                .and_then(|p| p.apis.into_iter().find(|e| e.id == api))
                .with_context(|| format!("bundle `{bundle}` serves no API endpoint `{api}`"))?;
            let (sid, cr) = if ep.scope == crate::engine::ApiScope::Session {
                let o = rt.open_session(session, cmd).await?;
                let cr = if session.is_none() {
                    Some((
                        o,
                        rt.built.engine().read_projection_shared(o).await?.last_seq,
                    ))
                } else {
                    None
                };
                (Some(o), cr)
            } else {
                (None, None)
            };
            let call = crate::engine::BundleApiCall {
                bundle: bundle.into(),
                method: ep.method,
                session: sid,
                path: ep.path.as_str().into(),
                query: Default::default(),
                body,
            };
            Ok::<_, anyhow::Error>((call, cr))
        }
        .await;
        match prep {
            Ok((c, cr)) => Ok((rt, c, cr)),
            Err(e) => {
                rt.shutdown().await?;
                Err(e)
            }
        }
    })
    .await?;
    let eng = rt.built.engine();
    let cancel = CancellationToken::new();
    let (reply, stop) = rt
        .run_work(&mut sigs, &cancel, eng.invoke_bundle_api(call))
        .await;
    let unused = match created {
        Some((s, seq))
            if stop.is_none()
                && reply
                    .as_ref()
                    .map_or(true, |r| r.body["exit_code"].as_i64() != Some(0)) =>
        {
            eng.read_projection_shared(s)
                .await
                .map(|p| (p.last_seq == seq).then_some(s))
        }
        _ => Ok(None),
    };
    sigs.guard_drain(&es, stop.is_some(), rt.shutdown()).await?;
    exit_if_stopped(stop);
    if let Some(s) = unused? {
        es.delete_session(s).await?;
    }
    let reply = reply.map_err(|e| anyhow::anyhow!("{bundle} {api}: {e}"))?;
    print_api_report(bundle, api, reply.body)
}

pub(crate) fn finish_driver_report(r: &crate::tool::host_runtime::DriverReport) {
    print!("{}", r.stdout);
    eprint!("{}", r.stderr);
    let _ = std::io::stdout().flush();
    if r.exit_code != 0 {
        std::process::exit(r.exit_code);
    }
}

pub(crate) fn print_api_report(bundle: &str, api: &str, body: serde_json::Value) -> Result<()> {
    let report: crate::tool::host_runtime::DriverReport = serde_json::from_value(body)
        .with_context(|| format!("{bundle} {api} replied without stdout/stderr/exit_code"))?;
    finish_driver_report(&report);
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use hya_native_v3_wire::domain::EventSeq;

    #[tokio::test]
    async fn second_interrupt_kills_stdio_process_group() {
        assert_signal_kills_stdio_group(
            "second_interrupt_kills_stdio_process_group",
            libc::SIGINT,
            true,
            130,
        )
        .await;
    }

    #[tokio::test]
    async fn sigquit_kills_stdio_process_group() {
        for draining in [false, true] {
            assert_signal_kills_stdio_group(
                "sigquit_kills_stdio_process_group",
                libc::SIGQUIT,
                draining,
                131,
            )
            .await;
        }
    }

    async fn assert_signal_kills_stdio_group(test: &str, sig: i32, draining: bool, code: i32) {
        use std::process::Stdio;
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
        use tokio::process::Command;

        const CHILD: &str = "HYA_TEST_STDIO_DRAINING";
        const TIMEOUT: Duration = Duration::from_secs(5);
        if let Ok(mode) = std::env::var(CHILD) {
            let store = SessionStore::connect_memory().await.unwrap();
            let mut sigs = Signals::install().unwrap();
            // The descendant holds the capture pipe open until the group dies.
            let command = ["sh", "-c", "sleep 60 & echo mcp-group=$$ >&2; wait"].map(String::from);
            let _mcp =
                crate::plugin::child_io::spawn_child::<crate::plugin::mcp::client::McpError>(
                    &command, None, None, false, true,
                )
                .unwrap();
            if mode == "active" {
                panic!("unexpected stop signal: {:?}", sigs.recv().await);
            }
            assert_eq!(sigs.recv().await, StopSignal::Interrupt);
            eprintln!("draining");
            sigs.guard_drain(&store, true, std::future::pending::<()>())
                .await;
            unreachable!();
        }

        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                &format!("headless::tests::{test}"),
                "--nocapture",
            ])
            .env(CHILD, if draining { "draining" } else { "active" })
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let pid = child.id().unwrap() as libc::pid_t;
        let mut stderr = BufReader::new(child.stderr.take().unwrap());
        let pgid: libc::pid_t = tokio::time::timeout(TIMEOUT, async {
            let mut line = String::new();
            while stderr.read_line(&mut line).await.unwrap() != 0 {
                if let Some(pgid) = line.strip_prefix("mcp-group=") {
                    return pgid.trim_end().parse().unwrap();
                }
                line.clear();
            }
            panic!("MCP wrapper did not start");
        })
        .await
        .unwrap();

        let stopped = tokio::time::timeout(TIMEOUT, async {
            let mut log = String::new();
            if draining {
                // SAFETY: pid belongs to the test subprocess we just started.
                assert_eq!(unsafe { libc::kill(pid, libc::SIGINT) }, 0);
                stderr.read_line(&mut log).await.unwrap();
                assert_eq!(log.trim_end(), "draining");
            }
            // SAFETY: pid belongs to the subprocess that reported readiness.
            assert_eq!(unsafe { libc::kill(pid, sig) }, 0);
            let status = child.wait().await.unwrap();
            stderr.read_to_string(&mut log).await.unwrap();
            (status, log)
        })
        .await;
        let Ok((status, log)) = stopped else {
            // SAFETY: pgid was reported by the wrapper started for this test.
            unsafe { libc::killpg(pgid, libc::SIGKILL) };
            panic!("stdio process group survived hard exit");
        };
        assert_eq!(status.code(), Some(code), "{log}");
        if sig == libc::SIGINT {
            assert!(
                log.contains("interrupted again; exiting without finishing the drain"),
                "{log}"
            );
        }
    }

    #[test]
    fn json_printer_filters_and_deduplicates() {
        let (s, other) = (SessionId::new(), SessionId::new());
        let env = |seq, session| Envelope {
            seq: EventSeq(seq),
            ts_millis: 0,
            event: Event::SessionTitled {
                session,
                title: format!("t{seq}"),
            },
        };
        let mut p = JsonStream::new(Vec::<u8>::new(), s, None);
        assert!(!p.print(&env(0, s)).unwrap() && !p.print(&env(1, other)).unwrap());
        assert!(
            p.print(&env(3, s)).unwrap()
                && p.print(&env(1, s)).unwrap()
                && !p.print(&env(3, s)).unwrap()
        );
        assert_eq!(String::from_utf8(p.out).unwrap().lines().count(), 2);
    }
}
