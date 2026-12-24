import { createHash } from "node:crypto"
import { readFileSync } from "node:fs"
import { basename, dirname, join } from "node:path"
import { minimumBackendVersion } from "../../frontend-version"
import type {
  AgentModelState, AgentSummary, Bootstrap, BundleSummary, BusDiagnostic, BusMountConflict, BusMountEntry, BusRouteRule, CatalogDiagnostic, CommandSummary,
  FetchLike, HydrateTuiRequest, HydrateTuiResponse, Interaction, McpServerStatus, MessageInfo,
  ModelEffortPreference, ModelSummary, ProjectInfo, ProviderInfo, ProviderProtocol, ProviderSummary,
  ProviderTestResponse, SavedRule, SessionInfo, SkillDiagnostic, SkillSummary, StreamEvent,
  StreamFrame, TodoItem, TurnInfo, VcsStatus,
} from "../../src/client"
import type { PermissionModeInfo } from "../../src/state/modes"
import { busRouteCovers } from "../../src/views/busView"

export interface WorkflowSummary { name: string; description?: string }
export interface RecordedCall { method: string; path: string; body?: unknown }
export interface TuiCatalogEntry {
  bundleId: string; bundleVersion: string; preparedDigest: string; apiVersion: number
  entry: string; sdk: string; permissions: string[]; firstParty: boolean
  files: { path: string; sha256: string; content: string }[]
}
export interface BundleSource { id: string; dir: string }
export interface BundleApiCall { method: string; path: string; query: URLSearchParams; body: Record<string, unknown> | undefined; session?: SessionInfo }
export type BundleApiHandler = (call: BundleApiCall, backend: FakeBackend) => unknown
export type BundleApiRoutes = Record<string, BundleApiHandler>

export interface FakeBackendSeed {
  version?: string; pid?: number; generation?: string; instanceId?: string; draining?: boolean; tuiBuildId?: string; tuiWebBuildId?: string; directory?: string; projects?: ProjectInfo[]; sessions?: SessionInfo[]
  messages?: Record<string, MessageInfo[]>; interactions?: Interaction[]; models?: ModelSummary[]
  agents?: AgentSummary[]; providers?: ProviderSummary[]; protocols?: ProviderProtocol[]
  providerDetails?: Record<string, ProviderInfo>; workflows?: WorkflowSummary[]
  workflowState?: Record<string, Record<string, unknown>>; commands?: CommandSummary[]
  commandDiagnostics?: CatalogDiagnostic[]; skills?: SkillSummary[]; skillDiagnostics?: SkillDiagnostic[]
  contextFiles?: NonNullable<Bootstrap["contextFiles"]>; permissionModes?: PermissionModeInfo[]
  todos?: Record<string, TodoItem[]>; mcpServers?: McpServerStatus[]; savedRules?: SavedRule[]
  agentModels?: AgentModelState[]; modelEffortPrefs?: ModelEffortPreference[]; bundles?: BundleSummary[]
  busMounts?: BusMountEntry[]; busConflicts?: BusMountConflict[]; busDiagnostics?: BusDiagnostic[]; busRoutes?: BusRouteRule[]
  tuiExtensions?: unknown[]; bundleApi?: Record<string, BundleApiRoutes>; hydrate?: boolean
  workflowsUnavailable?: boolean; vcs?: VcsStatus; diff?: string; files?: Record<string, string | Uint8Array>
  autoReply?: string | ((text: string, sessionId: string) => string | { text: string; reasoning?: string; finish?: string })
  onTurn?: (sessionId: string, body: Record<string, unknown>, backend: FakeBackend) => TurnInfo | Promise<TurnInfo>
  onRespond?: (id: string, body: Record<string, unknown>, backend: FakeBackend) => void | Promise<void>
  onTestProviderModel?: (provider: string, modelId: string) => ProviderTestResponse | Promise<ProviderTestResponse>
  onRequest?: (method: string, path: string, body: unknown, backend: FakeBackend) => Response | undefined | Promise<Response | undefined>
}

interface StreamSink { push(frame: StreamFrame): void; close(): void }
const enc = new TextEncoder()
const dec = new TextDecoder("utf-8", { fatal: true })
const sha256 = (d: string | Uint8Array) => createHash("sha256").update(d).digest("hex")

export const jsonResponse = (data: unknown, status = 200) =>
  new Response(JSON.stringify(data), { status, headers: { "content-type": "application/json" } })
export const errorResponse = (status: number, code: string, message: string) =>
  jsonResponse({ error: { code, message } }, status)

export function tuiCatalogEntry(dir: string): TuiCatalogEntry {
  const where = join(dir, "bundle.yaml")
  const text = readFileSync(where, "utf8")
  const m = Bun.YAML.parse(text) as { identity?: { id?: unknown; version?: unknown }; assets?: { path?: unknown }[]; tui?: { api_version?: unknown; entry?: unknown; sdk?: unknown; permissions?: unknown } }
  const id = m?.identity?.id
  if (typeof id !== "string" || !id || !m.tui || typeof m.tui.entry !== "string") throw new Error(`${where}: invalid bundle tui manifest`)
  const permissions = (m.tui.permissions ?? []) as string[]
  const files: TuiCatalogEntry["files"] = []
  for (const a of m.assets ?? []) {
    if (typeof a.path !== "string") throw new Error(`${where}: asset missing path`)
    const bytes = readFileSync(join(dir, a.path))
    try { files.push({ path: a.path, sha256: sha256(bytes), content: dec.decode(bytes) }) } catch { /* binary */ }
  }
  files.sort((a, b) => a.path.localeCompare(b.path))
  return {
    bundleId: id, bundleVersion: typeof m.identity?.version === "string" ? m.identity.version : "0.0.0",
    preparedDigest: sha256([`bundle.yaml:${sha256(text)}`, ...files.map((f) => `${f.path}:${f.sha256}`)].join("\n")),
    apiVersion: typeof m.tui.api_version === "number" ? m.tui.api_version : 2,
    entry: m.tui.entry, sdk: typeof m.tui.sdk === "string" ? m.tui.sdk : "2.0.0",
    permissions, firstParty: id.startsWith("hya/"), files,
  }
}

export function discoverTuiBundles(root: string): BundleSource[] {
  const found: BundleSource[] = []
  for (const p of new Bun.Glob("**/bundle.yaml").scanSync({ cwd: root })) {
    if (p.split("/").includes("node_modules")) continue
    const dir = join(root, dirname(p))
    const m = Bun.YAML.parse(readFileSync(join(dir, "bundle.yaml"), "utf8")) as { identity?: { id?: unknown }; tui?: unknown }
    if (m?.tui && typeof m.identity?.id === "string") found.push({ id: m.identity.id, dir })
  }
  return found.sort((a, b) => a.id.localeCompare(b.id))
}

function makeSse(register: (sink: StreamSink) => () => void, signal?: AbortSignal): Response {
  let cleanup: (() => void) | undefined
  const stream = new ReadableStream<Uint8Array>({
    start(ctrl) {
      let closed = false
      const close = () => {
        if (closed) return
        closed = true; cleanup?.(); cleanup = undefined
        try { ctrl.close() } catch { /* closed */ }
      }
      ctrl.enqueue(enc.encode(": open\n\n"))
      cleanup = register({
        push(frame) { if (!closed) try { ctrl.enqueue(enc.encode(`data: ${JSON.stringify(frame)}\n\n`)) } catch { close() } },
        close,
      })
      if (signal) { if (signal.aborted) close(); else signal.addEventListener("abort", close, { once: true }) }
    },
    cancel() { cleanup?.(); cleanup = undefined },
  })
  return new Response(stream, { status: 200, headers: { "content-type": "text/event-stream" } })
}

