//! The JavaScript VM of a session and the thread that owns it.
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    rc::Rc,
    sync::{
        Arc, Mutex, MutexGuard, PoisonError, Weak,
        mpsc::{Receiver, RecvTimeoutError, Sender, SyncSender, TryRecvError, sync_channel},
    },
    thread,
    time::{Duration, Instant},
};

use hya_domain::domain::{SessionId, ToolSchema};
use rquickjs::{
    CatchResultExt, CaughtError, Context, Error, FromJs as _, Function as JsFn, Object, Persistent,
    Promise, Runtime, Value as JsValue, context::EvalOptions,
};
use serde_json::{Value, json};
use tokio::{sync::mpsc, task::LocalSet};
use tokio_util::sync::CancellationToken;

use super::{
    check::{Checked, PFX, SFX},
    host::{
        CodeModeConfig, Deadline, Entry, JudgeTransport, Kind, Options, Req, RunLog, apply_upd,
        drive_host,
    },
};
use crate::tool::{
    NestedToolPlane, ToolNamespace, deadline::RunContext, declaration::identifier as tool_id,
};

const FILE: &str = "code-mode-script-";

fn script_file(call: usize) -> String {
    format!("{FILE}{call}.js")
}

/// The message of an error with its line in script `call`.
fn located(err: CaughtError<'_>, call: usize) -> String {
    let (msg, stack) = match err {
        CaughtError::Exception(e) => (
            e.get::<_, String>("message")
                .unwrap_or_else(|_| e.to_string()),
            e.stack(),
        ),
        CaughtError::Value(v) => {
            let o = v.as_object().filter(|_| !v.is_array());
            let m = o
                .and_then(|o| o.get::<_, String>("message").ok())
                .unwrap_or_else(|| {
                    rquickjs::Coerced::<String>::from_js(v.ctx(), v.clone())
                        .map_or_else(|_| format!("{v:?}"), |s| s.0)
                });
            (m, o.and_then(|o| o.get::<_, String>("stack").ok()))
        }
        CaughtError::Error(e) => return e.to_string(),
    };
    let stack = stack.unwrap_or_default();
    let line = |file: &str| {
        let r = stack.split_once(file)?.1.strip_prefix(':')?;
        r[..r.find(|c: char| !c.is_ascii_digit()).unwrap_or(r.len())]
            .parse::<usize>()
            .ok()
    };
    match line(&script_file(call)) {
        Some(l) => format!("{msg} (line {l})"),
        None if stack.contains(FILE) => format!("{msg} (in code from an earlier script)"),
        None => msg,
    }
}

/// A session beyond this number replaces the one idle for longest.
const MAX_SESSIONS: usize = 32;
/// A script moved to the background must not hold up the next one, nor a nested run wait for itself.
const BUSY_WAIT: Duration = Duration::from_secs(2);
/// Time for a finished script's remaining promise reactions.
const DRAIN: Duration = Duration::from_millis(200);
/// Memory above the script limit that lets the host finish a call.
const RESERVE: usize = 8 << 20;

const FRESH: &str =
    "REPL: started empty. Variables and functions from earlier calls are not available.";
const BUSY: &str = "REPL: another script of this session is running, so this one ran in an empty REPL and its variables were not kept.";
const STUCK: &str = "the script waits for a promise that can never settle: no call is running. A call is stopped when its script ends, so a promise kept from an earlier script may never settle; start the call again";

pub(super) struct Job {
    pub(super) host: tokio::runtime::Handle,
    pub(super) checked: Checked,
    pub(super) args: Value,
    pub(super) config: CodeModeConfig,
    pub(super) transport: Arc<dyn JudgeTransport>,
    pub(super) nested: NestedToolPlane,
    pub(super) run: RunContext,
    pub(super) dl: Deadline,
    pub(super) opt: Options,
    pub(super) artifact_root: std::path::PathBuf,
}

#[derive(Default)]
pub(super) struct VmRun {
    pub(super) result: Option<String>,
    pub(super) log: RunLog,
    pub(super) notes: Vec<String>,
}

impl VmRun {
    fn failed(error: String) -> Self {
        Self {
            result: Some(error),
            ..Self::default()
        }
    }
}

