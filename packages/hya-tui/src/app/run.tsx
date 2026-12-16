import { existsSync, readFileSync, watch as watchFs, type FSWatcher } from "node:fs"
import { basename, dirname } from "node:path"
import { createCliRenderer, type CliRenderer, type MouseEvent, type Selection } from "@opentui/core"
import { render, useRenderer, useSelectionHandler, useTerminalDimensions } from "@opentui/solid"
import { createEffect, createMemo, createRoot, on, Show } from "solid-js"
import { formatStandaloneResumeHint, startBridge, takeServerToken, type Options, type WebInfo, BackendError, connectOrStart, findRunningServer, probeHealth, resolveDaemonTarget, resolveHyaBinary, type Connection } from "../cli"
import { HyaClient } from "../client"
import { paintSelection } from "../components/Transcript"
import { CommandPane, PaneWorkspace, Picker } from "../components/Workspace"
import { copyNotice, editFile } from "../composer/input"
import { tuiConfigPath, loadPreferences, preferencesPath } from "../config/tuiConfig"
import { hyaProfileStateDir } from "../paths"
import { extensionContext } from "../extensions/context"
import { ExtensionOverlay } from "../extensions/Host"
import { extensionCacheDir, extensionCacheRoot } from "../extensions/install"
import { extensionManager } from "../extensions/manager"
import type { GrpcHyaClient } from "../grpc_client"
import { reloadArguments, reloadExitCode, requestReload, startupMark, takeExitFile, writeExitMetadata, type ExitMetadata, type ReloadReason, type ReloadState, type Supervision } from "../reload"
import { paneLeaves } from "../state/panes"
import { createAppStore, shownServer, webNotice, type BackendInfo } from "../state/store"
import { colors, setTerminalThemeMode, terminalModeFromEnv } from "../theme"
import { ActiveViewOverlay } from "../views/views"
import { AppContext, useApp } from "./context"
import { createController, createStructureController, TitleWriter, titleFromState, type Controller, type ExitMode } from "./controller"

export function App() {
  const { store, controller, server } = useApp(), size = useTerminalDimensions(), renderer = useRenderer()
  renderer.setMaxListeners(64)
  useSelectionHandler((sel: Selection) => { const text = sel.getSelectedText(); if (text) store.set("status", copyNotice(text, controller.copyText(text))) })
  extensionManager.configure({ release: () => { const c = paneLeaves(store.state.paneLayout.root).find((p) => p.kind === "composer"); if (c) store.setPaneLayout({ ...store.state.paneLayout, active: c.id }) }, close: (k) => { if (store.state.extensionOverlay === k) store.set("extensionOverlay", undefined) }, open: (k) => { if (extensionManager.replacement("project_view")?.key === k) store.set("extensionOverlay", k) }, executeCommand: (cmd, origin) => controller.hostCommand(cmd, origin), invokeBundleApi: (req) => controller.invokeBundleApi(req), readExtensionState: (bid, sid) => controller.readExtensionState(bid, sid), paneCommand: (cmd, origin) => controller.paneCommand(cmd, origin) })
  let paintTimer: ReturnType<typeof setTimeout> | undefined
  const paint = (ev: MouseEvent) => { if (ev.button !== 0) return; if (paintTimer !== undefined) clearTimeout(paintTimer); paintTimer = setTimeout(() => { paintTimer = undefined; paintSelection(renderer.root, colors.selection) }, 0) }
  createEffect(() => {
    if (!extensionManager.hasActiveExtensions()) return
    const perms = extensionManager.activePermissions()
    // Subscribe only to coarse signals relevant to active extensions, deferring context assembly into the 200ms timer.
    void size(); void store.state.ready; void store.state.selected; void store.state.running; void store.state.connected; void store.state.backendStopped
    if (perms.has("tui.sessions.read") || perms.has("tui.status.read")) { void store.state.sessions; void store.state.activeProjectId }
    if (perms.has("tui.sessions.read") || perms.has("tui.status.read") || perms.has("tui.interactions.read")) void store.state.interactions
    if (perms.has("tui.projects.read") || perms.has("tui.workspace.read")) { void store.state.projects; void store.state.projectsError; void store.state.activeProjectId }
    if (perms.has("tui.todos.read") || perms.has("tui.status.read")) void store.state.todos
    if (perms.has("workspace.git.read") || perms.has("tui.status.read")) { void store.state.vcs; void store.state.gitBranch }
    if (perms.has("tui.transcript.read") || perms.has("tui.status.read")) void store.state.mergedTranscript
    if (perms.has("tui.status.read")) { void store.state.vim; void store.state.vimMode; void store.state.vimPending; void store.state.permissionModes; void store.state.pendingMode; void store.state.liveRound; void store.state.web; void store.state.serverVersion; void store.state.serverUrl; void store.state.serverLabel; void extensionManager.surfaceVersion() }
    extensionManager.scheduleContext((activePerms) => extensionContext(store.state, size(), { server: shownServer(store.state, server), items: activePerms.has("tui.status.read") ? extensionManager.statusFields().map(({ label, value, priority }) => ({ label, text: value, priority })) : [] }, activePerms))
  })
  createEffect(() => extensionManager.setRoots(store.state.projects.find((p) => p.id === store.state.activeProjectId)?.roots ?? []))
  createEffect(() => store.set("columns", size().width))
  const sessionAgent = createMemo(() => store.state.selected ? `${store.state.selected.id}\n${store.state.selected.agent}` : "")
  createEffect(on(sessionAgent, (key) => { if (key) controller.refreshSessionCatalog() }))
  return <box width="100%" height="100%" flexDirection="row" backgroundColor={colors.bg} onMouseDrag={paint}><CommandPane /><box width="100%" height="100%" flexGrow={1}><PaneWorkspace /></box><Show when={Boolean(store.state.activeView)}><ActiveViewOverlay /></Show><Show when={Boolean(store.state.picker)}><Picker /></Show><Show when={Boolean(store.state.extensionOverlay)}><ExtensionOverlay /></Show></box>
}

