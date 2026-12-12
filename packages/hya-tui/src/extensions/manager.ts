import { access, mkdir } from "node:fs/promises"
import { join } from "node:path"
import { createSignal, type Accessor, type Setter } from "solid-js"
import { errorLine } from "../state/projectCommands"
import { bundledScriptPath, enabledKey, extensionCacheDir, ExtensionFiles, HostChannel, HostTimeoutError, locateSdk, materialize, parseCatalogEntry, planSandbox, sdkCompatible, writeBundledScript, type CatalogExtension, type FsEvent, type InstalledSdk, type SandboxPolicy, type Spawn } from "./support"
import { checkBundleConfinement, commandPermission, defined, extensionApiVersion, extensionStoppedCode, isValidSessionId, JSONRPC_VERSION, nodeText, resolveBundleApiRequest, safeText, scopeContext, validateContributions, validateDecision, validateHostCommand, validateRenderNode, type BundleScopedCapability, type CommandResult, type Contributions, type ExtensionAction, type ExtensionContext, type ExtensionPermission, type HostCommand, type JsonValue, type NodeAction, type PaneContribution, type PaneHostCommand, type PanelContribution, type RenderNode, type RendererContribution, type ReplaceableSurface, type ResolvedBundleApiRequest, type SlashCommandContribution, type SurfaceRef, type ToolCallInput, type ToolCardPresentation, type TuiMethod, type TuiMethodMap } from "./wire"

export type { ToolCallInput, ResolvedBundleApiRequest }
export type ExtensionState = "starting" | "running" | "failed" | "disabled" | "blocked"
export interface ExtensionInfo { readonly id: string; readonly version: string; readonly state: ExtensionState; readonly reason?: string; readonly isolated: boolean; readonly jit: boolean; readonly permissions: readonly ExtensionPermission[]; readonly contributions?: Contributions; readonly warnings: readonly string[]; readonly log: readonly string[] }
export interface PanelEntry extends PanelContribution { readonly key: string; readonly extension: string } export interface PaneEntry extends PaneContribution { readonly key: string; readonly extension: string } export interface CommandEntry extends SlashCommandContribution { readonly key: string; readonly extension: string }
export interface SurfaceView { readonly node?: RenderNode; readonly error?: string; readonly card?: Omit<ToolCardPresentation, "body"> } export interface HookTree { readonly node: RenderNode; readonly extension: string; readonly renderer: string } export interface HookCard extends Omit<ToolCardPresentation, "body"> { readonly body?: HookTree } export interface HookTrees { readonly card?: HookCard; readonly replace?: HookTree; readonly decorators: readonly HookTree[] }
export interface CommandOrigin { readonly surface: { readonly kind: "panel" | "pane" | "renderer" | "command"; readonly id: string; readonly instance?: string }; readonly extension: string; readonly point?: { readonly x: number; readonly y: number } } /** `remote` is false for the local backend, else that backend's identity: it gets its own cache directory and enable preferences (`enabled` is asked by `enabledKey`), so its files and enables never serve another backend's catalog. A remote extension always runs in the VM, whatever `trusted` says. */
export interface LoadOptions { readonly enabled: (key: string) => boolean | undefined; readonly remote: false | string; readonly trusted: (id: string) => boolean | undefined }
export interface ManagerOptions { readonly cacheRoot: string; readonly sdk?: InstalledSdk; readonly sandbox?: SandboxPolicy; readonly bun?: string; readonly confineBin?: string; readonly spawn?: Spawn; readonly timeoutMs?: number; readonly vmDeadlineMs?: number; readonly maxCachedSurfaces?: number; readonly contextIntervalMs?: number; readonly restartBudget?: number; readonly restartWindowMs?: number; readonly restartDelayMs?: number; readonly notice?: (text: string) => void; readonly release?: () => void; readonly close?: (panelKey: string) => void; readonly open?: (panelKey: string) => void; readonly executeCommand?: (command: HostCommand, origin: CommandOrigin) => Promise<JsonValue | undefined> | JsonValue | undefined; readonly invokeBundleApi?: (request: ResolvedBundleApiRequest, origin: { readonly extension: string }) => Promise<JsonValue | undefined> | JsonValue | undefined; readonly readExtensionState?: (bundleId: string, sessionId?: string) => Promise<JsonValue | undefined> | JsonValue | undefined; readonly paneCommand?: (command: PaneHostCommand, origin: CommandOrigin) => Promise<JsonValue | undefined> | JsonValue | undefined; readonly authorizeBundleAccess?: (caller: string, target: string, capability: BundleScopedCapability) => boolean; readonly authorizedBundles?: (caller: string) => readonly string[] }
interface Running { readonly catalog: CatalogExtension; state: ExtensionState; reason?: string; isolated: boolean; jit: boolean; warnings: string[]; log: string[]; contributions?: Contributions; starts: number[]; generation: number; toolGeneration: number; watchGenerations: Record<string, number>; sentWatched: Record<string, string | undefined>; surfaces: Map<string, { readonly key: string; readonly view: SurfaceView }>; toolSurfaces: Map<string, { readonly key: string; readonly view: SurfaceView }>; latestKeys: Map<string, string>; inflight: Set<string>; timers: Timer[]; restartTimer?: Timer; ready: Promise<void>; sentContext?: string }