/// Where the bridge sends calls and output while a script runs.
struct Io {
    log: Rc<RefCell<RunLog>>,
    calls: mpsc::UnboundedSender<Req>,
}

#[derive(PartialEq)]
struct Catalog {
    schemas: Vec<ToolSchema>,
    namespaces: Vec<ToolNamespace>,
    agent: bool,
}

type Bridge = Persistent<JsFn<'static>>;

/// Fields drop in order: values of the VM go before the VM.
struct Vm {
    load: Bridge,
    begin: Bridge,
    settle: Bridge,
    end: Bridge,
    io: Rc<RefCell<Option<Io>>>,
    catalog: Option<Catalog>,
    call: usize,
    limit: usize,
    ctx: Context,
    rt: Runtime,
}

impl Vm {
    fn new(config: &CodeModeConfig) -> Result<Self, String> {
        let rt = Runtime::new().map_err(|e| e.to_string())?;
        rt.set_memory_limit(config.memory_limit_bytes);
        rt.set_max_stack_size(config.max_stack_bytes);
        let ctx = Context::full(&rt).map_err(|e| e.to_string())?;
        let io = Rc::new(RefCell::new(None::<Io>));
        let [load, begin, settle, end] = ctx.with(|ctx| {
            let (calls, output) = (Rc::clone(&io), Rc::clone(&io));
            let enqueue = move |k: String, n: String, line: usize, raw: String| {
                let kind = match k.as_str() {
                    "tool" => Kind::Tool,
                    "agent" => Kind::Agent,
                    "artifact" => Kind::Artifact,
                    _ => Kind::Classify,
                };
                let io = calls.borrow();
                let Some(io) = io.as_ref() else { return 0 };
                let mut log = io.log.borrow_mut();
                let idx = log.entries.len();
                log.entries
                    .push(Entry::new(idx + 1, line, kind, n.clone(), &raw));
                let _ = io.calls.send((idx, kind, n, raw));
                idx + 1
            };
            let emit = move |is_log: bool, v: String| {
                if let Some(io) = output.borrow().as_ref() {
                    let mut log = io.log.borrow_mut();
                    if is_log {
                        log.logs.push(v);
                    } else {
                        log.items.push(v);
                    }
                }
            };
            let install = || -> rquickjs::Result<[Bridge; 4]> {
                let bridge: Object<'_> =
                    ctx.eval::<JsFn<'_>, _>(include_str!("bridge.js"))?.call((
                        JsFn::new(ctx.clone(), enqueue)?,
                        JsFn::new(ctx.clone(), emit)?,
                    ))?;
                let get = |k: &str| {
                    bridge
                        .get::<_, JsFn<'_>>(k)
                        .map(|f| Persistent::save(&ctx, f))
                };
                Ok([get("load")?, get("begin")?, get("settle")?, get("end")?])
            };
            install().catch(&ctx).map_err(|e| located(e, 0))
        })?;
        Ok(Self {
            load,
            begin,
            settle,
            end,
            io,
            catalog: None,
            call: 0,
            limit: config.memory_limit_bytes,
            ctx,
            rt,
        })
    }

    fn load_catalog(
        &mut self,
        schemas: &[ToolSchema],
        nested: &NestedToolPlane,
    ) -> Result<(), String> {
        let next = Catalog {
            schemas: schemas.to_vec(),
            namespaces: nested.namespaces(),
            agent: nested.can_run_agent(),
        };
        if self.catalog.as_ref() == Some(&next) {
            return Ok(());
        }
        let mut seen = HashSet::new();
        let names = schemas
            .iter()
            .map(|s| {
                let n = tool_id(s.name.as_str());
                seen.insert(n.clone())
                    .then_some(n.clone())
                    .ok_or_else(|| format!("tool identifier collision: {n}"))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let tools: Vec<_> = schemas.iter().map(|s| json!({"name": s.name, "description": s.description, "input_schema": s.input_schema, "declaration": crate::tool::declaration::signature(s)})).collect();
        self.ctx.with(|ctx| {
            let call = || -> rquickjs::Result<()> {
                self.load.clone().restore(&ctx)?.call((
                    ctx.json_parse(json!(tools).to_string())?,
                    names,
                    ctx.json_parse(json!(next.namespaces).to_string())?,
                    next.agent,
                ))
            };
            call().catch(&ctx).map_err(|e| located(e, 0))
        })?;
        self.catalog = Some(next);
        Ok(())
    }

    fn run(&mut self, job: &Job, log: &Rc<RefCell<RunLog>>) -> Result<(), String> {
        let (dl, checked) = (&job.dl, &job.checked);
        if dl.hit() {
            return Err(dl.err());
        }
        let watch = dl.clone();
        self.rt
            .set_interrupt_handler(Some(Box::new(move || watch.hit())));
        self.load_catalog(&checked.schemas, &job.nested)?;
        self.call += 1;
        let local_rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| e.to_string())?;
        // The bridge bounds the calls a script can leave unfinished.
        let (fin, (req_tx, req_rx), (upd_tx, mut upd_rx)) = (
            CancellationToken::new(),
            mpsc::unbounded_channel(),
            mpsc::unbounded_channel(),
        );
        *self.io.borrow_mut() = Some(Io {
            log: Rc::clone(log),
            calls: req_tx,
        });
        // Tools start tasks that outlive the script, such as the supervisor of a background
        // command. They need the runtime of the host, not the one of this script.
        let driver = job.host.spawn(job.run.clone().scope(drive_host(
            job.config.judge.clone(),
            Arc::clone(&job.transport),
            job.nested.clone(),
            dl.clone(),
            fin.clone(),
            job.artifact_root.clone(),
            req_rx,
            upd_tx,
            job.opt.max_concurrency,
        )));
        let call = self.call;
        let options = || {
            let mut opt = EvalOptions::default();
            (opt.filename, opt.strict) = (Some(script_file(call)), false);
            opt
        };
        let res = self.ctx.with(|ctx| {
            let at = |e: CaughtError<'_>| located(e, call);
            LocalSet::new().block_on(&local_rt, async {
                let setup = || -> rquickjs::Result<JsFn<'_>> {
                    if !checked.functions.trim().is_empty() {
                        ctx.eval_with_options::<(), _>(checked.functions.as_str(), options())?;
                    }
                    self.begin.clone().restore(&ctx)?.call::<_, ()>((
                        call,
                        ctx.json_parse(job.args.to_string())?,
                        checked.declared.clone(),
                    ))?;
                    self.settle.clone().restore(&ctx)
                };
                let settle = setup().catch(&ctx).map_err(at)?;
                let (mut settled, mut overloads) = (0, Vec::new());
                let exec: Promise<'_> = ctx
                    .eval_with_options(format!("{PFX}{}{SFX}", checked.javascript), options())
                    .catch(&ctx)
                    .map_err(at)?;
                loop {
                    match exec.finish::<JsValue<'_>>() {
                        Err(Error::WouldBlock) => {}
                        done => {
                            let val = done.catch(&ctx).map_err(|e| {
                                let r = match &e {
                                    CaughtError::Exception(x) => Some(x.as_value()),
                                    CaughtError::Value(v) => Some(v),
                                    CaughtError::Error(_) => None,
                                };
                                log.borrow_mut().overloaded =
                                    r.is_some_and(|v| overloads.contains(v));
                                at(e)
                            })?;
                            if !val.is_undefined() {
                                let s = match val.as_string() {
                                    Some(s) => s.to_string(),
                                    None => ctx.json_stringify(val).and_then(|v| {
                                        v.map_or_else(
                                            || Ok("undefined".into()),
                                            |s| s.to_string(),
                                        )
                                    }),
                                };
                                let s = s.catch(&ctx).map_err(at)?;
                                log.borrow_mut().items.push(s);
                            }
                            return Ok(());
                        }
                    }
                    if dl.hit() {
                        return Err(dl.err());
                    }
                    // `finish` ran every queued job, so only a call can continue the script.
                    if settled == log.borrow().entries.len() {
                        return Err(STUCK.into());
                    }
                    let u = tokio::select! { biased; f = dl.wait() => return Err(f), u = upd_rx.recv() => u.ok_or("Code Mode host disconnected")? };
                    let Some((i, res, overloaded)) = apply_upd(log, u) else {
                        continue;
                    };
                    settled += 1;
                    let ok = res.is_ok();
                    let v = ctx
                        .json_parse(res.unwrap_or_else(|e| e).to_string())
                        .catch(&ctx)
                        .map_err(at)?;
                    let rejected = settle
                        .call::<_, JsValue<'_>>((i + 1, ok, v))
                        .catch(&ctx)
                        .map_err(at)?;
                    if overloaded {
                        overloads.push(rejected);
                    }
                }
            })
        });
        let hit = dl.hit();
        fin.cancel();
        *self.io.borrow_mut() = None;
        local_rt
            .block_on(driver)
            .map_err(|e| format!("Code Mode host: {e}"))?;
        while let Ok(u) = upd_rx.try_recv() {
            apply_upd(log, u);
        }
        if hit { Err(dl.err()) } else { res }
    }

    /// Settle what a script left behind. An error says why the VM cannot serve another call.
    fn finish(&mut self) -> Result<Option<String>, String> {
        let until = Instant::now() + DRAIN;
        self.rt.set_memory_limit(self.limit + RESERVE);
        self.rt
            .set_interrupt_handler(Some(Box::new(move || Instant::now() >= until)));
        let idle = self.ctx.with(|ctx| {
            let end = self.end.clone().restore(&ctx);
            let ended = end
                .and_then(|end| end.call::<_, ()>(()))
                .catch(&ctx)
                .is_ok();
            // Waiting for a promise that never settles runs every queued job. A job that
            // ends with an interrupt is reported as an error, so look again.
            let Ok((never, _resolve, _reject)) = Promise::new(&ctx) else {
                return false;
            };
            ended
                && std::iter::repeat_with(|| never.finish::<JsValue<'_>>().catch(&ctx).err())
                    .take_while(|_| Instant::now() < until)
                    .any(|e| matches!(e, Some(CaughtError::Error(Error::WouldBlock))))
        });
        self.rt.set_interrupt_handler(None);
        let used = || usize::try_from(self.rt.memory_usage().malloc_size).unwrap_or(0);
        let mut live = used();
        if live > self.limit / 2 {
            self.rt.run_gc();
            live = used();
        }
        self.rt.set_memory_limit(self.limit);
        let share = format!("{} of {} MiB", live >> 20, self.limit >> 20);
        if live > self.limit / 10 * 9 {
            return Err(format!("its variables used {share}"));
        }
        if !idle {
            return Err("code from this script kept running after its end".into());
        }
        Ok((live > self.limit / 5 * 3).then(|| {
            format!("REPL: variables use {share}. Set the ones you no longer need to undefined; the REPL is cleared at 90%.")
        }))
    }
}