export interface Launch { argv: string[]; supervision?: Supervision; exitFile?: string; reloaded?: ReloadState }
export function finalizeExitHint(args: { code: number; mode: ExitMode; meta?: ExitMetadata; exitFile?: string; options: Pick<Options, "server" | "grpc" | "db" | "remote" | "serverLabel">; env?: Record<string, string | undefined>; writeStdout?: (text: string) => void }): void {
  if (args.code !== 0 || (args.mode !== "archive" && args.mode !== "background")) return
  const meta: ExitMetadata = args.meta ?? { resumable: false, exit_mode: args.mode }
  if (args.exitFile) {
    try { writeExitMetadata(args.exitFile, meta) } catch {}
    return
  }
  if (meta.resumable && meta.session_id && !/[\x00-\x1f\x7f]/.test(meta.session_id)) {
    const hint = formatStandaloneResumeHint(args.options, meta.session_id, args.env)
    if (hint) {
      const write = args.writeStdout ?? ((s: string) => { process.stdout.write(s) })
      write(hint)
    }
  }
}
export const reloadedNotice = "TUI reloaded (hya server restart)"
export const reloadNoticeFor = (reason?: ReloadReason) => reason === "reload" ? "TUI reloaded" : reason === "update" ? "TUI reloaded (updated)" : reloadedNotice
export const promptHistoryStateDir = (env: Record<string, string | undefined> = process.env) => hyaProfileStateDir(env)
const exitSignals = { SIGINT: 130, SIGTERM: 143, SIGHUP: 129 } as const, sameUrl = (a: string, b: string) => a.replace(/\/+$/, "") === b.replace(/\/+$/, "")
type ServerReadyPayload = { url?: string; pid?: number; version?: string; startedAt?: number; db?: string; started?: boolean; error?: string }