const globMatch = (p: string, pat: string) => {
  if (!pat || pat === "*" || pat === "**/*") return true
  const norm = pat.replace(/^\*\*\//, "")
  const re = new RegExp(`^${norm.replace(/[.+^${}()|[\]\\]/g, "\\$&").replace(/\*\*/g, "§§").replace(/\*/g, "[^/]*").replace(/§§/g, ".*")}$`, "i")
  const needle = norm.replace(/\*/g, "").toLowerCase()
  return re.test(p) || (needle.length > 0 && p.toLowerCase().includes(needle))
}

type MA = { members?: Array<Record<string, unknown>>; roster?: Record<string, Record<string, unknown>>; archived?: Record<string, unknown> }
const maParent = (b: FakeBackend, child: string) => {
  const parent = b.sessions.find((s) => (s.extensions?.["hya/multi-agent"] as MA | undefined)?.members?.some((m) => m.child === child))
  return { parent, member: (parent?.extensions?.["hya/multi-agent"] as MA | undefined)?.members?.find((m) => m.child === child) }
}

const defaultBundleApi: Record<string, BundleApiRoutes> = {
  "hya/agent-channels": {
    "GET /inbox": ({ session }) => {
      const ext = session?.extensions?.["hya/agent-channels"] as { inboxes?: Record<string, number[]>; cursors?: Record<string, number>; mail?: { from?: string; body?: string }[] } | undefined
      const unread = Object.entries(ext?.inboxes ?? {}).flatMap(([h, idxs]) =>
        idxs.filter((i) => i >= (ext?.cursors?.[h] ?? 0)).map((i) => ({ from: ext?.mail?.[i]?.from ?? "peer", channel: h, body: ext?.mail?.[i]?.body ?? "" })))
      return { handle: "lead", cursor: 0, total: unread.length, unread }
    },
  },
  "hya/multi-agent": {
    "GET /members": ({ session }) => {
      const ext = session?.extensions?.["hya/multi-agent"] as MA | undefined
      const roster = ext?.roster ?? {}, archived = ext?.archived ?? {}
      const byChild = new Map(Object.entries(roster).flatMap(([h, r]) => typeof r?.session === "string" ? [[r.session, h] as const] : []))
      const members = (ext?.members ?? []).map((m) => {
        const child = typeof m.child === "string" ? m.child : undefined
        const handle = typeof m.handle === "string" ? m.handle : (child ? byChild.get(child) : undefined)
        const arch = handle ? archived[handle] : undefined
        return {
          member: m.member, child: child ?? null, subagent_type: m.subagent_type ?? "hya-task",
          description: m.description ?? "", depth: m.depth ?? 0, status: m.status ?? "running", summary: m.summary ?? "",
          ...(handle ? { handle } : {}), archived: m.archived === true || arch !== undefined,
          ...(typeof arch === "string" ? { archive_reason: arch } : {}),
        }
      })
      return { session: session?.id, root: session?.id, members, roster, archived }
    },
    "POST /archive": ({ session }, b) => {
      const { parent, member } = maParent(b, session!.id)
      if (member) member.archived = true
      if (parent) b.emitExtensionEvent(parent.id, "hya/multi-agent", "member_archived", { child: session!.id, reason: "user" })
      return { handle: typeof member?.handle === "string" ? member.handle : session!.id, cancelledTurn: false, descendants: [] }
    },
    "POST /steer": ({ session }, b) => {
      const { parent, member } = maParent(b, session!.id)
      if (member?.archived) { member.archived = false; if (parent) b.emitExtensionEvent(parent.id, "hya/multi-agent", "member_unarchived", { child: session!.id }) }
      return { from: "user" }
    },
  },
  "hya/workflow": {
    "GET /workflows": (_c, b) => b.workflowsUnavailable ? errorResponse(404, "not_found", "bundle hya/workflow is not loaded") : { workflows: b.workflows },
    "GET /state": ({ session }, b) => b.workflowState.get(session!.id) ?? {},
    "POST /command": () => ({ ok: true }),
  },
  "hya/workspace-files": {
    "GET /fs/find": ({ query }, b) => ({ paths: [...b.files.keys()].filter((p) => globMatch(p, query.get("pattern") ?? "*")).slice(0, Number(query.get("limit") ?? "50")) }),
    "GET /fs/read": ({ query }, b) => {
      const p = query.get("path") ?? "", bytes = b.files.get(p)
      if (!bytes) return errorResponse(404, "not_found", `file not found: ${p}`)
      const mime = p.endsWith(".png") ? "image/png" : p.endsWith(".bmp") ? "image/bmp" : "text/plain"
      return jsonResponse({ content: Buffer.from(bytes).toString("base64"), text: mime === "text/plain", mime })
    },
  },
}

const newest = (rows: SessionInfo[]) => rows.reduce<SessionInfo | undefined>((best, r) => (best && (best.timeUpdated ?? "") >= (r.timeUpdated ?? "") ? best : r), undefined)
const parseModelRef = (s: string) => {
  const [providerId, ...rest] = s.split("/"), full = rest.join("/")
  const [modelId, variant] = full.includes("#") ? full.split("#") : [full, undefined]
  return providerId && modelId ? { providerId, modelId, ...(variant ? { variant } : {}) } : { providerId: "fake", modelId: "model" }
}

export class FakeBackend {
  version: string; pid: number; directory: string
  projects: ProjectInfo[]; sessions: SessionInfo[]; messages = new Map<string, MessageInfo[]>()
  interactions: Interaction[]; models: ModelSummary[]; agents: AgentSummary[]
  providers: ProviderSummary[]; protocols: ProviderProtocol[]; providerDetails = new Map<string, ProviderInfo>()
  workflows: WorkflowSummary[]; workflowState = new Map<string, Record<string, unknown>>()
  commands: CommandSummary[]; commandDiagnostics: CatalogDiagnostic[]
  skills: SkillSummary[]; skillDiagnostics: SkillDiagnostic[]
  contextFiles: NonNullable<Bootstrap["contextFiles"]>; permissionModes: PermissionModeInfo[]
  todos = new Map<string, TodoItem[]>(); mcpServers: McpServerStatus[]; savedRules: SavedRule[]
  agentModels: AgentModelState[]; modelEffortPrefs: ModelEffortPreference[]; bundles: BundleSummary[]
  busMounts: BusMountEntry[]; busConflicts: BusMountConflict[]; busDiagnostics: BusDiagnostic[]; busRoutes: BusRouteRule[]; busGeneration = "gen-1"
  tuiExtensions: unknown[]; workflowsUnavailable: boolean; vcs: VcsStatus; diff: string
  files = new Map<string, Uint8Array>(); calls: RecordedCall[] = []
  bundleApi = new Map<string, BundleApiRoutes>(); busy = new Map<string, string>()
  readonly seed: FakeBackendSeed
  private sessionStreams = new Map<string, Set<StreamSink>>(); private globalStreams = new Set<StreamSink>()
  private seq = 10; sessionCounter = 0; messageCounter = 0

  constructor(seed: FakeBackendSeed = {}) {
    this.seed = seed; this.version = seed.version ?? minimumBackendVersion; this.pid = seed.pid ?? 4242
    this.directory = seed.directory ?? "/workspace"
    this.projects = structuredClone(seed.projects ?? [{ id: "prj_work", name: basename(this.directory), roots: [this.directory], sessionCount: seed.sessions?.length ?? 0, busy: false }])
    this.sessions = structuredClone(seed.sessions ?? [])
    for (const s of this.sessions) { const m = /^hysec_(\d+)$/.exec(s.id); if (m) this.sessionCounter = Math.max(this.sessionCounter, Number(m[1])) }
    for (const [id, list] of Object.entries(seed.messages ?? {})) this.messages.set(id, structuredClone(list))
    this.interactions = structuredClone(seed.interactions ?? [])
    this.models = structuredClone(seed.models ?? [
      { id: "fake/model", providerId: "fake", modelId: "model", displayName: "Fake Model", contextLimit: "100000", reasoning: true, reasoningVariants: ["none", "low", "medium", "high"], source: "config" },
      { id: "fake/beta", providerId: "fake", modelId: "beta", displayName: "Fake Beta", contextLimit: "100000", source: "config" },
      { id: "hya/offline", providerId: "hya", modelId: "offline", source: "offline" },
    ])
    this.agents = structuredClone(seed.agents ?? [
      { name: "hya-main", description: "Main coding agent", model: { providerId: "fake", modelId: "model" } },
      { name: "hya-plan", description: "Planning agent" },
      { name: "hya-task", description: "Subagent task runner" },
    ])
    this.providers = structuredClone(seed.providers ?? [
      { id: "fake", kind: "openai-compatible", baseUrl: "http://127.0.0.1:1/v1", auth: "AUTH_STATUS_CREDENTIALED", keySource: "config", modelCount: 2, result: "models" },
      { id: "hya", auth: "AUTH_STATUS_NOT_APPLICABLE", keySource: "none", modelCount: 1 },
    ])
    this.protocols = structuredClone(seed.protocols ?? [
      { kind: "anthropic", description: "Anthropic Messages (<base>/messages)" },
      { kind: "openai", description: "OpenAI Chat Completions (<base>/chat/completions)" },
      { kind: "openai-codex", description: "ChatGPT Codex subscription (<base>/responses)", supportsOauth: true },
    ])
    for (const [id, info] of Object.entries(seed.providerDetails ?? {})) this.providerDetails.set(id, structuredClone(info))
    this.workflows = structuredClone(seed.workflows ?? [])
    for (const [id, st] of Object.entries(seed.workflowState ?? {})) this.workflowState.set(id, structuredClone(st))
    this.commands = structuredClone(seed.commands ?? []); this.commandDiagnostics = structuredClone(seed.commandDiagnostics ?? [])
    this.skills = structuredClone(seed.skills ?? []); this.skillDiagnostics = structuredClone(seed.skillDiagnostics ?? [])
    this.contextFiles = structuredClone(seed.contextFiles ?? [])
    this.permissionModes = structuredClone(seed.permissionModes ?? [
      { id: "manual", title: "Manual", source: "builtin", description: "Ask before shell or writes" },
      { id: "yolo", title: "Yolo", source: "builtin", description: "Bypass all permission checks" },
    ])
    for (const [id, list] of Object.entries(seed.todos ?? {})) this.todos.set(id, structuredClone(list))
    this.mcpServers = structuredClone(seed.mcpServers ?? []); this.savedRules = structuredClone(seed.savedRules ?? [])
    this.agentModels = structuredClone(seed.agentModels ?? [
      { agentId: "hya-main", mode: "primary", description: "Main coding agent", settable: true, effective: { providerId: "fake", modelId: "model" }, source: "AGENT_MODEL_SOURCE_DEFAULT", effortSource: "AGENT_EFFORT_SOURCE_NONE" },
      { agentId: "hya-plan", mode: "primary", description: "Planning agent", settable: true, effective: { providerId: "fake", modelId: "model" }, source: "AGENT_MODEL_SOURCE_DEFAULT", effortSource: "AGENT_EFFORT_SOURCE_NONE" },
      { agentId: "hya-task", mode: "subagent", description: "Subagent task runner", settable: true, effective: { providerId: "fake", modelId: "model" }, source: "AGENT_MODEL_SOURCE_DEFAULT", effortSource: "AGENT_EFFORT_SOURCE_NONE" },
    ])
    this.modelEffortPrefs = structuredClone(seed.modelEffortPrefs ?? [])
    this.bundles = structuredClone(seed.bundles ?? []); this.tuiExtensions = structuredClone(seed.tuiExtensions ?? [])
    this.busMounts = structuredClone(seed.busMounts ?? [])
    this.busConflicts = structuredClone(seed.busConflicts ?? [])
    this.busDiagnostics = structuredClone(seed.busDiagnostics ?? [])
    this.busRoutes = structuredClone(seed.busRoutes ?? [])
    this.workflowsUnavailable = seed.workflowsUnavailable === true
    this.vcs = structuredClone(seed.vcs ?? { branch: "main" }); this.diff = seed.diff ?? ""
    for (const [p, d] of Object.entries(seed.files ?? {})) this.files.set(p, typeof d === "string" ? enc.encode(d) : d)
    for (const [id, r] of Object.entries(defaultBundleApi)) this.mockBundleApi(id, r)
    for (const [id, r] of Object.entries(seed.bundleApi ?? {})) this.mockBundleApi(id, r)
  }

  mockBundleApi(id: string, routes: BundleApiRoutes) { this.bundleApi.set(id, { ...this.bundleApi.get(id), ...routes }) }
  emitExtensionEvent(sid: string, bundle: string, kind: string, payload: unknown = {}) { this.emitSession(sid, { extensionEvent: { bundle, kind, payload } }) }
  setExtensionState(sid: string, bundle: string, state: unknown) {
    const s = this.sessions.find((r) => r.id === sid); if (!s) throw new Error(`no session ${sid}`)
    s.extensions = { ...s.extensions, [bundle]: state }; this.emitExtensionEvent(sid, bundle, "state_changed")
  }
  ensureProject(path: string) {
    const found = this.projects.find((p) => p.roots.some((r) => path === r || path.startsWith(`${r}/`)))
    if (found) return { project: found, created: false }
    const project: ProjectInfo = { id: `prj_${this.projects.length + 1}`, name: path.split("/").filter(Boolean).at(-1) ?? "project", roots: [path], sessionCount: 0, busy: false }
    this.projects.push(project); return { project, created: true }
  }
  createSession(body?: Record<string, unknown>): SessionInfo {
    const id = `hysec_${++this.sessionCounter}`
    const model = parseModelRef(typeof body?.model === "string" && body.model ? body.model : "fake/model")
    const session: SessionInfo = {
      id, agent: typeof body?.agent === "string" && body.agent ? body.agent : (this.agents[0]?.name ?? "hya-main"),
      workdir: String(body?.workdir ?? (body?.kind === "SESSION_KIND_TEMPORARY" ? "/tmp/scratch" : this.directory)),
      model, ...(model.variant ? { effectiveEffort: model.variant } : {}),
      ...(body?.projectId ? { projectId: String(body.projectId) } : {}),
      kind: (body?.kind as SessionInfo["kind"]) ?? "SESSION_KIND_PROJECT",
      ...(body?.ephemeral ? { ephemeral: true } : {}),
      permissionMode: "manual", lastSeq: "0", timeCreated: new Date().toISOString(), timeUpdated: new Date().toISOString(),
    }
    this.sessions.push(session); this.messages.set(id, []); return session
  }
  bootstrap(): Bootstrap {
    return {
      location: {
        version: this.version,
        directory: this.directory,
        pid: this.pid,
        ...(this.seed.generation ? { generation: this.seed.generation } : {}),
        ...(this.seed.instanceId ? { instanceId: this.seed.instanceId } : {}),
        ...(this.seed.draining ? { draining: true } : {}),
        ...(this.seed.tuiBuildId ? { tuiBuildId: this.seed.tuiBuildId } : {}),
        ...(this.seed.tuiWebBuildId ? { tuiWebBuildId: this.seed.tuiWebBuildId } : {}),
      },
      agents: this.agents, models: this.models, interactions: this.interactions, skills: this.skills, commands: this.commands, contextFiles: this.contextFiles,
    }
  }
  nextSeq() { return String(++this.seq) }
  emitSession(sid: string, ev: Omit<StreamEvent, "session"> & { session?: string }) {
    const seq = ev.seq ?? this.nextSeq(), full: StreamEvent = { ...ev, seq, session: ev.session ?? sid }
    const s = this.sessions.find((r) => r.id === sid); if (s && seq !== "0") s.lastSeq = seq
    for (const sink of this.sessionStreams.get(sid) ?? []) sink.push({ event: full })
  }
  emitSessionFrame(sid: string, frame: StreamFrame) { for (const sink of this.sessionStreams.get(sid) ?? []) sink.push(frame) }
  emitGlobal(ev: StreamEvent) { for (const sink of this.globalStreams) sink.push({ event: ev }) }
  stopStreams(reason: string) {
    for (const set of this.sessionStreams.values()) for (const sink of set) sink.push({ event: { serverStopping: { reason } } })
    for (const sink of this.globalStreams) sink.push({ event: { serverStopping: { reason } } })
    this.closeAllStreams()
  }
  closeAllStreams() {
    for (const set of this.sessionStreams.values()) for (const sink of set) sink.close()
    this.sessionStreams.clear()
    for (const sink of this.globalStreams) sink.close()
    this.globalStreams.clear()
  }
  emitUserMessage(sid: string, text: string, id = `msg_u${++this.messageCounter}`) {
    const list = this.messages.get(sid) ?? []
    list.push({ id, role: "ROLE_USER", parts: [{ id: `${id}_t`, text: { text } }], finish: "FINISH_REASON_STOP" })
    this.messages.set(sid, list)
    this.emitSession(sid, { messageStarted: { message: id, role: "ROLE_USER" } })
    this.emitSession(sid, { partStarted: { message: id, part: `${id}_t`, kind: "text" } })
    this.emitSession(sid, { partAppended: { message: id, part: `${id}_t`, textDelta: text } })
    this.emitSession(sid, { messageFinished: { message: id, finish: "FINISH_REASON_STOP" } })
  }
  emitReply(sid: string, userText: string, reply: { text: string; reasoning?: string; finish?: string; model?: string; agent?: string }, userId = `msg_u${++this.messageCounter}`) {
    const s = this.sessions.find((r) => r.id === sid), asstId = `msg_a${++this.messageCounter}`
    const model = reply.model ?? (s?.model?.providerId && s.model.modelId ? `${s.model.providerId}/${s.model.modelId}` : "fake/model")
    const agent = reply.agent ?? s?.agent ?? "hya-main", finish = reply.finish ?? "FINISH_REASON_STOP"
    const parts: NonNullable<MessageInfo["parts"]> = []
    if (reply.reasoning !== undefined) parts.push({ id: `${asstId}_r`, reasoning: { text: reply.reasoning } })
    parts.push({ id: `${asstId}_t`, text: { text: reply.text } })
    this.emitUserMessage(sid, userText, userId)
    this.messages.get(sid)!.push({ id: asstId, role: "ROLE_ASSISTANT", agent, model, parts, finish })
    this.emitSession(sid, { messageStarted: { message: asstId, role: "ROLE_ASSISTANT" } })
    if (reply.reasoning !== undefined) {
      this.emitSession(sid, { partStarted: { message: asstId, part: `${asstId}_r`, kind: "reasoning" } })
      this.emitSession(sid, { partAppended: { message: asstId, part: `${asstId}_r`, textDelta: reply.reasoning } })
    }
    this.emitSession(sid, { partStarted: { message: asstId, part: `${asstId}_t`, kind: "text" } })
    this.emitSession(sid, { partAppended: { message: asstId, part: `${asstId}_t`, textDelta: reply.text } })
    this.emitSession(sid, { messageFinished: { message: asstId, finish } })
    if (finish !== "FINISH_REASON_TOOL_CALLS" && this.busy.get(sid) === userId) this.busy.delete(sid)
  }

  private handleHydrate(req: HydrateTuiRequest): Response {
    const dir = req.remote ? "" : (req.directory || "")
    const { project, created } = dir && req.ensureProject ? this.ensureProject(dir)
      : { project: dir ? this.projects.find((p) => p.roots.some((r) => dir === r || dir.startsWith(`${r}/`))) : undefined, created: false }
    const sessions = this.sessions.filter((s) => !s.archived)
    let initial: SessionInfo | undefined, initialCreated = false, initialResumed = false, missing = ""
    const byId = (id?: string) => this.sessions.find((s) => s.id === id?.trim())
    if (req.resumeSession) {
      initial = byId(req.resumeSession)
      if (!initial) missing = ` · session ${req.resumeSession} not found`
      else { if (req.unarchiveInitial) initial.archived = false; initialResumed = true; if (!sessions.includes(initial)) sessions.unshift(initial) }
    } else if (req.resumePicker) { /* picker */ }
    else if (req.session) { initial = byId(req.session); if (!initial) missing = ` · session ${req.session} not found` }
    else if (req.continueSession) {
      initial = project ? newest(this.sessions.filter((s) => !s.parent && !s.archived && s.projectId === project.id)) : undefined
      if (!initial) missing = !project && req.remote ? " · --continue needs a project" : " · no earlier session in this project"
    } else if (!req.remote && project) {
      const pRows = this.sessions.filter((s) => s.projectId === project.id), roots = pRows.filter((s) => !s.parent && !s.ephemeral)
      const asked = new Set(this.interactions.flatMap((a) => a.session ? [a.session] : []))
      const waiting = asked.size === 0 ? [] : roots.filter((root) => {
        const tree = new Set([root.id])
        for (let g = true; g;) { g = false; for (const r of pRows) if (r.parent && tree.has(r.parent) && !tree.has(r.id)) { tree.add(r.id); g = true } }
        return [...tree].some((id) => asked.has(id))
      })
      initial = newest(waiting) ?? newest(roots)
      if (initial) { if (initial.archived && req.unarchiveInitial) initial.archived = false; if (!sessions.includes(initial)) sessions.unshift(initial); initialResumed = true }
      else if (req.createEphemeralIfNone) { initial = this.createSession({ projectId: project.id, workdir: dir, ephemeral: true }); sessions.unshift(initial); initialCreated = true }
    }
    const all = initial ? this.messages.get(initial.id) ?? [] : []
    const tail = req.tailMessages && req.tailMessages > 0 ? all.slice(-req.tailMessages) : all
    const res: HydrateTuiResponse = {
      location: { version: this.version, directory: dir || this.directory, pid: this.pid }, trusted: true,
      ...(project ? { activeProject: project } : {}), projectCreated: created,
      trust: dir ? [{ canonicalPath: dir, trust: "all", detectedArtifacts: [] }] : [],
      bootstrap: { ...this.bootstrap(), providers: this.providers }, projects: this.projects, protocols: this.protocols,
      permissionModes: this.permissionModes, commandDiagnostics: this.commandDiagnostics, skillDiagnostics: this.skillDiagnostics, sessions,
      ...(initial ? { initialSession: initial, initialMessages: tail, hasOlderMessages: tail.length < all.length, ...(tail.length < all.length ? { olderMessagesCursor: String(all.length - tail.length) } : {}), initialTodos: { items: this.todos.get(initial.id) ?? [] } } : {}),
      initialSessionCreated: initialCreated, initialSessionResumed: initialResumed, initialSessionMissing: missing,
      tuiExtensions: this.tuiExtensions, bundles: this.bundles,
    }
    return jsonResponse(res)
  }

  fetcher: FetchLike = async (input: string, init?: RequestInit): Promise<Response> => {
    const url = new URL(input), method = (init?.method ?? "GET").toUpperCase(), path = url.pathname
    const body = typeof init?.body === "string" ? JSON.parse(init.body) as Record<string, unknown> : undefined
    const pathQ = `${path}${url.search}`
    this.calls.push({ method, path: pathQ, ...(body === undefined ? {} : { body }) })
    if (this.seed.onRequest) { const o = await this.seed.onRequest(method, pathQ, body, this); if (o) return o }
    if (method === "GET" && path === "/v2/events/stream") return makeSse((s) => { this.globalStreams.add(s); return () => this.globalStreams.delete(s) }, init?.signal ?? undefined)
    let m = /^\/v2\/sessions\/([^/]+)\/events\/stream$/.exec(path)
    if (method === "GET" && m) {
      const id = decodeURIComponent(m[1]!)
      return makeSse((s) => { let set = this.sessionStreams.get(id); if (!set) this.sessionStreams.set(id, set = new Set()); set.add(s); return () => set!.delete(s) }, init?.signal ?? undefined)
    }
    if (method === "GET" && path === "/v2/health") return jsonResponse({ ok: true })
    if (method === "GET" && path === "/v2/bootstrap") return jsonResponse(this.bootstrap())
    if (method === "POST" && path === "/v2/tui-hydrate" && this.seed.hydrate !== false) return this.handleHydrate((body ?? {}) as HydrateTuiRequest)

    // Bundle API
    const gApi = /^\/v2\/bundles\/([^/]+)\/api(\/.*)$/.exec(path), sApi = gApi ? null : /^\/v2\/sessions\/([^/]+)\/bundles\/([^/]+)(\/.*)$/.exec(path)
    if (gApi || sApi) {
      const session = sApi ? this.sessions.find((r) => r.id === decodeURIComponent(sApi[1]!)) : undefined
      if (sApi && !session) return errorResponse(404, "not_found", `session ${decodeURIComponent(sApi[1]!)} not found`)
      const bid = decodeURIComponent((gApi ? gApi[1] : sApi![2])!), sub = (gApi ? gApi[2] : sApi![3])!
      const h = this.bundleApi.get(bid)?.[`${method} ${sub}`]
      if (!h) return errorResponse(404, "not_found", `no mock for ${method} ${sub} of bundle ${bid}`)
      const r = await h({ method, path: sub, query: url.searchParams, body, ...(session ? { session } : {}) }, this)
      return r instanceof Response ? r : jsonResponse(r ?? {})
    }

    // Sessions
    if (method === "GET" && path === "/v2/sessions") {
      const pid = url.searchParams.get("projectId"), inc = url.searchParams.get("includeArchived") === "true"
      return jsonResponse({ sessions: this.sessions.filter((s) => (!pid || s.projectId === pid) && (inc || !s.archived)) })
    }
    if (method === "POST" && path === "/v2/sessions") return jsonResponse({ session: this.createSession(body) })
    if ((m = /^\/v2\/sessions\/([^/]+)(?:\/(.*))?$/.exec(path))) {
      const id = decodeURIComponent(m[1]!), tail = m[2] ?? "", s = this.sessions.find((r) => r.id === id)
      if (!s) return errorResponse(404, "not_found", `session ${id} not found`)
      if (tail === "") {
        if (method === "GET") return jsonResponse(s)
        if (method === "PATCH") {
          if (typeof body?.title === "string") s.title = body.title
          if (typeof body?.agent === "string") s.agent = body.agent
          if (typeof body?.permissionMode === "string") s.permissionMode = body.permissionMode
          if (typeof body?.archived === "boolean") s.archived = body.archived
          if (typeof body?.model === "string") { s.model = parseModelRef(body.model); s.effectiveEffort = s.model.variant ?? "default"; s.effortSource = s.model.variant ? "session" : "default" }
          return jsonResponse(s)
        }
        if (method === "DELETE") { this.sessions = this.sessions.filter((r) => r.id !== id); this.messages.delete(id); return jsonResponse({}) }
      }
      if (tail === "messages" && method === "GET") {
        const all = this.messages.get(id) ?? []
        const tailParam = Number(url.searchParams.get("tail") ?? "")
        const before = url.searchParams.get("before")
        const limit = Number(url.searchParams.get("page.limit") ?? "") || 50
        if (before) {
          const idx = Number(before)
          const end = Number.isInteger(idx) && idx >= 0 ? Math.min(all.length, idx) : all.findIndex((msg) => msg.id === before)
          const safeEnd = end >= 0 ? end : 0
          const start = Math.max(0, safeEnd - limit)
          return jsonResponse({
            messages: all.slice(start, safeEnd),
            page: { hasMore: start > 0, ...(start > 0 ? { nextCursor: String(start) } : {}) },
          })
        }
        if (Number.isInteger(tailParam) && tailParam > 0) {
          const start = Math.max(0, all.length - tailParam)
          return jsonResponse({
            messages: all.slice(start),
            page: { hasMore: start > 0, ...(start > 0 ? { nextCursor: String(start) } : {}) },
          })
        }
        return jsonResponse({ messages: all })
      }
      if (tail === "events" && method === "GET") return jsonResponse({ events: [], nextSeq: s.lastSeq ?? "0" })
      if (tail === "todo" && method === "GET") return jsonResponse({ items: this.todos.get(id) ?? [] })
      if (tail === "turns" && method === "POST") {
        s.ephemeral = false
        if (this.busy.has(id)) return errorResponse(409, "session_busy", `session_busy: turn ${this.busy.get(id)} is running`)
        if (this.seed.onTurn) return jsonResponse({ turn: await this.seed.onTurn(id, body ?? {}, this) })
        const shell = body?.shell as { command?: string } | undefined
        if (shell) {
          const uid = `msg_shell_u_${++this.messageCounter}`, mid = `msg_shell_${++this.messageCounter}`
          const inputJson = JSON.stringify({ command: shell.command }), outputJson = JSON.stringify({ stdout: `${shell.command}\n` })
          const list = this.messages.get(id) ?? []
          list.push(
            { id: uid, role: "ROLE_USER", parts: [{ id: `${uid}_t`, text: { text: "The following tool was executed by the user" } }], finish: "FINISH_REASON_STOP" },
            { id: mid, role: "ROLE_ASSISTANT", agent: s.agent, parts: [{ id: `${mid}_p`, toolCall: { tool: "bash", state: "TOOL_EXECUTION_STATE_OK", inputJson, outputJson, durationMs: "5" } }], finish: "FINISH_REASON_STOP" },
          )
          this.messages.set(id, list)
          this.emitSession(id, { messageStarted: { message: uid, role: "ROLE_USER" } })
          this.emitSession(id, { partStarted: { message: uid, part: `${uid}_t`, kind: "text" } })
          this.emitSession(id, { partAppended: { message: uid, part: `${uid}_t`, textDelta: "The following tool was executed by the user" } })
          this.emitSession(id, { messageFinished: { message: uid, finish: "FINISH_REASON_STOP" } })
          this.emitSession(id, { messageStarted: { message: mid, role: "ROLE_ASSISTANT" } })
          this.emitSession(id, { partStarted: { message: mid, part: `${mid}_p`, kind: "tool_call", tool: "bash" } })
          this.emitSession(id, { toolStateChanged: { message: mid, part: `${mid}_p`, tool: "bash", state: "TOOL_EXECUTION_STATE_OK", inputJson, outputJson, durationMs: "5" } })
          this.emitSession(id, { messageFinished: { message: mid, finish: "FINISH_REASON_STOP" } })
          return jsonResponse({ turn: { id: mid, state: "TURN_STATE_FINISHED", finish: "FINISH_REASON_STOP" } })
        }
        const turnId = `msg_u${++this.messageCounter}`, prompt = body?.prompt as { text?: string } | undefined, cmd = body?.command as { command?: string; arguments?: string } | undefined
        const text = prompt?.text ?? (cmd ? `/${cmd.command}${cmd.arguments ? ` ${cmd.arguments}` : ""}` : "")
        if (this.seed.autoReply !== undefined) {
          const out = typeof this.seed.autoReply === "function" ? this.seed.autoReply(text, id) : this.seed.autoReply
          this.busy.set(id, turnId); queueMicrotask(() => this.emitReply(id, text, typeof out === "string" ? { text: out } : out, turnId))
        }
        return jsonResponse({ turn: { id: turnId, state: "TURN_STATE_RUNNING" } })
      }
      if (/^turns\/[^/]+\/cancel$/.test(tail) && method === "POST") {
        const mid = `msg_cancel_${++this.messageCounter}`
        ;(this.messages.get(id) ?? []).push({ id: mid, role: "ROLE_ASSISTANT", agent: s.agent, parts: [], finish: "FINISH_REASON_CANCELLED" })
        this.emitSession(id, { messageStarted: { message: mid, role: "ROLE_ASSISTANT" } })
        this.emitSession(id, { messageFinished: { message: mid, finish: "FINISH_REASON_CANCELLED" } })
        this.busy.delete(id); return jsonResponse({})
      }
      if (tail === "revert" && method === "POST") {
        const list = this.messages.get(id) ?? []
        if (body?.undo) { s.revert = undefined; return jsonResponse({ session: s, files: [] }) }
        const target = body?.messageId ? list.find((x) => x.id === body.messageId) : [...list].reverse().find((x) => x.role === "ROLE_USER")
        if (!target) return errorResponse(400, "invalid_argument", "nothing to revert")
        s.revert = { messageId: target.id, text: target.parts?.map((p) => p.text?.text ?? "").join("") ?? "", hiddenMessages: list.length - list.indexOf(target), files: [] }
        return jsonResponse({ session: s, files: [] })
      }
      if (tail === "fork" && method === "POST") {
        const list = this.messages.get(id) ?? [], cut = body?.messageId ? list.findIndex((x) => x.id === body.messageId) : list.length
        const promptText = cut >= 0 && cut < list.length ? list[cut]!.parts?.map((p) => p.text?.text ?? "").join("") ?? "" : ""
        const forked: SessionInfo = { ...structuredClone(s), id: `hysec_${++this.sessionCounter}`, title: undefined, forkedFrom: { session: id, ...(body?.messageId ? { messageId: String(body.messageId) } : {}) } }
        this.sessions.push(forked); this.messages.set(forked.id, structuredClone(list.slice(0, cut < 0 ? list.length : cut)))
        return jsonResponse({ session: forked, ...(promptText ? { promptText } : {}) })
      }
      if (tail === "compact" && method === "POST") {
        this.emitSession(id, { seq: "0", compactionProgress: { active: true, manual: true } })
        const seq = this.nextSeq()
        this.emitSession(id, { seq, compactionApplied: { untilSeq: seq, strategy: "rewrite", foldedCount: 2, manual: true } })
        this.emitSession(id, { seq: "0", compactionProgress: { active: false, manual: true } })
        return jsonResponse({ compactedUntilSeq: seq, strategy: "rewrite" })
      }
      if (tail === "refresh-context" && method === "POST") return jsonResponse({ pending: true })
      if (tail === "reload" && method === "POST") {
        const s = this.sessions.find((r) => r.id === id)
        if (!s) return errorResponse(404, "session_not_found", `session ${id} not found`)
        if (s.busy && !body?.forceCancel) return errorResponse(409, "session_busy", "session is busy")
        const prev = s.runtimeGeneration || "1", next = s.latestGeneration || this.seed.generation || prev
        s.busy = false; s.runtimeGeneration = next; s.latestGeneration = next; s.reloadPending = false; s.bundlesOutdated = false
        return jsonResponse({ session: s, previousGeneration: prev, newGeneration: next, handoffRequired: Boolean(this.seed.draining), targetUrl: "" })
      }
    }
    if (method === "POST" && path === "/v2/server:reload") {
      const nextGen = String(Number(this.seed.generation || "1") + 1)
      this.seed.generation = nextGen
      return jsonResponse({ generation: nextGen, instanceId: this.seed.instanceId ?? `inst-${this.pid}`, version: this.version, handoffStarted: Boolean(body?.binary), nextUrl: "", tuiBuildId: this.seed.tuiBuildId ?? "", errors: [] })
    }
    if (method === "GET" && path === "/v2/system/update/check") {
      const target = url.searchParams.get("version") || this.version
      return jsonResponse({ currentVersion: this.version, targetVersion: target, updateAvailable: target !== this.version, onlineHandoff: true, bundlesUpdateNeeded: false, bundlesToUpdate: [], rollbackAvailable: false, inProgress: false })
    }
    if (method === "POST" && path === "/v2/system/update:apply") {
      const target = String(body?.version || "latest")
      return jsonResponse({ started: true, targetVersion: target, message: `Update started → hya ${target}` })
    }
    if (method === "POST" && path === "/v2/system/update:rollback") {
      return jsonResponse({ started: true, targetVersion: "previous", message: "Rollback started → previous" })
    }

    // Projects, interactions, catalogs, providers, bundles, mcp, rules, agent models
    if (path === "/v2/projects/trust") return method === "GET" ? jsonResponse({ canonicalPath: url.searchParams.get("path"), trust: "all", detectedArtifacts: [] }) : jsonResponse({ canonicalPath: body?.path, trust: body?.trust })
    if (method === "POST" && path === "/v2/projects/ensure") return jsonResponse(this.ensureProject(String(body?.path ?? this.directory)))
    if (method === "GET" && path === "/v2/projects/resolve") { const p = url.searchParams.get("path") ?? "", pr = this.projects.find((x) => x.roots.some((r) => p === r || p.startsWith(`${r}/`))); return jsonResponse(pr ? { project: pr } : {}) }
    if (method === "GET" && path === "/v2/projects") return jsonResponse({ projects: this.projects })
    if (method === "POST" && path === "/v2/projects") { const pr: ProjectInfo = { id: `prj_${this.projects.length + 1}`, name: String(body?.name ?? "project"), roots: (body?.roots as string[]) ?? [], sessionCount: 0, busy: false }; this.projects.push(pr); return jsonResponse(pr) }
    if ((m = /^\/v2\/projects\/([^/]+)$/.exec(path))) {
      const id = decodeURIComponent(m[1]!), idx = this.projects.findIndex((p) => p.id === id)
      if (idx < 0) return errorResponse(404, "not_found", `project ${id} not found`)
      if (method === "GET") return jsonResponse(this.projects[idx])
      if (method === "PATCH") { this.projects[idx] = { ...this.projects[idx]!, ...(body?.name !== undefined ? { name: String(body.name) } : {}), ...(Array.isArray(body?.roots) ? { roots: body.roots as string[] } : {}) }; return jsonResponse(this.projects[idx]) }
      if (method === "DELETE") { if (this.sessions.some((s) => s.projectId === id && !s.archived)) return errorResponse(409, "failed_precondition", "project has live sessions"); this.projects.splice(idx, 1); return jsonResponse({}) }
    }
    if (method === "GET" && path === "/v2/interactions") return jsonResponse({ interactions: this.interactions })
    if (method === "POST" && (m = /^\/v2\/interactions\/([^/]+)\/respond$/.exec(path))) {
      const id = decodeURIComponent(m[1]!), ex = this.interactions.find((i) => i.id === id)
      this.interactions = this.interactions.filter((i) => i.id !== id)
      await this.seed.onRespond?.(id, body ?? {}, this)
      if (ex?.session) this.emitSession(ex.session, { interactionResolved: { request: id } })
      this.emitGlobal({ interactionResolved: { request: id } })
      return jsonResponse({ applied: true })
    }
    if (method === "GET" && path === "/v2/models") return jsonResponse({ models: this.models })
    if (method === "GET" && path === "/v2/agents") return jsonResponse({ agents: this.agents })
    if (method === "GET" && path === "/v2/providers") return jsonResponse({ providers: this.providers, protocols: this.protocols })
    if (method === "GET" && path === "/v2/commands") return jsonResponse({ commands: this.commands, diagnostics: this.commandDiagnostics })
    if (method === "GET" && path === "/v2/skills") return jsonResponse({ skills: this.skills, diagnostics: this.skillDiagnostics })
    if (method === "GET" && path === "/v2/permission-modes") return jsonResponse({ modes: this.permissionModes })
    if (method === "GET" && path === "/v2/tui-extensions") return jsonResponse({ extensions: this.tuiExtensions })
    if (method === "GET" && path === "/v2/vcs") return jsonResponse(this.vcs)
    if (method === "GET" && path === "/v2/vcs/diff") return jsonResponse({ diff: this.diff })
    if ((m = /^\/v2\/auth\/([^/]+)$/.exec(path))) {
      const row = this.providers.find((p) => p.id === decodeURIComponent(m![1]!))
      if (method === "PUT") { if (row) { row.keySource = "saved"; row.auth = "AUTH_STATUS_CREDENTIALED" }; return jsonResponse({ status: "saved", discovery: { ok: true, result: "models", modelCount: row?.modelCount ?? 0 } }) }
      if (method === "DELETE") { if (row) { row.keySource = "none"; row.auth = "AUTH_STATUS_UNAUTHENTICATED" }; return jsonResponse({}) }
    }
    if ((m = /^\/v2\/providers\/([^/]+)(?:\/(.*))?$/.exec(path))) {
      const id = decodeURIComponent(m[1]!), tail = m[2] ?? ""
      if (tail === "" && method === "PUT") {
        const ex = this.providers.find((p) => p.id === id)
        const next: ProviderSummary = { id, kind: String(body?.kind ?? "openai"), baseUrl: String(body?.baseUrl ?? ""), keySource: body?.apiKey ? "saved" : "none", auth: body?.apiKey ? "AUTH_STATUS_CREDENTIALED" : "AUTH_STATUS_UNAUTHENTICATED", modelCount: ex?.modelCount ?? 1, result: "models" }
        if (ex) Object.assign(ex, next); else this.providers.unshift(next)
        if (!this.models.some((x) => x.providerId === id)) this.models.push({ id: `${id}/alpha`, providerId: id, modelId: "alpha", source: "remote" })
        return jsonResponse({ discovery: { ok: true, result: "models", modelCount: this.models.filter((x) => x.providerId === id).length } })
      }
      if (tail === "refresh" && method === "POST") return jsonResponse({ discovery: { ok: true, result: "models", modelCount: this.models.filter((x) => x.providerId === id).length } })
      if (tail === "models" && method === "PUT") {
        const mid = String(body?.modelId ?? ""), fullId = `${id}/${mid}`, ex = this.models.find((x) => x.id === fullId)
        const patch: Partial<ModelSummary> = { ...(body?.displayName ? { displayName: String(body.displayName) } : {}), ...(body?.contextLimit ? { contextLimit: String(body.contextLimit) } : {}), ...(body?.outputLimit ? { outputLimit: String(body.outputLimit) } : {}), ...(typeof body?.reasoning === "boolean" ? { reasoning: body.reasoning } : {}) }
        if (ex) { Object.assign(ex, patch); ex.source = ex.source === "remote" ? "override" : "config" } else this.models.push({ id: fullId, providerId: id, modelId: mid, source: "config", ...patch })
        return jsonResponse({})
      }
      if (tail === "models" && method === "DELETE") { this.models = this.models.filter((x) => x.id !== `${id}/${url.searchParams.get("modelId") ?? ""}`); return jsonResponse({}) }
      if (tail === "test" && method === "POST") return jsonResponse(this.seed.onTestProviderModel ? await this.seed.onTestProviderModel(id, String(body?.modelId ?? "")) : { ok: true, text: "hi", finishReason: "stop", latencyMs: 12 })
    }
    if (method === "GET" && path === "/v2/bundles") return jsonResponse({ bundles: this.bundles })
    if (method === "GET" && path === "/v2/bus/mounts") {
      const kind = url.searchParams.get("kind") ?? ""
      const conflictsOnly = url.searchParams.get("conflictsOnly") === "true"
      const mounts = this.busMounts.filter((mt) => (!kind || mt.kind === kind) && (!conflictsOnly || mt.status === "BUS_MOUNT_STATUS_CONFLICT" || mt.status === "BUS_MOUNT_STATUS_FALLBACK" || (mt.conflictingProviders?.length ?? 0) > 0))
      return jsonResponse({ mounts, conflictCount: this.busConflicts.length, generation: this.busGeneration, routes: this.busRoutes, diagnostics: this.busDiagnostics })
    }
    if (method === "GET" && (m = /^\/v2\/bus\/mounts\/([^/]+)$/.exec(path))) {
      const point = decodeURIComponent(m[1]!), mount = this.busMounts.find((mt) => mt.point === point)
      if (!mount) return errorResponse(404, "not_found", `mount not found: ${point}`)
      return jsonResponse({ mount, routes: this.busRoutes.filter((r) => busRouteCovers(r, point)), conflicts: this.busConflicts.filter((c) => c.point === point), diagnostics: this.busDiagnostics.filter((d) => d.point === point) })
    }
    if (method === "GET" && path === "/v2/bus/conflicts") {
      return jsonResponse({ conflicts: this.busConflicts, diagnostics: this.busDiagnostics, generation: this.busGeneration })
    }
    if (method === "POST" && path === "/v2/bus/policy") {
      const pin = body?.pinOwner as { point?: string; owner?: string } | undefined
      const unpin = body?.unpinOwner as { point?: string } | undefined
      const genNum = Number(this.busGeneration.replace(/^gen-/, "")) || 1
      this.busGeneration = `gen-${genNum + 1}`
      let affected: BusMountEntry | undefined
      if (pin?.point && pin?.owner) {
        affected = this.busMounts.find((mt) => mt.point === pin.point)
        if (!affected) return errorResponse(404, "not_found", `mount not found: ${pin.point}`)
        affected.pinnedOwner = pin.owner
        affected.activeOwner = pin.owner
        affected.status = "BUS_MOUNT_STATUS_ACTIVE"
        affected.conflictingProviders = []
        affected.conflictReason = ""
        affected.candidates = (affected.candidates ?? []).map((c) => ({ ...c, active: c.providerId === pin.owner, shadowed: c.providerId !== pin.owner && !c.disabled }))
        this.busConflicts = this.busConflicts.filter((c) => c.point !== pin.point)
      } else if (unpin?.point) {
        affected = this.busMounts.find((mt) => mt.point === unpin.point)
        if (!affected) return errorResponse(404, "not_found", `mount not found: ${unpin.point}`)
        affected.pinnedOwner = ""
        const top = (affected.candidates ?? []).find((c) => !c.disabled)
        if (top) {
          affected.activeOwner = top.providerId
          affected.candidates = (affected.candidates ?? []).map((c) => ({ ...c, active: c.providerId === top.providerId, shadowed: c.providerId !== top.providerId && !c.disabled }))
        }
      }
      return jsonResponse({ applied: true, configPath: body?.project ? `${this.directory}/.hya/config.toml` : "/config/config.toml", generation: this.busGeneration, ...(affected ? { mount: affected } : {}), conflicts: this.busConflicts })
    }
    if (method === "POST" && path === "/v2/bundles:refresh") return jsonResponse({ bundles: this.bundles, errors: [] })
    if (method === "POST" && path === "/v2/bundles:install") {
      const id = String(body?.path ?? "").split("/").at(-1)?.replace(/\.hyabundle$/, "") || "user/bundle"
      this.bundles.push({ id: `e2e/${id}`, version: "1.0.0", scope: body?.project ? "project" : "user", state: "active", enabled: true, removable: true })
      return jsonResponse({ refresh: { bundles: this.bundles, errors: [] } })
    }
    if (method === "POST" && path === "/v2/bundles:uninstall") { this.bundles = this.bundles.filter((x) => x.id !== String(body?.bundleId ?? "")); return jsonResponse({}) }
    if (method === "POST" && path === "/v2/bundles:set-enabled") {
      for (const r of this.bundles) if (r.id === String(body?.bundleId ?? "")) { r.enabled = body?.enabled === true; r.state = r.enabled ? "active" : "disabled" }
      return jsonResponse({})
    }
    if (method === "GET" && path === "/v2/mcp") return jsonResponse({ servers: this.mcpServers })
    if ((m = /^\/v2\/mcp\/([^/]+)\/(connect|disconnect|auth|auth\/complete)$/.exec(path))) {
      const name = decodeURIComponent(m[1]!), row = this.mcpServers.find((s) => s.name === name) ?? { name }
      if (m[2] === "connect") row.state = "MCP_SERVER_STATE_CONNECTED"
      if (m[2] === "disconnect") row.state = "MCP_SERVER_STATE_DISCONNECTED"
      return jsonResponse(row)
    }
    if (method === "GET" && path === "/v2/permissions/grants") return jsonResponse({ grants: [] })
    if (method === "GET" && path === "/v2/permissions/rules") return jsonResponse({ rules: this.savedRules })
    if (method === "DELETE" && (m = /^\/v2\/permissions\/rules\/([^/]+)$/.exec(path))) { this.savedRules = this.savedRules.filter((r) => r.id !== decodeURIComponent(m![1]!)); return jsonResponse({}) }
    if (method === "GET" && path === "/v2/agent-models") return jsonResponse({ agents: this.agentModels })
    if (method === "PUT" && (m = /^\/v2\/agent-models\/([^/]+)\/configuration$/.exec(path))) {
      const row = this.agentModels.find((a) => a.agentId === decodeURIComponent(m![1]!)); if (!row) return errorResponse(404, "not_found", "agent not found")
      const model = body?.model as { providerId?: string; modelId?: string } | undefined
      row.configuration = model; row.configured = Boolean(model); row.effective = model ?? { providerId: "fake", modelId: "model" }; row.source = model ? "AGENT_MODEL_SOURCE_CONFIGURED" : "AGENT_MODEL_SOURCE_DEFAULT"
      return jsonResponse(row)
    }
    if (method === "PUT" && (m = /^\/v2\/agent-models\/([^/]+)$/.exec(path))) {
      const row = this.agentModels.find((a) => a.agentId === decodeURIComponent(m![1]!)); if (!row) return errorResponse(404, "not_found", "agent not found")
      const pref = body?.preference as { providerId?: string; modelId?: string } | undefined
      row.preference = pref; row.preferenceAvailable = Boolean(pref); row.effective = pref ?? { providerId: "fake", modelId: "model" }; row.source = pref ? "AGENT_MODEL_SOURCE_REMEMBERED" : "AGENT_MODEL_SOURCE_DEFAULT"
      return jsonResponse(row)
    }
    if (method === "GET" && path === "/v2/model-effort-preferences") return jsonResponse({ preferences: this.modelEffortPrefs })
    if (method === "PUT" && (m = /^\/v2\/model-effort-preferences\/([^/]+)\/([^/]+)$/.exec(path))) {
      const pid = decodeURIComponent(m[1]!), mid = decodeURIComponent(m[2]!), effort = String(body?.effort ?? "")
      const ex = this.modelEffortPrefs.find((p) => p.providerId === pid && p.modelId === mid)
      if (ex) ex.effort = effort || undefined; else if (effort) this.modelEffortPrefs.push({ providerId: pid, modelId: mid, effort })
      for (const s of this.sessions) if (s.model?.providerId === pid && s.model?.modelId === mid && !s.model?.variant) { s.effectiveEffort = effort || "default"; s.effortSource = effort ? "EFFORT_SOURCE_MODEL_PREFERENCE" : "EFFORT_SOURCE_DEFAULT" }
      return jsonResponse({ providerId: pid, modelId: mid, ...(effort ? { effort } : {}) })
    }
    if (method === "PUT" && (m = /^\/v2\/agent-efforts\/([^/]+)$/.exec(path))) {
      const aid = decodeURIComponent(m[1]!), effort = String(body?.effort ?? ""), row = this.agentModels.find((a) => a.agentId === aid)
      if (row) { row.effort = effort || undefined; row.effortSource = effort ? "AGENT_EFFORT_SOURCE_PREFERENCE" : "AGENT_EFFORT_SOURCE_NONE" }
      for (const s of this.sessions) if (s.agent === aid) { s.effectiveEffort = effort || "default"; s.effortSource = effort ? "EFFORT_SOURCE_AGENT" : "EFFORT_SOURCE_DEFAULT" }
      return jsonResponse({ agentId: aid, ...(effort ? { effort } : {}) })
    }
    return errorResponse(404, "not_found", `unhandled fake route: ${method} ${path}`)
  }
}