const emptyCtx: ExtensionContext = { terminal: { columns: 0, rows: 0 } }, basicBundle = "hya/basic-tui-components", splitKey = (k: string): [string, string] => { const i = k.lastIndexOf("#"); return i < 0 ? [k, ""] : [k.slice(0, i), k.slice(i + 1)] }, sig = (): [Accessor<number>, () => void] => { const [r, w]: [Accessor<number>, Setter<number>] = createSignal(0); return [r, () => w((v) => v + 1)] }
const lruGet = <K, V>(m: Map<K, V>, k: K) => { const v = m.get(k); if (v !== undefined) { m.delete(k); m.set(k, v) } return v }, lruSet = <K, V>(m: Map<K, V>, k: K, v: V, cap: number, onEvict?: (e: K) => void) => { if (m.has(k)) m.delete(k); else while (m.size >= cap) { const o = m.keys().next().value; if (o === undefined) break; m.delete(o); onEvict?.(o) } m.set(k, v) }
function deepEqual(a: unknown, b: unknown): boolean {
  if (Object.is(a, b)) return true
  if (typeof a !== "object" || typeof b !== "object" || a === null || b === null) return false
  if (Array.isArray(a)) {
    if (!Array.isArray(b) || a.length !== b.length) return false
    for (let i = 0; i < a.length; i++) if (!deepEqual(a[i], b[i])) return false
    return true
  }
  if (Array.isArray(b)) return false
  const ra = a as Record<string, unknown>, rb = b as Record<string, unknown>, ka = Object.keys(ra), kb = Object.keys(rb)
  if (ka.length !== kb.length) return false
  for (let i = 0; i < ka.length; i++) { const k = ka[i]!; if (!Object.hasOwn(rb, k) || !deepEqual(ra[k], rb[k])) return false }
  return true
}

export class ExtensionManager {
  private remote: false | string = false
  private paneSettings: Readonly<Record<string, { enabled?: boolean }>> = {}; private options: ManagerOptions; private readonly running = new Map<string, Running>(); private context: ExtensionContext = emptyCtx; private contextBuilder?: (perms: ReadonlySet<ExtensionPermission>) => ExtensionContext; private contextTimer?: Timer; private host?: HostChannel; private hostStart?: Promise<HostChannel>; private hostIsolated = false; private hostWarning?: string; private requestId = 0; private loadSeq = 0; private lifecycle: Promise<void> = Promise.resolve(); private loaded = false; private catalogError?: string; private settledWaiters: (() => void)[] = []
  private readonly files = new ExtensionFiles((ext, w, evs) => void this.fsEvent(ext, w, evs)); private readonly formatCache = new Map<string, string>(); private readonly formatInflight = new Set<string>(); private readonly keyQueues = new Map<string, Promise<void>>(); private readonly toolSlots = new Map<string, { read: Accessor<number>; bump: () => void; refs: number }>()
  readonly listVersion: Accessor<number>; private readonly bumpList: () => void; readonly surfaceVersion: Accessor<number>; private readonly bumpSurfaces: () => void; readonly hookVersion: Accessor<number>; private readonly bumpHooks: () => void; readonly toolRegistryVersion: Accessor<number>; private readonly bumpToolRegistry: () => void; readonly formatVersion: Accessor<number>; private readonly bumpFormat: () => void

  constructor(options: ManagerOptions) {
    this.options = options; const [lv, bl] = sig(); this.listVersion = lv; this.bumpList = () => { bl(); if (this.settledWaiters.length && this.isSettled()) for (const r of this.settledWaiters.splice(0)) r() }
    ;[this.surfaceVersion, this.bumpSurfaces] = sig(); [this.hookVersion, this.bumpHooks] = sig(); [this.toolRegistryVersion, this.bumpToolRegistry] = sig(); [this.formatVersion, this.bumpFormat] = sig()
  }
  private runLifecycle<T>(work: () => Promise<T>): Promise<T> { const next = this.lifecycle.then(work, work); this.lifecycle = next.then(() => undefined, () => undefined); return next }
  private maxCached = () => Math.max(1, this.options.maxCachedSurfaces ?? 500); private isSettled = () => this.loaded && this.running.get(basicBundle)?.state !== "starting"
  private ensureSlot(id: string) { let s = this.toolSlots.get(id); if (!s) { const cap = this.maxCached() * 2; if (this.toolSlots.size >= cap) for (const [k, c] of this.toolSlots) { if (!c.refs) this.toolSlots.delete(k); if (this.toolSlots.size < cap) break } const [read, bump] = sig(); s = { read, bump, refs: 0 }; this.toolSlots.set(id, s) } return s }
  retainToolSlot(id: string) { this.ensureSlot(id).refs += 1 }; releaseToolSlot(id: string) { const s = this.toolSlots.get(id); if (s && (s.refs = Math.max(0, s.refs - 1)) === 0) this.toolSlots.delete(id) }
  settled() { if (this.isSettled()) return Promise.resolve(); const { promise, resolve } = Promise.withResolvers<void>(); this.settledWaiters.push(resolve); return promise }
  bare() { this.listVersion(); return this.loaded && !this.running.size }; hasSurface(s: ReplaceableSurface) { this.listVersion(); return !this.loaded || Boolean(this.replacement(s)) || this.running.get(basicBundle)?.state === "starting" }
  hasActiveExtensions(): boolean { this.listVersion(); for (const e of this.running.values()) if (e.state === "running" || e.state === "starting") return true; return false }
  activePermissions(): ReadonlySet<ExtensionPermission> { const out = new Set<ExtensionPermission>(); for (const e of this.running.values()) if (e.state === "running" || e.state === "starting") for (const p of e.catalog.permissions) out.add(p); return out }
  hasToolRenderer(tool: string): boolean {
    this.toolRegistryVersion()
    for (const e of this.running.values()) if (e.state === "running" && e.contributions) {
      for (const r of e.contributions.renderers) if (r.target === "tool_call" && (!r.tools || r.tools.includes(tool))) return true
    }
    return false
  }
  visiblePaneOptions() { this.listVersion(); return { hasSurface: (k: "projects" | "sessions" | "todos" | "context" | "jobs") => this.hasSurface(k), hasExtensionPanel: (key: string) => { if (!this.paneEnabled(key)) return false; if (!this.loaded) return true; if (!this.running.size) return false; const [ext, id] = splitKey(key), e = this.running.get(ext); return Boolean(e && (e.state === "starting" || (e.state === "running" && (e.contributions?.panels.some((p) => p.id === id) || e.contributions?.panes.some((p) => p.id === id))))) } } }
  setPaneSettings(s: Readonly<Record<string, { enabled?: boolean }>>) { this.paneSettings = s; this.bumpList() }; paneEnabled = (k: string) => this.paneSettings[k]?.enabled !== false; configure(o: Partial<ManagerOptions>) { this.options = { ...this.options, ...o } }
  sdkVersion = () => this.options.sdk?.version; sandboxPolicy = (): SandboxPolicy => this.options.sandbox ?? "best-effort"; catalogStatus() { this.listVersion(); return defined({ loaded: this.loaded, error: this.catalogError }) }
  list(): ExtensionInfo[] { this.listVersion(); return [...this.running.values()].map((e) => defined({ id: e.catalog.bundleId, version: e.catalog.bundleVersion, state: e.state, reason: e.reason, isolated: e.isolated, jit: e.jit, permissions: e.catalog.permissions, contributions: e.contributions, warnings: e.warnings, log: e.log })) }