/// Run a job in `vm`, starting it when needed. A VM that cannot serve another call is dropped.
fn execute(vm: &mut Option<Vm>, job: &Job) -> VmRun {
    if job.dl.hit() {
        return VmRun::failed(job.dl.err());
    }
    let mut notes = Vec::new();
    if vm.is_none() {
        match Vm::new(&job.config) {
            Ok(new) => *vm = Some(new),
            Err(e) => return VmRun::failed(e),
        }
        notes.push(FRESH.to_owned());
    }
    let Some(live) = vm.as_mut() else {
        return VmRun::failed("Code Mode VM unavailable".into());
    };
    let log = Rc::new(RefCell::new(RunLog::default()));
    let result = live.run(job, &log).err();
    if !job.checked.local.is_empty() {
        notes.push(format!(
            "REPL: not kept for later calls, because the name is built in: {}. Use another name.",
            job.checked.local.join(", ")
        ));
    }
    match live.finish() {
        Ok(warning) => notes.extend(warning),
        Err(why) => {
            *vm = None;
            notes.push(format!(
                "REPL: cleared, because {why}. The next call starts empty."
            ));
        }
    }
    let log = log.borrow().clone();
    VmRun { result, log, notes }
}

/// Run a job in a VM of its own.
pub(super) fn run_once(job: &Job) -> VmRun {
    let mut out = execute(&mut None, job);
    out.notes.clear();
    out
}