function tryReadJsonSync<T>(p: string): T | undefined { try { const t = readFileSync(p, "utf8"); return t.trim() ? JSON.parse(t) as T : undefined } catch { return undefined } }
function waitForJsonFile<T>(filePath: string, timeoutMs: number, signal: AbortSignal): Promise<T | undefined> {
  const immediate = tryReadJsonSync<T>(filePath); if (immediate !== undefined || signal.aborted) return Promise.resolve(immediate)
  const dir = dirname(filePath), target = basename(filePath)
  return new Promise<T | undefined>((resolve) => {
    let settled = false, watcher: FSWatcher | undefined, watching = false
    const finish = (v: T | undefined) => { if (settled) return; settled = true; clearTimeout(dl); clearInterval(poll); signal.removeEventListener("abort", onAbort); try { watcher?.close() } catch {}; resolve(v) }
    const onAbort = () => finish(undefined), check = () => { const v = tryReadJsonSync<T>(filePath); if (v !== undefined) finish(v) }
    signal.addEventListener("abort", onAbort, { once: true }); const dl = setTimeout(() => finish(undefined), timeoutMs); dl.unref?.()
    try { watcher = watchFs(dir, (_, name) => { if (!name || name === target) check() }); watcher.on("error", () => {}); watching = true } catch {}
    const poll = setInterval(check, watching ? 25 : 5); poll.unref?.(); check()
  })
}
const takeVerifiedMeta = (env: Record<string, string | undefined>) => { const verified = env.HYA_SERVER_VERIFIED === "1", pid = Number(env.HYA_SERVER_PID), startedAt = Number(env.HYA_SERVER_STARTED_AT); delete env.HYA_SERVER_VERIFIED; delete env.HYA_SERVER_PID; delete env.HYA_SERVER_STARTED_AT; return { verified, ...(Number.isInteger(pid) && pid > 0 ? { pid } : {}), ...(Number.isFinite(startedAt) && startedAt > 0 ? { startedAt } : {}) } }