  load(entries: readonly unknown[], opts: LoadOptions): Promise<string[]> {
    const seq = ++this.loadSeq
    return this.runLifecycle(async () => {
      const rejected: string[] = [], wanted = new Map<string, CatalogExtension>()
      for (const raw of entries) { const p = parseCatalogEntry(raw); if (typeof p === "string") rejected.push(p); else wanted.set(p.bundleId, p) }
      if (seq !== this.loadSeq) return rejected
      for (const [id, e] of this.running) { const next = wanted.get(id); if (next && next.preparedDigest === e.catalog.preparedDigest && this.allowed(id, opts) === (e.state !== "disabled" && e.state !== "blocked") && (!opts.remote && (opts.trusted(next.bundleId) ?? next.firstParty)) === e.jit && opts.remote === this.remote) { wanted.delete(id); continue } this.running.delete(id); await this.shutdown(e) }
      if (this.remote !== opts.remote) await this.stopHost()
      this.remote = opts.remote
      if (seq !== this.loadSeq) return rejected
      const starts: Promise<void>[] = []
      for (const catalog of [...wanted.values()].sort((a, b) => a.bundleId.localeCompare(b.bundleId))) {
        const e: Running = { catalog, state: "starting", isolated: false, jit: !opts.remote && (opts.trusted(catalog.bundleId) ?? catalog.firstParty), warnings: [], log: [], starts: [], generation: 0, toolGeneration: 0, watchGenerations: {}, sentWatched: {}, surfaces: new Map(), toolSurfaces: new Map(), latestKeys: new Map(), inflight: new Set(), timers: [], ready: Promise.resolve() }
        this.running.set(catalog.bundleId, e)
        if (!this.allowed(catalog.bundleId, opts)) { e.state = opts.remote && opts.enabled(enabledKey(catalog.bundleId, opts.remote)) === undefined ? "blocked" : "disabled"; e.reason = e.state === "blocked" ? `from a remote backend: run /extensions enable ${catalog.bundleId} to trust it` : "disabled by preference" } else starts.push(this.start(e))
      }
      const sorted = [...this.running.entries()].sort(([a], [b]) => a.localeCompare(b)); this.running.clear(); for (const [k, v] of sorted) this.running.set(k, v)
      this.loaded = true; this.catalogError = undefined; this.bumpAll(); await Promise.all(starts)
      if (seq === this.loadSeq && ![...this.running.values()].some((e) => e.state === "running" || e.state === "starting")) await this.stopHost()
      return rejected
    })
  }
  async prewarm() { if (this.options.sdk) await this.ensureHost(this.options.sdk).catch(() => undefined) }
  private flushScheduledContext() {
    this.contextTimer = undefined
    if (!this.running.size) return
    if (this.contextBuilder) this.context = this.contextBuilder(this.activePermissions())
    const s = new Map<string, { context: ExtensionContext; json: string }>()
    for (const e of this.running.values()) void this.pushContext(e, s)
  }
  setContext(ctx: ExtensionContext) { this.contextBuilder = undefined; this.context = ctx; if (!this.running.size) return; if (!this.contextTimer) this.contextTimer = setTimeout(() => this.flushScheduledContext(), this.options.contextIntervalMs ?? 200) }
  scheduleContext(build: (perms: ReadonlySet<ExtensionPermission>) => ExtensionContext) { this.contextBuilder = build; if (!this.running.size) return; if (!this.contextTimer) this.contextTimer = setTimeout(() => this.flushScheduledContext(), this.options.contextIntervalMs ?? 200) }
  setRoots(roots: readonly string[]) { this.files.setRoots(roots) }
  private async stopAllLocked() { this.loadSeq += 1; clearTimeout(this.contextTimer); this.contextTimer = undefined; const all = [...this.running.values()]; this.running.clear(); this.toolSlots.clear(); this.bumpAll(); await Promise.all(all.map((e) => this.shutdown(e))); await this.stopHost() }
  stopAll() { return this.runLifecycle(() => this.stopAllLocked()) }
  reset() { return this.runLifecycle(async () => { await this.stopAllLocked(); this.loaded = false; this.catalogError = undefined; this.paneSettings = {}; this.settledWaiters = []; this.context = emptyCtx; this.contextBuilder = undefined; this.formatCache.clear(); this.formatInflight.clear(); this.bumpAll() }) }
  private async reloadLocked(id: string) { const e = this.running.get(id); if (!e) throw new Error(`No extension ${id}`); await this.shutdown(e); if (this.running.get(id) !== e) return; e.starts = []; await this.start(e) }
  reload(id: string) { return this.runLifecycle(() => this.reloadLocked(id)) }
  refreshSdkIfChanged(discover: () => InstalledSdk | undefined = locateSdk): Promise<boolean> {
    return this.runLifecycle(async () => {
      const next = discover()
      if (!next) return false
      const prev = this.options.sdk
      if (prev && prev.dir === next.dir && prev.cacheTag === next.cacheTag && prev.version === next.version) return false
      this.options = { ...this.options, sdk: next }
      const toRestart = [...this.running.values()].filter((e) => e.state === "running" || e.state === "starting" || e.state === "failed")
      for (const e of toRestart) this.clearEntry(e)
      await this.stopHost()
      await Promise.all(toRestart.map(async (e) => { if (this.running.get(e.catalog.bundleId) !== e) return; e.starts = []; await this.start(e) }))
      return true
    })
  }
  setEnabled(id: string, enabled: boolean) { return this.runLifecycle(async () => { const e = this.running.get(id); if (!e) throw new Error(`No extension ${id}`); if (!enabled) { await this.shutdown(e); e.state = "disabled"; e.reason = "disabled by preference"; this.bumpAll() } else if (e.state === "disabled" || e.state === "blocked" || e.state === "failed") { e.starts = []; await this.start(e) } }) }
  setTrusted(id: string, trusted: boolean) { return this.runLifecycle(async () => { const e = this.running.get(id); if (!e) throw new Error(`No extension ${id}`); if (this.remote) throw new Error(`${id} comes from a remote backend: remote extensions always run in the VM`); if (e.jit !== trusted) { e.jit = trusted; this.bumpList(); if (e.state === "running" || e.state === "starting" || e.state === "failed") await this.reloadLocked(id) } }) }