struct Request {
    job: Arc<Mutex<Option<Box<Job>>>>,
    reply: SyncSender<VmRun>,
    /// Marks the session as busy until the job ends.
    _busy: Arc<()>,
}

struct Slot {
    tx: Sender<Request>,
    busy: Arc<()>,
    used: Instant,
}

type Slots = Mutex<HashMap<SessionId, Slot>>;

/// Sessions with a REPL. Dropping a slot ends its thread after the running job.
#[derive(Clone, Default)]
pub(super) struct Sessions(Arc<Slots>);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Sessions {
    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        lock(&self.0).len()
    }

    pub(super) fn reset(&self, session: SessionId) {
        lock(&self.0).remove(&session);
    }

    pub(super) fn run(&self, session: SessionId, job: Job) -> VmRun {
        let idle = job.config.idle_ttl;
        let job = Arc::new(Mutex::new(Some(Box::new(job))));
        let (reply, result) = sync_channel(1);
        if let Err(e) = self.send(session, idle, &job, &reply) {
            return VmRun::failed(format!("start Code Mode REPL: {e}"));
        }
        drop(reply);
        if let Ok(out) = result.recv_timeout(BUSY_WAIT) {
            return out;
        }
        let unclaimed = lock(&job).take();
        match unclaimed {
            Some(job) => {
                let mut out = run_once(&job);
                out.notes.push(BUSY.into());
                out
            }
            None => result
                .recv()
                .unwrap_or_else(|_| VmRun::failed("Code Mode REPL stopped unexpectedly".into())),
        }
    }

    fn send(
        &self,
        session: SessionId,
        idle: Duration,
        job: &Arc<Mutex<Option<Box<Job>>>>,
        reply: &SyncSender<VmRun>,
    ) -> std::io::Result<()> {
        let mut slots = lock(&self.0);
        // A second attempt replaces a thread that died.
        for _ in 0..2 {
            if !slots.contains_key(&session) {
                if slots.len() >= MAX_SESSIONS {
                    let oldest = slots
                        .iter()
                        .filter(|(_, s)| Arc::strong_count(&s.busy) == 1)
                        .min_by_key(|(_, s)| s.used)
                        .map(|(id, _)| *id);
                    oldest.map(|id| slots.remove(&id));
                }
                let (tx, rx) = std::sync::mpsc::channel();
                let owner = Arc::downgrade(&self.0);
                thread::Builder::new()
                    .name("hya-code-mode-repl".into())
                    .stack_size(4 << 20)
                    .spawn(move || serve(&rx, session, idle, &owner))?;
                let slot = Slot {
                    tx,
                    busy: Arc::default(),
                    used: Instant::now(),
                };
                slots.insert(session, slot);
            }
            let Some(slot) = slots.get_mut(&session) else {
                continue;
            };
            slot.used = Instant::now();
            let request = Request {
                job: Arc::clone(job),
                reply: reply.clone(),
                _busy: Arc::clone(&slot.busy),
            };
            if slot.tx.send(request).is_ok() {
                return Ok(());
            }
            slots.remove(&session);
        }
        Err(std::io::Error::other("its thread ended"))
    }
}

fn serve(rx: &Receiver<Request>, session: SessionId, idle: Duration, owner: &Weak<Slots>) {
    let mut vm = None;
    loop {
        let request = match rx.recv_timeout(idle) {
            Ok(r) => r,
            Err(RecvTimeoutError::Disconnected) => return,
            Err(RecvTimeoutError::Timeout) => {
                let Some(slots) = owner.upgrade() else {
                    return;
                };
                let mut slots = lock(&slots);
                // Requests are sent under the same lock, so none can be lost here.
                match rx.try_recv() {
                    Ok(r) => r,
                    Err(TryRecvError::Disconnected) => return,
                    Err(TryRecvError::Empty) => {
                        slots.remove(&session);
                        return;
                    }
                }
            }
        };
        let job = lock(&request.job).take();
        if let Some(job) = job {
            let out = execute(&mut vm, &job);
            let Request { reply, _busy, .. } = request;
            drop((job, _busy));
            let _ = reply.send(out);
        }
    }
}