export async function run(options: Options, launch: Launch = { argv: [] }): Promise<void> {
  startupMark("tui_modules_loaded")
  const envToken = takeServerToken(), verifiedMeta = takeVerifiedMeta(process.env), exitFile = launch.exitFile ?? takeExitFile(process.env), watchAbort = new AbortController(), store = createAppStore(), title = new TitleWriter((s) => { process.stdout.write(s) })
  let serverToken = options.server ? envToken : undefined, renderer: CliRenderer | undefined, pendingFocusAttach: ((r: CliRenderer) => void) | undefined, controller: Controller | undefined, grpcClient: GrpcHyaClient | undefined, stopping = false
  const shutdown = async (code: number, mode: ExitMode, message?: string) => { if (stopping) return; stopping = true; watchAbort.abort(); try { if (renderer && !renderer.isDestroyed) renderer.destroy() } catch {}; title.stop(); if (message) process.stderr.write(`hya-tui: ${message}\n`); await extensionManager.stopAll().catch(() => undefined); const exitMeta = await controller?.close(mode).catch(() => undefined); grpcClient?.close(); finalizeExitHint({ code, mode, meta: exitMeta, exitFile, options, env: process.env }); process.exit(code) }
  for (const [sig, code] of Object.entries(exitSignals)) process.on(sig, () => void shutdown(code, "signal"))
  const sup = launch.supervision; if (sup) setInterval(() => { if (process.ppid !== sup.parent) void shutdown(exitSignals.SIGHUP, "signal") }, 1000).unref()
  const target = resolveDaemonTarget(options, process.env), prefsPath = preferencesPath(process.env); let db = target.db
  const connect = async () => { const c = await connectOrStart({ bin: resolveHyaBinary({ flag: options.hya, env: process.env }).path, directory: options.directory, db: db!, explicitDb: target.explicitDb }); if (c.db) db = c.db; return c }, daemonInfo = (c: Connection): BackendInfo => ({ pid: c.pid, db: c.db, startedAt: c.startedAt })
  const readyMeta = (r: ServerReadyPayload): BackendInfo => ({ ...(db ? { db } : r.db ? { db: r.db } : {}), ...(typeof r.pid === "number" ? { pid: r.pid } : {}), ...(typeof r.startedAt === "number" ? { startedAt: r.startedAt } : {}) })
  let server = options.grpc ? `grpc://${options.grpc}` : options.server, backend: BackendInfo | undefined, concurrentCold = !server && !options.grpc && Boolean(options.serverReadyFile), readyPromise: Promise<ServerReadyPayload | undefined> | undefined
  if (concurrentCold) {
    const now = tryReadJsonSync<ServerReadyPayload>(options.serverReadyFile!)
    if (now?.url) { server = now.url; backend = readyMeta(now); concurrentCold = false; startupMark("tui_backend_connected") }
    else if (now?.error) { process.stderr.write(`hya-tui: could not start the hya server: ${now.error}\n`); process.exit(1) }
    else readyPromise = waitForJsonFile<ServerReadyPayload>(options.serverReadyFile!, 60_000, watchAbort.signal)
  }
  if (!concurrentCold && !backend) {
    try {
      if (server && verifiedMeta.verified) backend = db ? { db, ...(verifiedMeta.pid !== undefined ? { pid: verifiedMeta.pid } : {}), ...(verifiedMeta.startedAt !== undefined ? { startedAt: verifiedMeta.startedAt } : {}) } : { explicit: true }
      else {
        if (server && db && !(await probeHealth(server, fetch, undefined, serverToken))) { process.stdout.write(`hya-tui: ${server} does not answer; using the hya server daemon of ${db}…\n`); server = undefined; serverToken = undefined }
        if (!server) { process.stdout.write(`hya-tui: connecting to the hya server daemon of ${db}, or starting one…\n`); const c = await connect(); server = c.url; backend = daemonInfo(c); process.stdout.write(`hya-tui: ${c.started ? "started" : "using"} the hya server daemon pid ${c.pid} at ${c.url}\n`) }
        else if (db) { const f = await findRunningServer(db, options.directory); backend = f && sameUrl(f.url, server) ? { pid: f.pid, db, startedAt: f.startedAt } : { db } }
        else backend = { explicit: true }
      }
    } catch (e) { const d = e instanceof BackendError && e.detail ? `\n--- hya server start output (last lines) ---\n${e.detail}\n` : ""; process.stderr.write(`hya-tui: could not reach or start the hya server: ${e instanceof Error ? e.message : String(e)}${d}\n`); process.exit(1) }
    startupMark("tui_backend_connected")
  } else if (!backend) backend = db ? { db } : undefined

  const loaded = loadPreferences(prefsPath), warnings: string[] = []; setTerminalThemeMode(terminalModeFromEnv(process.env))
  if (options.grpc) { const { GrpcHyaClient } = await import("../grpc_client"); grpcClient = new GrpcHyaClient(options.grpc, options.remote ? "" : options.directory) }
  const client = grpcClient ?? new HyaClient(server ?? "", options.remote ? "" : options.directory, fetch, serverToken)
  if (server) store.set("serverUrl", server); if (options.serverLabel) store.set("serverLabel", options.serverLabel); store.set("backend", backend); if (options.web) store.set("web", options.web); if (options.webTab) store.set("webTab", true)
  const structure = createStructureController({ store, path: tuiConfigPath(process.env), preferencesPath: prefsPath, onPermissionMode: (m) => controller?.modes.setPreferredMode(m), editFile: (f) => editFile(f, { env: process.env, suspend: () => renderer?.suspend(), resume: () => renderer?.resume() }) })
  const confineCandidate = options.hya ?? process.env.HYA_BIN, confineBin = confineCandidate && existsSync(confineCandidate) ? confineCandidate : undefined
  extensionManager.configure({ cacheRoot: extensionCacheRoot(process.env), sandbox: loaded.preferences.extensionSandbox ?? "best-effort", ...(confineBin ? { confineBin } : {}), notice: (t) => store.set("status", t) })
  // A bridge's loopback URL changes per connection; its label names the relay room, so it identifies the remote backend.
  const remoteBackend = () => { let h = ""; try { h = new URL(client.baseUrl).hostname } catch {}; return store.state.remote || store.state.backend?.remoteBridge === true || Boolean(store.state.serverLabel) || !["127.0.0.1", "localhost", "[::1]", "::1"].includes(h) ? store.state.serverLabel || client.baseUrl : false }, extCacheDir = () => extensionCacheDir(extensionCacheRoot(process.env), remoteBackend())
  const extScope = (sid?: string) => `${client.baseUrl}\0${client.directory}\0${sid ?? store.state.selected?.id ?? ""}\0${store.state.selected?.runtimeGeneration ?? ""}`; let loadedExtScope: string | undefined
  const extFail = (e: unknown) => { const r = e instanceof Error ? e.message : String(e); startupMark("tui_extensions_failed", e instanceof Error ? e.stack : r); extensionManager.catalogFailed(r); store.set("status", `TUI extensions unavailable: ${r}`) }
  const applyExtCatalog = async (catalog: unknown[], scopeKey: string) => { loadedExtScope = scopeKey; try { const { extensionEnabled = {}, extensionTrusted = {} } = loadPreferences(prefsPath).preferences, rejected = await extensionManager.load(catalog, { enabled: (id) => extensionEnabled[id], remote: remoteBackend(), trusted: (id) => extensionTrusted[id] }), states = extensionManager.list(); if (!rejected.length && states.every((e) => e.state === "running")) startupMark("tui_extensions_loaded", states.map((e) => e.id).join(",")); if (rejected.length) store.set("status", `TUI extensions rejected: ${rejected.join(" · ")}`) } catch (e) { extFail(e) } }
  const refreshExtensions = async (sessionId?: string) => { try { const sid = sessionId ?? store.state.selected?.id; await applyExtCatalog(store.state.remoteVisitor ? [] : await client.listTuiExtensions(extCacheDir(), sid), extScope(sid)) } catch (e) { extFail(e) } }
  const waitForServer = readyPromise ? async () => { const r = await readyPromise; if (stopping) return; if (r?.url) { server = r.url; client.setBaseUrl(r.url, serverToken); store.set("serverUrl", r.url); store.set("backend", readyMeta(r)); startupMark("tui_backend_connected"); return }; if (r?.error) { await shutdown(1, "signal", `could not start the hya server: ${r.error}`); return }; const c = await connect(); server = c.url; client.setBaseUrl(c.url, serverToken); store.set("serverUrl", c.url); store.set("backend", daemonInfo(c)); startupMark("tui_backend_connected") } : undefined
  const reloadTui = sup ? (opts?: { reason?: ReloadReason; server?: string; dropServer?: boolean }) => {
    const draft = controller?.ui.composerInput
    const pendingUrl = store.state.pendingServerUpdate?.url
    const dropServer = opts?.dropServer ?? (Boolean(db) && !opts?.server && !pendingUrl && (store.state.serverDraining || Boolean(store.state.pendingServerUpdate?.currentProcessDraining)))
    const nextServer = opts?.server ?? pendingUrl ?? client.baseUrl
    try {
      requestReload(sup.file, {
        argv: reloadArguments(launch.argv, { ...(store.state.selected ? { session: store.state.selected.id } : {}), ...(dropServer ? { dropServer: true } : { server: nextServer }) }),
        ...(draft?.text ? { draft } : {}),
        ...(opts?.reason ? { reason: opts.reason } : {}),
      })
    } catch (e) { store.set("status", `TUI reload failed: ${e instanceof Error ? e.message : String(e)} · restart hya for the new TUI`); return }
    void shutdown(reloadExitCode, "signal")
  } : undefined
  const connectSwitch = async () => { const c = await connect(); store.set("backend", daemonInfo(c)); return { url: c.url, pid: c.pid, started: c.started, generation: `${c.pid}:${c.startedAt}`, version: c.version, startedAt: c.startedAt } }
  controller = createController({
    client, store, directory: options.directory, remote: options.remote === true, quit: (mode, msg) => void shutdown(msg ? 1 : 0, mode, msg),
    startup: { continue: options.continue, ...(options.session ? { session: options.session } : {}), ...(options.resume ? { resume: options.resume } : {}) },
    connectionHint: db ? `the hya server daemon of ${db} did not answer · hya server status` : options.grpc ? `the gRPC listener ${options.grpc} did not answer · check hya server and HYA_GRPC_BIND` : options.serverLabel ? "the remote backend did not answer · check the link and that its hya server run --relay runs" : "run hya server start or drop --server",
    bridge: (link, flags, onLine, signal) => startBridge({ bin: resolveHyaBinary({ flag: options.hya, env: process.env }).path, link, flags, onLine, signal }),
    ...(db ? { home: connectSwitch, reconnect: connectSwitch, find: async () => { const cur = db; if (!cur) return undefined; const f = await findRunningServer(cur, options.directory); if (!f) return undefined; store.set("backend", { pid: f.pid, db: cur, startedAt: f.startedAt }); return { url: f.url, pid: f.pid, started: false, generation: `${f.pid}:${f.startedAt}`, version: f.version, startedAt: f.startedAt } } } : options.grpc && !options.remote ? { home: async () => { await client.request("GET", "/v2/health"); store.set("backend", { explicit: true }); return { url: `grpc://${options.grpc}`, pid: 0, started: false } } } : options.server && !options.remote ? { home: async () => { if (!(await probeHealth(options.server!))) throw new Error(`${options.server} does not answer`); store.set("backend", { explicit: true }); return { url: options.server!, pid: 0, started: false } } } : {}),
    ...(db && reloadTui ? { onRestarted: () => reloadTui({ reason: "restart" }) } : {}), preferencesPath: prefsPath, stateDir: promptHistoryStateDir(process.env), refreshExtensions, preferredPermissionMode: structure.preferredPermissionMode(),
    terminal: { copy: (t) => renderer?.copyToClipboardOSC52(t) ?? false, suspend: () => renderer?.suspend(), resume: () => renderer?.resume(), notify: (seq) => { process.stdout.write(seq) }, onFocusChange: (h) => { const onF = () => h(true), onB = () => h(false), attach = (r: CliRenderer) => { r.on("focus", onF); r.on("blur", onB) }; if (renderer) attach(renderer); else pendingFocusAttach = attach; return () => { if (pendingFocusAttach === attach) pendingFocusAttach = undefined; renderer?.off("focus", onF); renderer?.off("blur", onB) } } },
    onScopeChanged: refreshExtensions, ...(waitForServer ? { waitForServer } : {}), knownExtensions: () => client.knownExtensionDigests(extCacheDir()), loadPreloadedExtensions: (catalog) => { const sk = extScope(); loadedExtScope = sk; setTimeout(() => { if (!stopping) void applyExtCatalog(catalog, sk) }, 0) },
    ...(reloadTui ? { reloadTui } : {}), interceptSubmit: (t) => extensionManager.interceptSubmit(t), structure,
  })
  const starting = controller.start()
  renderer = await createCliRenderer({ backgroundColor: colors.bg, exitOnCtrlC: false, targetFps: 30, autoFocus: false })
  pendingFocusAttach?.(renderer); pendingFocusAttach = undefined; startupMark("tui_renderer_created")
  renderer.on("theme_mode", (m: "dark" | "light") => setTerminalThemeMode(m)); void renderer.waitForThemeMode(1000).then((m) => { if (m) setTerminalThemeMode(m) })
  renderer.setMaxListeners(64); renderer.once("destroy", () => void shutdown(0, "signal")); title.start()
  createRoot(() => createEffect(() => title.update(titleFromState(store.state, options.directory))))
  const active = controller; if (launch.reloaded?.draft) active.ui.composerInput = launch.reloaded.draft
  await render(() => <AppContext.Provider value={{ store, controller: active, get server() { return server ?? client.baseUrl }, ui: active.ui }}><App /></AppContext.Provider>, renderer)
  startupMark("tui_tree_mounted")
  if (options.webStatusFile && !options.web) void waitForJsonFile<WebInfo>(options.webStatusFile, 25_000, watchAbort.signal).then((web) => { if (stopping || !web || (typeof web.url !== "string" && typeof web.error !== "string")) return; const info: WebInfo = web.url ? { url: web.url } : { error: web.error }; store.set("web", info); const n = webNotice(info); if (n && store.state.status.startsWith("Connected to hya ")) store.set("status", n) })
  await starting; if (stopping || !store.state.ready || (!store.state.remote && !store.state.activeProjectId)) return
  startupMark("tui_controller_ready", store.state.status); if (loadedExtScope !== extScope()) void refreshExtensions()
  if (launch.reloaded) warnings.unshift(reloadNoticeFor(launch.reloaded.reason)); if (warnings.length) store.set("status", [store.state.status, ...warnings].filter(Boolean).join(" · "))
}