  private collect<T extends { readonly id?: string; readonly name?: string }>(pick: (c: Contributions) => readonly T[], filterPane = false) { this.listVersion(); const out: (T & { key: string; extension: string })[] = []; for (const e of this.running.values()) if (e.state === "running" && e.contributions) for (const item of pick(e.contributions)) { const key = `${e.catalog.bundleId}#${item.id ?? item.name}`; if (!filterPane || this.paneEnabled(key)) out.push({ ...item, key, extension: e.catalog.bundleId }) } return out }
  panels = (): PanelEntry[] => this.collect((c) => c.panels, true); panes = (): PaneEntry[] => this.collect((c) => c.panes, true); commands = (): CommandEntry[] => this.collect((c) => c.commands).sort((a, b) => a.name.localeCompare(b.name) || a.extension.localeCompare(b.extension))
  replacement = (kind: ReplaceableSurface): PanelEntry | undefined => this.panels().filter((p) => p.replaces === kind).sort((a, b) => (this.running.get(a.extension)?.catalog.firstParty ? 1 : 0) - (this.running.get(b.extension)?.catalog.firstParty ? 1 : 0) || a.extension.localeCompare(b.extension))[0]
  placeholder(surface: ReplaceableSurface) { this.listVersion(); const e = this.running.get(basicBundle); if (!this.loaded || e?.state === "starting") return undefined; const pane = surface === "context_line" ? "Context" : surface === "project_view" ? "Projects" : surface[0]!.toUpperCase() + surface.slice(1); return `${pane} needs ${basicBundle} (${!e ? this.catalogError ?? "not installed" : e.state === "running" ? `it has no ${surface} panel` : `${e.state}${e.reason ? `: ${e.reason}` : ""}`})` }
  catalogFailed(reason: string) { this.loaded = true; this.catalogError = `extension catalog unavailable: ${reason}`; this.bumpList() }

  private cachedSurface(kind: "panel" | "pane", key: string, w: number, h: number, opts?: { readonly instance?: string; readonly input?: JsonValue }): SurfaceView {
    this.surfaceVersion(); const [ext, id] = splitKey(key), e = this.running.get(ext), list = kind === "panel" ? e?.contributions?.panels : e?.contributions?.panes
    if (!e || e.state !== "running" || !list?.some((x) => x.id === id)) return { error: `Extension ${kind} ${key} is not available` }
    const inst = opts?.instance, hash = opts?.input === undefined ? "" : `:${Bun.hash(JSON.stringify(opts.input))}`, cacheKey = `${e.generation}:${w}x${h}${hash}`, slot = `${kind}:${id}${inst ? `@${inst}` : ""}`, cached = e.surfaces.get(slot)
    if (cached?.key !== cacheKey && !e.inflight.has(slot)) { e.inflight.add(slot); void this.renderSurface(e, defined({ kind, id, instance: inst }), w, h, opts?.input, "forbid").then((view) => { e.inflight.delete(slot); const prev = e.surfaces.get(slot)?.view, same = prev !== undefined && deepEqual(prev, view); e.surfaces.set(slot, { key: cacheKey, view: same ? prev : view }); if (!same || cacheKey !== `${e.generation}:${w}x${h}${hash}`) this.bumpSurfaces() }) }
    return cached?.view ?? {}
  }
  panelView = (key: string, w: number, h: number) => this.cachedSurface("panel", key, w, h); paneView = (key: string, w: number, h: number, opts?: { readonly instance?: string; readonly input?: JsonValue }) => this.cachedSurface("pane", key, w, h, opts)
  async runSlashCommand(ext: string, name: string, args: string, raw = args ? `/${name} ${args}` : `/${name}`) { const e = this.running.get(ext); if (!e || e.state !== "running" || !e.catalog.permissions.includes("tui.action") || !e.contributions?.commands.some((c) => c.name === name)) return false; const res = await this.call(e, "tui/command", { name, args, raw }); await this.handled(e, "tui/command", res, { surface: { kind: "command", id: name }, extension: ext }); return res !== undefined }
  statusFields() {
    this.surfaceVersion(); const out: { label: string; value: string; priority: number }[] = []
    for (const e of this.running.values()) if (e.state === "running") for (const item of e.contributions?.statusItems ?? []) {
      const slot = `status:${item.id}`, cacheKey = String(e.generation), cached = e.surfaces.get(slot)
      if (cached?.key !== cacheKey && !e.inflight.has(slot)) { e.inflight.add(slot); void this.renderSurface(e, { kind: "status", id: item.id }, 0, 0, undefined, "forbid").then((view) => { e.inflight.delete(slot); e.surfaces.set(slot, { key: cacheKey, view }); this.bumpSurfaces() }) }
      const text = cached?.view.node ? nodeText(cached.view.node).replace(/\s+/g, " ").trim().slice(0, 80) : ""; if (text) out.push({ label: item.label, value: text, priority: item.priority })
    }
    return out
  }
  toolCall(input: ToolCallInput, resultJson?: string) { this.toolRegistryVersion(); this.ensureSlot(input.id).read(); return this.hookTrees("tool_call", 0, input, resultJson) }
  composer(width: number) { this.hookVersion(); return this.hookTrees("composer", width) }
  format(value: unknown, base: string): string {
    if (!this.running.size || base.length > 64 * 1024) return base
    let any = false
    for (const e of this.running.values()) if (e.state === "running" && e.contributions?.formatters.length) { any = true; break }
    if (!any) return base
    this.formatVersion(); const fmts = this.ordered((c) => c.formatters); if (!fmts.length) return base
    const key = `${fmts.map(({ entry }) => `${entry.catalog.bundleId}@${entry.generation}`).join(",")}:${Bun.hash(JSON.stringify(value) ?? "")}`, cached = lruGet(this.formatCache, key); if (cached !== undefined) return cached
    if (!this.formatInflight.has(key)) { this.formatInflight.add(key); void (async () => { let text = base; for (const { entry, item } of fmts) { const r = await this.call(entry, "tui/format", { formatter: item.id, input: { value: (value ?? null) as JsonValue, text }, width: this.context.terminal.columns }), next = r && r.text !== null ? safeText(r.text) : undefined; if (next !== undefined) text = next } this.formatInflight.delete(key); lruSet(this.formatCache, key, text, this.maxCached()); this.bumpFormat() })() }
    return base
  }
  async interceptSubmit(text: string): Promise<{ text: string } | { blocked: string }> { let cur = text; for (const { entry, item } of this.ordered((c) => c.interceptors).reverse()) { const d = validateDecision(await this.call(entry, "tui/intercept", { interceptor: item.id, input: { text: cur } })); if (d.decision === "block") return { blocked: `${entry.catalog.bundleId}: ${d.message}` }; if (d.decision === "replace") cur = d.text } return { text: cur } }
  async action(ext: string, surface: { kind: "panel" | "pane" | "renderer"; id: string; instance?: string }, action: NodeAction | ExtensionAction, point?: { x: number; y: number }) { const e = this.running.get(ext); if (!e || e.state !== "running" || !e.catalog.permissions.includes("tui.action")) return; await this.handled(e, "tui/action", await this.call(e, "tui/action", { surface, action: { ...action, data: action.data ?? null, button: "button" in action ? action.button : "left" } }), defined({ surface, extension: ext, point })) }
  key = (panelKey: string, p: { readonly name: string; readonly sequence: string; readonly ctrl: boolean; readonly shift: boolean; readonly meta: boolean }) => this.surfaceKey("panel", panelKey, p); paneKey = (paneKey: string, p: { readonly name: string; readonly sequence: string; readonly ctrl: boolean; readonly shift: boolean; readonly meta: boolean }, instance?: string) => this.surfaceKey("pane", paneKey, p, instance)
  private surfaceKey(kind: "panel" | "pane", keyId: string, p: { readonly name: string; readonly sequence: string; readonly ctrl: boolean; readonly shift: boolean; readonly meta: boolean }, inst?: string) { const [ext, id] = splitKey(keyId), qk = `${kind}:${keyId}${inst ? `@${inst}` : ""}`, next = (this.keyQueues.get(qk) ?? Promise.resolve()).then(async () => { const e = this.running.get(ext); if (!e || e.state !== "running" || !e.catalog.permissions.includes("tui.keys")) return; const surface = defined({ kind, id, instance: inst }); await this.handled(e, "tui/key", await this.call(e, "tui/key", { surface, key: { name: p.name, sequence: p.sequence, ctrl: p.ctrl, shift: p.shift, meta: p.meta } }), { surface, extension: ext }) }).finally(() => { if (this.keyQueues.get(qk) === next) this.keyQueues.delete(qk) }); this.keyQueues.set(qk, next); return next }
  release = () => this.options.release?.(); close = (panelKey: string) => this.options.close?.(panelKey)

  private async handled(e: Running, method: string, value: unknown, origin: CommandOrigin) {
    if (typeof value !== "object" || !value) return
    const notice = "notice" in value ? safeText(value.notice) : undefined; if (notice) this.options.notice?.(notice.slice(0, 200))
    if ("invalidate" in value && value.invalidate === true) this.invalidate(e, origin.surface.kind === "renderer")
    for (const raw of "commands" in value && Array.isArray(value.commands) ? value.commands : []) { const cmd = validateHostCommand(raw); if (typeof cmd === "string") { this.warn(e, `${method}: ${cmd}`); continue } const perm = commandPermission(cmd); if (perm && !e.catalog.permissions.includes(perm)) { this.warn(e, `${method}: command ${cmd.command} ignored: missing permission`); continue } await this.runCommand(e, cmd, origin) }
  }
  private async runCommand(e: Running, cmd: HostCommand, origin: CommandOrigin) {
    const key = `${origin.extension}#${origin.surface.id}`; if (cmd.command === "ui.release") return this.options.release?.(); if (cmd.command === "ui.open") return this.options.open?.(key); if (cmd.command === "ui.close") return this.options.close?.(key)
    let result: CommandResult | undefined
    try {
      let value: JsonValue | undefined
      if (cmd.command === "bundle.api") { const res = resolveBundleApiRequest(e.catalog.bundleId, cmd as unknown as Record<string, unknown>, (t) => this.isAuth(e.catalog.bundleId, t, "bundle_api")); if (typeof res === "string") { this.warn(e, `bundle.api: ${res}`); if (cmd.token) result = { token: cmd.token, ok: false, error: res }; else return } else value = this.options.invokeBundleApi ? await this.options.invokeBundleApi(res, { extension: e.catalog.bundleId }) : await this.options.executeCommand?.({ ...cmd, bundleId: res.bundleId, path: res.path }, origin) }
      else value = cmd.command.startsWith("pane.") && this.options.paneCommand ? await this.options.paneCommand(cmd as PaneHostCommand, origin) : await this.options.executeCommand?.(cmd, origin)
      if (!result && "token" in cmd && cmd.token) result = defined({ token: cmd.token, ok: true, value })
    } catch (err) { const msg = errorLine(err); if ("token" in cmd && cmd.token) result = { token: cmd.token, ok: false, error: msg }; else this.options.notice?.(msg) }
    if (result && e.state === "running") { if (this.contextBuilder) this.context = this.contextBuilder(this.activePermissions()); await this.pushContext(e, new Map()); await this.handled(e, "tui/command_result", await this.call(e, "tui/command_result", { surface: origin.surface, result }), origin) }
  }
  /** The preference key that enables `id` from the loaded backend. */
  enabledKey = (id: string) => enabledKey(id, this.remote)
  private allowed = (id: string, o: LoadOptions) => { const p = o.enabled(enabledKey(id, o.remote)); return o.remote ? this.running.get(id)?.catalog.firstParty === true || p === true : p !== false }
  private bumpAll = () => { this.bumpList(); this.bumpSurfaces(); this.bumpHooks(); this.bumpToolRegistry(); this.bumpFormat() }
  private invalidate(e: Running, includeTools = false) { e.generation += 1; const c = e.contributions; if (c?.panels.length || c?.panes.length || c?.statusItems.length) this.bumpSurfaces(); if (c?.renderers.some((r) => r.target === "composer")) this.bumpHooks(); if (includeTools && c?.renderers.some((r) => r.target === "tool_call")) { e.toolGeneration += 1; this.bumpToolRegistry() } if (c?.formatters.length) this.bumpFormat() }
  private ordered<T extends { readonly priority: number }>(pick: (c: Contributions) => readonly T[]) { const out: { entry: Running; item: T }[] = []; for (const entry of this.running.values()) if (entry.state === "running" && entry.contributions) for (const item of pick(entry.contributions)) out.push({ entry, item }); return out.sort((a, b) => a.item.priority - b.item.priority || a.entry.catalog.bundleId.localeCompare(b.entry.catalog.bundleId)) }
  private hookTrees(target: RendererContribution["target"], width: number, input?: ToolCallInput, resultJson?: string): HookTrees {
    const rs = this.ordered((c) => c.renderers.filter((r) => r.target === target && (!r.tools || (input && r.tools.includes(input.tool))))); if (!rs.length) return { decorators: [] }
    const isTool = target === "tool_call" && input !== undefined, hash = isTool ? `w${width}:${Bun.hash(JSON.stringify([input, resultJson]))}` : `w${width}`, decorators: HookTree[] = []; let replace: HookTree | undefined, card: HookCard | undefined
    for (const { entry: e, item } of rs) {
      const slot = isTool ? `renderer:${item.id}:${input.id}` : `renderer:${item.id}`, cacheKey = `${isTool ? `${e.toolGeneration}:${item.watch?.map((f) => e.watchGenerations[f] ?? 0).join(",") ?? ""}` : e.generation}:${hash}`, cache = isTool ? e.toolSurfaces : e.surfaces, cached = isTool ? lruGet(cache, slot) : cache.get(slot); e.latestKeys.set(slot, cacheKey)
      if (cached?.key !== cacheKey && !e.inflight.has(slot)) {
        e.inflight.add(slot); let output: JsonValue | undefined; if (item.tools && resultJson !== undefined && e.catalog.permissions.includes("tui.transcript.read")) { try { output = JSON.parse(resultJson) } catch { output = resultJson } }
        const scoped = input && !e.catalog.permissions.includes("tui.transcript.read") ? { id: input.id, tool: input.tool, status: input.status, summary: item.tools ? "" : input.summary } : input && item.tools ? { ...input, ...(output === undefined ? { output: undefined } : { output }) } : input
        void this.renderSurface(e, { kind: "renderer", id: item.id }, width, 0, scoped as JsonValue | undefined, item.mode === "decorate" ? "require" : "forbid").then((ren) => {
          e.inflight.delete(slot); if (e.state !== "running") return
          const okShape = target !== "composer" || !ren.node || (ren.node.kind === "column" && ren.node.children.some((c) => c.kind === "slot")), view = okShape ? ren : { error: `${e.catalog.bundleId}: a composer decoration must be a column with { kind: "slot" } as a direct child` }; if (view.error) this.warn(e, view.error)
          const prev = cache.get(slot)?.view, same = prev !== undefined && deepEqual(prev, view), stored = same ? prev : view
          if (isTool) { lruSet(cache, slot, { key: cacheKey, view: stored }, this.maxCached(), (ev) => e.latestKeys.delete(ev)); if (!same || e.latestKeys.get(slot) !== cacheKey) this.toolSlots.get(input.id)?.bump() } else { cache.set(slot, { key: cacheKey, view: stored }); if (!same || e.latestKeys.get(slot) !== cacheKey) this.bumpHooks() }
        })
      }
      const view = cached?.view, tree = view?.node && { node: view.node, extension: e.catalog.bundleId, renderer: item.id }
      if (item.tools && view?.card) { card = { ...view.card, ...(tree ? { body: tree } : {}) }; replace = undefined } else if (tree && !item.tools) { if (item.mode === "replace") { replace = tree; card = undefined } else decorators.push(tree) }
    }
    return defined({ replace, card, decorators })
  }
  private async renderSurface(e: Running, surface: SurfaceRef, width: number, height: number, input: JsonValue | undefined, slot: "forbid" | "require"): Promise<SurfaceView> {
    const res = await this.call(e, "tui/render", defined({ surface, width, height, now: Date.now(), input })); if (!res) return {}
    const sum = safeText(res.card?.summary), chip = safeText(res.card?.statusChip), card = sum === undefined ? {} : { card: defined({ summary: sum.replace(/\s+/g, " ").slice(0, 512), expandedByDefault: res.card?.expandedByDefault === true ? true : undefined, statusChip: chip ? chip.replace(/\s+/g, " ").slice(0, 64) : undefined }) }
    if (res.root === null || res.root === undefined) return card
    const node = validateRenderNode(res.root, { slot, actions: e.catalog.permissions.includes("tui.action"), transcriptEmbed: e.catalog.permissions.includes("tui.transcript.embed") })
    return typeof node === "string" ? { error: `${e.catalog.bundleId}: ${node}` } : { node, ...card }
  }
  private async call<M extends TuiMethod>(e: Running, method: M, params: TuiMethodMap[M]["params"]): Promise<TuiMethodMap[M]["result"] | undefined> {
    if (!this.host || e.state !== "running") return undefined
    try { return await this.extReq(this.host, e.catalog.bundleId, method, params) } catch (err) { if (err instanceof HostTimeoutError) { if (e.state === "running") { this.fail(e, err.message); void this.host?.request("host/unload", { ext: e.catalog.bundleId }).catch(() => undefined); this.restartLater(e) } } else this.warn(e, `${method}: ${err instanceof Error ? err.message : String(err)}`); return undefined }
  }
  private async extReq<M extends TuiMethod>(host: HostChannel, ext: string, method: M, params: TuiMethodMap[M]["params"]): Promise<TuiMethodMap[M]["result"]> {
    const ans = await host.request<{ response?: { result?: unknown; error?: { code?: unknown; message?: unknown } } }>("ext/call", { ext, request: { jsonrpc: JSONRPC_VERSION, id: ++this.requestId, method, params } })
    if (!ans?.response) throw new Error("the extension host gave no response")
    if (ans.response.error) { const m = typeof ans.response.error.message === "string" ? ans.response.error.message : "extension error"; throw ans.response.error.code === extensionStoppedCode ? new HostTimeoutError(m) : new Error(m) }
    return ans.response.result as TuiMethodMap[M]["result"]
  }
  private warn(e: Running, text: string) { e.warnings.push(text); if (e.warnings.length > 10) e.warnings.splice(0, e.warnings.length - 10); this.bumpList() }
  private authFor = (c: string) => this.options.authorizedBundles?.(c) ?? []; private isAuth = (c: string, t: string, cap: BundleScopedCapability) => this.options.authorizeBundleAccess?.(c, t, cap) === true || this.authFor(c).includes(t)
  private async pushContext(e: Running, scoped: Map<string, { context: ExtensionContext; json: string }>) {
    if (e.state !== "running") return
    const hasExt = e.catalog.permissions.includes("tui.extension_state.read"), key = `${[...e.catalog.permissions].sort().join(" ")}${hasExt ? `::${e.catalog.bundleId}` : ""}`; let view = scoped.get(key)
    if (!view) { const auth = hasExt ? this.authFor(e.catalog.bundleId) : [], ctx = scopeContext(this.context, e.catalog.permissions, defined({ bundleId: e.catalog.bundleId, authorizedBundles: auth.length ? auth : undefined })); view = { context: ctx, json: JSON.stringify(ctx) }; scoped.set(key, view) }
    if (view.json === e.sentContext) return; e.sentContext = view.json; const ctx = view.context
    const watchFields = e.contributions?.renderers.length ? [...new Set(e.contributions.renderers.flatMap((r) => r.watch ?? []))] : []
    const changed = watchFields.length ? watchFields.map((f) => [f, JSON.stringify(ctx[f])] as const).filter(([f, json]) => json !== e.sentWatched[f]) : []
    if ((await this.call(e, "tui/context", { context: ctx }))?.invalidate !== false) this.invalidate(e)
    // Once the extension holds the context its watching renderers read, the cards of those watching a changed field render again.
    if (changed.length) { for (const [f, json] of changed) { e.sentWatched[f] = json; e.watchGenerations[f] = (e.watchGenerations[f] ?? 0) + 1 }; this.bumpToolRegistry() }
  }
  private clearEntry(e: Running) { for (const t of e.timers) clearInterval(t); e.timers = []; e.contributions = undefined; e.surfaces.clear(); e.toolSurfaces.clear(); e.latestKeys.clear(); e.inflight.clear(); this.files.release(e.catalog.bundleId) }
  private fail(e: Running, reason: string) { e.state = "failed"; e.reason = reason; this.clearEntry(e); this.bumpAll() }
  private ensureHost(sdk: InstalledSdk): Promise<HostChannel> {
    if (this.host && !this.host.failure) return Promise.resolve(this.host)
    return (this.hostStart ??= (async () => {
      const cacheDir = extensionCacheDir(this.options.cacheRoot, this.remote)
      await mkdir(cacheDir, { recursive: true })
      const plan = await planSandbox(defined({ argv: [this.options.bun ?? globalThis.process.execPath, "--config=/dev/null", join(sdk.dir, "src", "main.ts")], policy: this.options.sandbox ?? "best-effort", readable: [sdk.dir, cacheDir], cacheRoot: this.options.cacheRoot, confineBin: this.options.confineBin }))
      this.hostIsolated = plan.isolated; this.hostWarning = plan.warning
      const link: HostChannel = new HostChannel({ argv: plan.argv, timeoutMs: this.options.timeoutMs ?? 5_000, ...(this.options.spawn ? { spawn: this.options.spawn } : {}), serve: (m, p) => this.serveHost(m, p), log: (ext, line) => { const target = ext === undefined ? undefined : this.running.get(ext); for (const t of target ? [target] : this.running.values()) { t.log.push(line.slice(0, 1_000)); if (t.log.length > 20) t.log.splice(0, t.log.length - 20) } this.bumpList() }, onExit: (reason) => { if (this.host !== link) return; this.host = undefined; for (const e of this.running.values()) if (e.state === "running") { const log = e.log.at(-1); this.fail(e, `extension host ${reason}${log ? ` · ${log}` : ""}`); this.restartLater(e) } } })
      return (this.host = link)
    })().finally(() => { this.hostStart = undefined }))
  }
  private async stopHost() { const h = this.host ?? await this.hostStart?.catch(() => undefined); this.host = this.hostStart = undefined; await h?.stop() }
  private async start(e: Running) {
    const { catalog } = e, ext = catalog.bundleId, now = Date.now(), win = this.options.restartWindowMs ?? 60_000
    if (this.running.get(ext) !== e) return
    e.starts = e.starts.filter((t) => now - t < win); if (e.starts.length >= (this.options.restartBudget ?? 3)) return this.fail(e, `restart budget exhausted (${e.starts.length} starts in ${win / 1000}s)`)
    e.starts.push(now); e.state = "starting"; e.reason = undefined; e.warnings = []; const attempt = e.starts.length, ready = Promise.withResolvers<void>(); e.ready = ready.promise; this.bumpList()
    const sdk = this.options.sdk; if (!sdk) return this.fail(e, "the TUI extension SDK is not installed next to this TUI")
    if (!sdkCompatible(catalog.sdk, sdk.version)) return this.fail(e, `needs SDK ${catalog.sdk}; this TUI ships SDK ${sdk.version}`)
    const superseded = () => this.running.get(ext) !== e || e.state !== "starting" || e.starts.length !== attempt; let host: HostChannel | undefined
    try {
      const [dir, started] = await Promise.all([materialize(catalog, extensionCacheDir(this.options.cacheRoot, this.remote)), this.ensureHost(sdk)]); host = started; e.isolated = this.hostIsolated; if (this.hostWarning) e.warnings.push(this.hostWarning)
      const cachedBundle = bundledScriptPath(dir, sdk), hasBundle = await access(cachedBundle).then(() => true, () => false), loaded = await host.request<{ bundled?: string } | null>("host/load", defined({ ext, entry: join(dir, catalog.entry), extensionDir: dir, permissions: catalog.permissions, jit: e.jit, bundledPath: hasBundle ? cachedBundle : undefined, returnBundled: hasBundle ? undefined : true, deadlineMs: this.options.vmDeadlineMs }))
      if (!hasBundle && typeof loaded?.bundled === "string" && loaded.bundled) void writeBundledScript(cachedBundle, loaded.bundled)
      const auth = this.authFor(ext); await this.extReq(host, ext, "tui/initialize", defined({ api_version: extensionApiVersion, sdk_version: sdk.version, extension_id: ext, permissions: catalog.permissions, authorized_bundles: auth.length ? auth : undefined }))
      if (this.contextBuilder) this.context = this.contextBuilder(this.activePermissions())
      const ctx = scopeContext(this.context, catalog.permissions, defined({ bundleId: ext, authorizedBundles: auth.length ? auth : undefined })); e.sentContext = JSON.stringify(ctx)
      const checked = validateContributions((await this.extReq(host, ext, "tui/activate", { context: ctx }))?.contributions, catalog.permissions); if (typeof checked === "string") throw new Error(checked); if (superseded()) return
      e.contributions = checked.contributions; for (const f of new Set(checked.contributions.renderers.flatMap((r) => r.watch ?? []))) e.sentWatched[f] = JSON.stringify(ctx[f]); e.warnings.push(...checked.warnings); e.state = "running"; e.generation += 1; e.toolGeneration += 1
      for (const s of [...checked.contributions.panels, ...checked.contributions.panes]) if (s.refreshMs) e.timers.push(setInterval(() => this.invalidate(e), s.refreshMs))
      this.bumpAll()
    } catch (err) { if (superseded()) return; const log = e.log.at(-1), reason = `${err instanceof Error ? err.message : String(err)}${log ? ` · ${log}` : ""}`; this.fail(e, reason); if (host && !host.failure) await host.request("host/unload", { ext }).catch(() => undefined); this.options.notice?.(`Extension ${ext} failed: ${reason}`) } finally { ready.resolve() }
  }
  private restartLater(e: Running) { if (this.running.get(e.catalog.bundleId) === e) e.restartTimer = setTimeout(() => { e.restartTimer = undefined; void this.runLifecycle(async () => { if (this.running.get(e.catalog.bundleId) === e && e.state === "failed") await this.start(e) }) }, this.options.restartDelayMs ?? 1_000) }
  private async serveHost(method: string, p: Readonly<Record<string, unknown>>): Promise<unknown> {
    const ext = typeof p.ext === "string" ? p.ext : "", e = this.running.get(ext); if (!e || (e.state !== "running" && e.state !== "starting")) throw new Error("extension not running")
    if (method === "bundle/api") { if (!e.catalog.permissions.includes("tui.bundle_api")) throw new Error("missing permission tui.bundle_api"); const res = resolveBundleApiRequest(ext, p, (t) => this.isAuth(ext, t, "bundle_api")); if (typeof res === "string") throw new Error(res); if (!this.options.invokeBundleApi) throw new Error("bundle API host unavailable"); return (await this.options.invokeBundleApi(res, { extension: ext })) ?? null }
    if (method === "extension_state/read") { if (!e.catalog.permissions.includes("tui.extension_state.read")) throw new Error("missing permission tui.extension_state.read"); if (p.bundleId !== undefined && typeof p.bundleId !== "string") throw new Error("extension_state bundleId must be a string"); const c = checkBundleConfinement(ext, p.bundleId as string | undefined, "extension_state", (t) => this.isAuth(ext, t, "extension_state")); if (!c.ok) throw new Error(c.error); if (p.sessionId !== undefined && !isValidSessionId(p.sessionId)) throw new Error("extension_state sessionId is invalid"); const sid = p.sessionId as string | undefined; return { state: this.options.readExtensionState ? ((await this.options.readExtensionState(c.bundleId, sid)) ?? null) : (!sid || sid === this.context.session?.id) ? (this.context.extension_state?.[c.bundleId] ?? null) : null } }
    if (!method.startsWith("fs/")) throw new Error(`unknown host request ${method}`); if (!e.catalog.permissions.includes("fs.read")) throw new Error("missing permission fs.read")
    const path = typeof p.path === "string" ? p.path : "", fsOps: Record<string, () => unknown> = { "fs/read": () => this.files.read(path), "fs/list": () => this.files.list(path), "fs/stat": () => this.files.stat(path), "fs/unwatch": () => this.files.unwatch(ext, Number(p.watch)), "fs/watch": async () => { const w = Number(p.watch); try { return await this.files.watch(ext, w, path, p.recursive === true) } catch (err) { void this.fsEvent(ext, w, [{ path, kind: "closed" }]); throw err } } }
    if (method in fsOps) return fsOps[method]!(); throw new Error(`unknown host request ${method}`)
  }
  private async fsEvent(ext: string, watch: number, events: readonly FsEvent[]) { const e = this.running.get(ext); if (e?.state === "starting") await e.ready; if (!e || e.state !== "running") return; const res = await this.call(e, "tui/fs_event", { watch, events }), notice = safeText(res?.notice); if (notice) this.options.notice?.(notice.slice(0, 200)); if (res?.invalidate === true) this.invalidate(e) }
  private async shutdown(e: Running) { clearTimeout(e.restartTimer); const wasLoaded = e.state === "running" || e.state === "starting"; this.clearEntry(e); e.state = "disabled"; if (!wasLoaded || !this.host || this.host.failure) return; await this.extReq(this.host, e.catalog.bundleId, "tui/shutdown", {}).catch(() => undefined); await this.host.request("host/unload", { ext: e.catalog.bundleId }).catch(() => undefined) }
}
export const extensionManager = new ExtensionManager({ cacheRoot: "", sdk: locateSdk() })
