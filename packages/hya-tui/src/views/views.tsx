import { TextAttributes, type ScrollBoxRenderable } from "@opentui/core"
import { useTerminalDimensions } from "@opentui/solid"
import { isAbsolute, resolve } from "node:path"
import { createSignal, For, onCleanup, Show, type JSX } from "solid-js"
import { useApp, type UiHandles, createDebounce } from "../app/controller"
import { HttpError, type AgentModelSelection, type AgentModelState, type AgentSummary, type BundleSummary, type DiscoveryOutcome, type HyaClient, type McpServerStatus, type ModelSummary, type ProjectInfo, type ProviderModelPatch, type ProviderProtocol, type ProviderSummary, type SavedRule, type SessionGrant, type SessionInfo, type SkillListing, type SkillSummary } from "../client"
import { SecretEntry, setExtensionTrust } from "../commands"
import { useSpinner } from "../components/Transcript"
import { extensionManager, type ExtensionInfo } from "../extensions/manager"
import type { KeyLike } from "../keys"
import { loadPreferences, preferencesPath, type TuiPreferences } from "../config/tuiConfig"
import { keyboardOwner, wrapLineCount } from "../state/panes"
import { type AppStore, diffLines, pageStep, type Tone, type ToolLine, effortRows, hasBusyDescendant, isKnownEffort, modelReference, modelRows, pickerWindow, relativeTime, skillGroup, truncate, turnActive, type PickerSpec } from "../state/store"
import { colors, diffColors } from "../theme"

export type ViewKind = "providers" | "mcp" | "skills" | "bundles" | "agents" | "rules" | "diff"
export interface ViewBusy { label: string; startedAt: number }
export interface ViewNotice { text: string; tone: "info" | "ok" | "error" }
export interface ListDetailRow { id: string; text: string; muted?: boolean; divider?: boolean; badge?: string }
export interface FormField { id: string; label: string; kind: "text" | "secret" | "choice" | "number"; value: string; masked?: number; options?: readonly { id: string; label: string; detail?: string }[]; optional?: boolean; placeholder?: string; initial?: string }
export interface FormState { kind: "addProvider" | "setKey" | "addModel" | "editModel" | "confirm"; title: string; fields: FormField[]; step: number; error?: string; provider?: string; model?: string; action?: "removeKey" | "deleteModel"; confirmText?: string; existing?: readonly string[] }
export interface ProviderTestResult { provider: string; model: string; ok?: boolean; text?: string; finishReason?: string; errorCode?: string; errorMessage?: string; latencyMs?: number | string }
export type BundlePopup = { kind: "install"; step: "path"; path: string; error?: string } | { kind: "install"; step: "target"; path: string; project: boolean } | { kind: "uninstall"; key: string; bundleId: string; project: boolean }
export interface DiffFile { path: string; additions: number; deletions: number; lines: ToolLine[] }
export interface ActiveView { kind: ViewKind; screen: "list" | "detail"; selected?: string; filter: string; filtering: boolean; busy?: ViewBusy; notice?: ViewNotice; model?: string; form?: FormState; test?: ProviderTestResult; toolIndex?: number; auth?: { server: string; url: string; code: string }; scroll?: number; projectTarget?: boolean; popup?: BundlePopup; grantSession?: string; grants?: readonly SessionGrant[]; confirm?: string; files?: readonly DiffFile[] }

export const errorText = (e: unknown) => e instanceof HttpError ? e.detail : e instanceof Error ? e.message : String(e)
const plural = (n: number, w: string) => `${n} ${w}${n === 1 ? "" : "s"}`, viewCell = (t: string, w: number) => { const c = truncate(t, w); return c + " ".repeat(Math.max(0, w - Bun.stringWidth(c))) }
const groupRule = (t: string, w: number) => { const h = `── ${t} `; return truncate(h + "─".repeat(Math.max(0, w - Bun.stringWidth(h))), w) }
const matchesFilter = (hay: string, f: string) => { const l = hay.toLowerCase(); return f.toLowerCase().split(/\s+/).filter(Boolean).every((w) => l.includes(w)) }
const isPrintable = (k: KeyLike) => !k.ctrl && !k.meta && k.sequence.length === 1 && k.sequence >= " " && k.sequence !== "\x7f"
const isEnter = (k: KeyLike) => !k.meta && (k.name === "return" || k.name === "enter" || k.name === "kpenter")
export const stepId = (ids: readonly string[], cur: string | undefined, step: number, wrap = true) => !ids.length ? cur : ids[wrap ? (ids.indexOf(cur ?? "") + step + ids.length) % ids.length : Math.max(0, Math.min(ids.length - 1, Math.max(0, ids.indexOf(cur ?? "")) + step))]
export const settleId = (ids: readonly string[], cur: string | undefined) => ids.includes(cur ?? "") || !ids.length ? cur : ids[0]
export function commonListKey<S extends { screen: "list" | "detail"; selected?: string; filter: string; filtering: boolean; busy?: ViewBusy; notice?: ViewNotice }>(v: S, k: KeyLike, ids: readonly string[], opts: { hasDetail?: boolean; filterInDetail?: boolean; page?: number } = {}): { type: "update"; view: S } | { type: "close" | "cancelBusy" | "pass" } {
  if (v.busy) return k.name === "escape" ? { type: "cancelBusy" } : { type: "pass" }
  const setSel = (selected: string | undefined): { type: "update"; view: S } => ({ type: "update", view: { ...v, selected } })
  if (v.screen === "list" || opts.filterInDetail) {
    if (k.name === "up" || k.name === "down") return setSel(stepId(ids, v.selected, k.name === "up" ? -1 : 1))
    if (opts.page && (k.name === "pageup" || k.name === "pagedown")) return setSel(stepId(ids, v.selected, k.name === "pageup" ? -opts.page : opts.page, false))
  }
  if (v.filtering) return k.name === "escape" ? { type: "update", view: { ...v, filter: "", filtering: false } } : isEnter(k) ? { type: "update", view: { ...v, filtering: false } } : k.name === "backspace" ? { type: "update", view: { ...v, filter: v.filter.slice(0, -1), filtering: true } } : isPrintable(k) ? { type: "update", view: { ...v, filter: v.filter + k.sequence, filtering: true } } : { type: "pass" }
  if (opts.page && v.screen === "list" && (k.name === "home" || k.name === "end")) return setSel(stepId(ids, v.selected, k.name === "home" ? -ids.length : ids.length, false))
  if (k.name === "escape" || (k.name === "left" && v.screen === "detail")) return v.screen === "detail" && !opts.filterInDetail ? { type: "update", view: { ...v, screen: "list", notice: undefined } } : v.filter ? { type: "update", view: { ...v, filter: "" } } : v.screen === "detail" ? { type: "update", view: { ...v, screen: "list", filter: "", notice: undefined } } : k.name === "escape" ? { type: "close" } : { type: "pass" }
  if (k.ctrl || k.meta) return { type: "pass" }
  if (k.sequence === "/" && (v.screen === "list" || opts.filterInDetail)) return { type: "update", view: { ...v, filtering: true } }
  return opts.hasDetail && v.screen === "list" && (isEnter(k) || k.name === "right") && v.selected && ids.includes(v.selected) ? { type: "update", view: { ...v, screen: "detail", notice: undefined } } : { type: "pass" }
}
function createViewRunner<S extends { busy?: ViewBusy; notice?: ViewNotice }>(get: () => S | undefined, set: (v: S | undefined) => void) {
  let abort: AbortController | undefined
  const patch = (fn: (c: S) => S) => { const c = get(); if (c) set(fn(c)) }, notify = (notice: ViewNotice | undefined) => patch((c) => ({ ...c, notice })), cancel = () => { abort?.abort(); abort = undefined }, close = () => { cancel(); set(undefined) }
  async function run<T>(label: string, call: (s: AbortSignal) => Promise<T>, clearNotice = true): Promise<{ ok: true; value: T } | { ok: false; cancelled: boolean; error?: unknown }> {
    const ac = new AbortController(); abort = ac; patch((c) => ({ ...c, busy: { label, startedAt: Date.now() }, ...(clearNotice ? { notice: undefined } : {}) }))
    try { return { ok: true, value: await call(ac.signal) } } catch (error) { return ac.signal.aborted ? { ok: false, cancelled: true } : { ok: false, cancelled: false, error } }
    finally { if (abort === ac) abort = undefined; patch((c) => ({ ...c, busy: undefined })) }
  }
  return { get, set, patch, notify, cancel, close, run }
}

export const viewKeyHelp = [
  { group: "Providers" as const, keys: "↑↓ / Enter / a / k / x / r / t / m / e / d / / / Esc", description: "Navigate, open models, add provider, key/remove, refresh, test, add/edit/delete model, filter, back/close" },
  { group: "Mcp" as const, keys: "↑↓ / Enter / c / x / a / r / / / Esc", description: "Navigate servers/tools, connect, disconnect, OAuth login, refresh, filter, back/close" },
  { group: "Skills" as const, keys: "↑↓ / PgUp/Dn / Enter / u / y / r / / / Esc", description: "Browse skills, view body, use /skill:<name>, copy path, refresh, filter, back/close" },
  { group: "Bundles" as const, keys: "↑↓ / Enter / i / x / e / t / r / / / Esc", description: "Browse bundles, details, install, uninstall, enable/disable, trust/untrust TUI, refresh, filter" },
  { group: "Agents" as const, keys: "↑↓ / Enter / m / t / c / r / / / Esc", description: "Select primary agent, pick model/effort, clear remembered model, refresh, filter" },
  { group: "Rules" as const, keys: "↑↓ / d / Enter / r / / / Esc", description: "Browse saved rules & grants, revoke/delete (Enter confirms), refresh, filter" },
  { group: "Diff" as const, keys: "↑↓ / PgUp/Dn / Home/End / n/p / r / Esc", description: "Scroll diff, next/previous file, reload, close" },
]
export const offlineProviderId = "hya"
export const serverStateText = (s?: string) => ({ DESIRED: "not connected", CONNECTED: "connected", DISCONNECTED: "disconnected", FAILED: "failed" }[(s ?? "").replace(/^MCP_SERVER_STATE_/, "")] ?? "—")
export const invalidEffortSuffix = (ref: string, ms: readonly ModelSummary[]) => { const h = ref.indexOf("#"); if (h < 0) return undefined; const r = ms.find((m) => m.id === ref.slice(0, h)), s = ref.slice(h + 1); return r && !isKnownEffort(r, s) ? s : undefined }
export const defaultModelRef = (s: { selected?: SessionInfo; pendingModel?: string; pendingAgent?: string; agents: readonly AgentSummary[]; models: readonly ModelSummary[] }) => s.selected ? modelReference(s.selected) : (() => { const a = s.pendingAgent ?? s.agents.find((x) => !x.hidden)?.name ?? "hya-main", p = s.agents.find((x) => x.name === a)?.model; return s.pendingModel ?? (p?.providerId && p.modelId ? `${p.providerId}/${p.modelId}${p.variant ? `#${p.variant}` : ""}` : undefined) ?? s.models[0]?.id ?? "" })()
const keySourceText = (s?: string) => ({ saved: "saved key", oauth: "oauth", config: "config key" }[s ?? ""] ?? "no key")
const authText = (a?: string) => { const n = (a ?? "").replace(/^AUTH_STATUS_/, ""); return ({ "": "—", UNSPECIFIED: "—", CREDENTIALED: "ready", UNAUTHENTICATED: "no key", AUTH_REJECTED: "key rejected", AUTH_REQUIRED: "auth required", NOT_APPLICABLE: "offline" }[n]) ?? n.toLowerCase().replace(/_/g, " ") }
const tokCount = (v?: string | number) => { const n = Number(v ?? 0); return !Number.isFinite(n) || n <= 0 ? "—" : n >= 1e6 ? `${Number((n / 1e6).toFixed(1))}M` : n >= 1e4 ? `${Math.round(n / 1e3)}k` : n >= 1e3 ? `${Number((n / 1e3).toFixed(1))}k` : String(n) }
const localModelId = (m: ModelSummary) => m.modelId || (m.id.includes("/") ? m.id.slice(m.id.indexOf("/") + 1) : m.id)
const discNotice = (p: string, o?: DiscoveryOutcome): ViewNotice | undefined => !o ? undefined : o.ok ? (Number(o.modelCount ?? 0) > 0 ? { tone: "ok", text: `${p}: ${plural(Number(o.modelCount), "model")} fetched` } : { tone: "info", text: `${p}: the remote model list is empty · m adds a model by hand` }) : { tone: "error", text: `${p}: model fetch failed (${o.result || "error"})${o.errorMessage ? `: ${o.errorMessage}` : ""}` }
const shownProviders = (ps: readonly ProviderSummary[], f: string) => { const ord = [...ps.filter((r) => r.id !== offlineProviderId), ...ps.filter((r) => r.id === offlineProviderId)]; return f ? ord.filter((r) => matchesFilter(`${r.id}\n${r.kind ?? ""}\n${r.baseUrl ?? ""}\n${r.keySource ?? ""}`, f)) : ord }
const shownModels = (ms: readonly ModelSummary[], p: string | undefined, f: string) => p ? ms.filter((m) => (m.providerId || m.id.split("/")[0] || "") === p && (!f || matchesFilter(`${m.id}\n${m.displayName ?? ""}\n${m.source ?? ""}`, f))) : []
const shownServers = (ss: readonly McpServerStatus[], f: string) => f ? ss.filter((r) => matchesFilter(`${r.name}\n${serverStateText(r.state)}`, f)) : [...ss]
const skillLinesGrouped = (ss: readonly SkillSummary[], f: string) => { const gs = new Map<string, SkillSummary[]>(); for (const s of (f ? ss.filter((x) => matchesFilter(`${x.name}\n${x.description ?? ""}\n${skillGroup(x)}`, f)) : ss)) { const g = skillGroup(s); gs.set(g, [...(gs.get(g) ?? []), s]) }; return [...gs].flatMap(([t, ms]) => [{ kind: "divider" as const, title: t }, ...ms.map((skill) => ({ kind: "skill" as const, skill }))]) }
function wrapBody(content: string, w: number) { const cols = Math.max(1, w), out: string[] = []; for (const line of content.replace(/\s+$/, "").split("\n")) { if (Bun.stringWidth(line) <= cols) { out.push(line); continue }; let cur = ""; for (const part of line.split(/(\s+)/)) { if (!part) continue; if (Bun.stringWidth(cur + part) <= cols) { cur += part; continue }; if (cur.trim()) out.push(cur.trimEnd()); cur = part.trimStart(); while (Bun.stringWidth(cur) > cols) { out.push(cur.slice(0, cols)); cur = cur.slice(cols) } }; out.push(cur.trimEnd()) }; return out }
type BundleRow = { key: string; bundle: BundleSummary; ext?: ExtensionInfo }
const bundleRows = (bs: readonly BundleSummary[], exts: readonly ExtensionInfo[]): BundleRow[] => bs.map((b) => ({ key: `${b.scope ?? ""}:${b.id}`, bundle: b, ext: b.state === "active" ? exts.find((e) => e.id === b.id) : undefined }))
const bundleContents = (b: BundleSummary) => { const c = b.components ?? {}; return [c.agents?.length ? plural(c.agents.length, "agent") : "", c.skills?.length ? plural(c.skills.length, "skill") : "", c.tools?.length ? plural(c.tools.length, "tool") : "", c.mcpServers?.length ? `${c.mcpServers.length} MCP` : "", c.apis?.length ? plural(c.apis.length, "API") : "", c.hooks ? plural(c.hooks, "hook") : "", c.tui ? "TUI" : ""].filter(Boolean).join(" · ") || "—" }
const bundleExtText = (r: BundleRow) => r.ext ? `${r.ext.jit ? "JIT" : "VM"} ${r.ext.state}` : !r.bundle.components?.tui ? "—" : r.bundle.state === "active" ? "not loaded" : "off"
const shownBundles = (rs: readonly BundleRow[], f: string) => f ? rs.filter((r) => matchesFilter(`${r.bundle.id}\n${r.bundle.scope ?? ""}\n${r.bundle.state ?? ""}\n${bundleContents(r.bundle)}`, f)) : [...rs]
const agentSec = (r: AgentModelState) => r.hidden ? "system" : r.mode === "subagent" ? "child" : "primary"
const agentRef = (r: AgentModelState) => r.effective?.providerId && r.effective.modelId ? `${r.effective.providerId}/${r.effective.modelId}` : "—"
const agentLinesGrouped = (rs: readonly AgentModelState[], f: string) => { const kept = f ? rs.filter((r) => matchesFilter(`${r.agentId}\n${agentSec(r)}\n${agentRef(r)}`, f)) : rs; return ([["primary", "Primary agents"], ["child", "Child agents"], ["system", "System agents"]] as const).flatMap(([s, t]) => { const ms = kept.filter((r) => agentSec(r) === s); return ms.length ? [{ kind: "divider" as const, title: t }, ...ms.map((row) => ({ kind: "agent" as const, row }))] : [] }) }
type RuleRow = SavedRule | SessionGrant
const ruleRowId = (r: RuleRow) => "session" in r ? `grant:${r.id}` : r.id
const grantLine = (g: SessionGrant) => `${g.scope?.slice(15).toLowerCase() ?? "session"} · ${g.remainingBudget === undefined ? "unlimited" : `${g.remainingBudget} left`} · ${g.toolOrEffect}${g.pattern ? `(${g.pattern})` : ""}`
const ruleProj = (r: SavedRule, ps: readonly ProjectInfo[] = []) => r.projectPath ? (r.projectPath.split(/[\\/]/).filter(Boolean).at(-1) ?? r.projectPath) : !r.projectId || r.projectId === "global" ? "global" : (ps.find((p) => p.id === r.projectId)?.name ?? r.projectId)
const ruleText = (r: SavedRule) => r.rule || (r.pattern ? `${r.tool || "*"}(${r.pattern})` : (r.tool || "*"))
const ruleBucket = (r: SavedRule) => r.bucket || ({ ALLOW: "allow", ASK: "ask", DENY: "deny" }[(r.permission ?? "").replace(/^RULE_PERMISSION_/, "")] ?? "—")
const shownRules = (v: Pick<ActiveView, "filter" | "grants">, rs: readonly SavedRule[]): RuleRow[] => { const all: RuleRow[] = [...(v.grants ?? []), ...rs]; return v.filter ? all.filter((r) => matchesFilter("session" in r ? grantLine(r) : `${ruleText(r)}\n${ruleBucket(r)}\n${ruleProj(r)}\n${r.projectPath ?? ""}`, v.filter)) : all }
export const parseDiff = (raw: string, dir = ""): DiffFile[] => !raw.trim() ? [] : (() => { const b = dir.replace(/\/+$/, "").replace(/^\/+/, ""), rel = (p: string) => { const t = p.replace(/\/+$/, "").replace(/^\/+/, ""); return b && t.startsWith(`${b}/`) ? t.slice(b.length + 1) : p }; return raw.split(/(?=^diff --git )/m).map((s) => s.replace(/^\n+/, "")).filter(Boolean).map((s) => { const a = /^\+\+\+ (?:b\/)?(.+)$/m.exec(s), r = /^--- (?:a\/)?(.+)$/m.exec(s), h = /^diff --git a\/(.+?) b\/(.+)$/m.exec(s), path = a && a[1] !== "/dev/null" ? rel(a[1]!.trim()) : r && r[1] !== "/dev/null" ? rel(r[1]!.trim()) : h ? rel((h[2] === "/dev/null" ? h[1] : h[2])!.trim()) : "unknown", lines = diffLines(s); return { path, additions: lines.filter((l) => l.tone === "add").length, deletions: lines.filter((l) => l.tone === "remove").length, lines } }) })()
const limitFields = (m?: ModelSummary): FormField[] => ([{ id: "displayName", label: "Display name", kind: "text", value: m?.displayName && m.displayName !== localModelId(m) ? m.displayName : "", optional: true, placeholder: "optional" }, { id: "contextLimit", label: "Context limit", kind: "number", value: m?.contextLimit && m.contextLimit !== "0" ? m.contextLimit : "", optional: true, placeholder: "tokens · optional" }, { id: "outputLimit", label: "Output limit", kind: "number", value: m?.outputLimit && m.outputLimit !== "0" ? m.outputLimit : "", optional: true, placeholder: "tokens · optional" }, { id: "reasoning", label: "Reasoning", kind: "choice", value: m?.reasoning ? "on" : "default", options: [{ id: "default", label: "default", detail: "keep what the provider reports" }, { id: "on", label: "on", detail: "reasoning effort variants" }, { id: "off", label: "off", detail: "no reasoning variants" }] }] as FormField[]).map((f) => ({ ...f, initial: f.value }))
const setField = (f: FormState, v: string): FormState => ({ ...f, error: undefined, fields: f.fields.map((x, i) => i === f.step ? { ...x, value: v } : x) })
const setMask = (f: FormState, n: number): FormState => ({ ...f, error: undefined, fields: f.fields.map((x, i) => i === f.step && x.kind === "secret" ? { ...x, masked: n } : x) })

export function createViewsController({ store, client, directory, ui, refresh, openPicker, selectAgent, readSkills, fillInput, copyText, refreshExtensions, savePreferences, pickModel }: { store: AppStore; client: HyaClient; directory: string; ui: UiHandles; refresh(): Promise<void>; openPicker(s: PickerSpec): void; selectAgent(a: string): Promise<void>; readSkills(s?: AbortSignal): Promise<SkillListing>; fillInput(t: string): void; copyText(t: string): boolean; refreshExtensions(): Promise<void>; savePreferences(p: Partial<TuiPreferences>): void; pickModel(p: string, onChosen: (m: string) => void): void }) {
  const r = createViewRunner(() => store.state.activeView, (v) => store.set("activeView", v)), secret = new SecretEntry()
  let protocols: readonly ProviderProtocol[] = [], grantRead = 0
  const reloadGrants = createDebounce(() => { void loadGrants().catch((e) => r.notify({ tone: "error", text: `Grant refresh failed: ${errorText(e)}` })) }, { wait: 40, maxWait: 120 })
  const bRows = () => bundleRows(store.state.bundles, extensionManager.list())
  const viewIds = (v: ActiveView) => v.kind === "providers" ? (v.screen === "list" ? shownProviders(store.state.providers, v.filter).map((x) => x.id) : shownModels(store.state.models, v.selected, v.filter).map((x) => x.id)) : v.kind === "mcp" ? shownServers(store.state.mcpServers, v.filter).map((x) => x.name) : v.kind === "skills" ? skillLinesGrouped(store.state.skills, v.filter).flatMap((l) => l.kind === "skill" ? [l.skill.name] : []) : v.kind === "bundles" ? shownBundles(bRows(), v.filter).map((x) => x.key) : v.kind === "agents" ? agentLinesGrouped(store.state.agentModelRows, v.filter).flatMap((l) => l.kind === "agent" ? [l.row.agentId] : []) : v.kind === "rules" ? shownRules(v, store.state.savedRules).map(ruleRowId) : (v.files ?? []).map((f) => f.path)
  const settle = (v: ActiveView): ActiveView => { const ids = viewIds(v); if (v.kind === "providers" && v.screen === "detail") return { ...v, model: settleId(ids, v.model) }; if (v.kind === "mcp") { const sel = settleId(ids, v.selected), n = store.state.mcpServers.find((x) => x.name === sel)?.tools?.length ?? 0; return { ...v, selected: sel, toolIndex: Math.min(v.toolIndex ?? 0, Math.max(0, n - 1)) } }; return v.kind === "skills" ? (ids.includes(v.selected ?? "") ? v : { ...v, screen: "list", scroll: 0, selected: ids[0] }) : { ...v, selected: settleId(ids, v.selected) } }
  async function loadGrants() { const s = r.get()?.grantSession; if (!s) return; const id = ++grantRead, gs = await client.listSessionGrants(s); if (id === grantRead && r.get()?.grantSession === s) r.patch((c) => settle({ ...c, grants: gs })) }
  const loadDiff = () => void r.run("Loading the diff", () => client.getVcsDiff()).then((o) => o.ok ? r.patch((c) => settle({ ...c, files: parseDiff(o.value, client.directory) })) : !o.cancelled ? r.notify({ tone: "error", text: errorText(o.error) }) : undefined)
  const reload = async (kind: ViewKind) => { try { if (kind === "providers") await refresh(); else if (kind === "mcp") store.set("mcpServers", await client.getMcpStatus()); else if (kind === "bundles") store.set("bundles", await client.listBundles()); else if (kind === "agents") store.set("agentModelRows", await client.listAgentModels(store.state.selected?.id)); else if (kind === "rules") { store.set("savedRules", await client.listSavedRules()); await loadGrants() } else if (kind === "skills") await readSkills(); r.patch(settle) } catch (e) { r.notify({ tone: "error", text: `${kind === "bundles" ? "Reload" : "Refresh"} failed: ${errorText(e)}` }) } }
  const act = <T,>(label: string, fn: (s: AbortSignal) => Promise<T>, onOk: (val: T) => void | Promise<void>, opts: { clear?: boolean; errPfx?: string; cancelText?: string; onCancel?: () => void } = {}) => void r.run(label, fn, opts.clear).then(async (o) => { if (o.ok) await onOk(o.value); else if (o.cancelled) { opts.onCancel?.(); if (opts.cancelText) r.notify({ tone: "info", text: opts.cancelText }) } else r.notify({ tone: "error", text: `${opts.errPfx ?? ""}${errorText(o.error)}` }) })

  async function submitProviderForm(form: FormState) {
    const vals = Object.fromEntries(form.fields.map((x) => [x.id, x.value.trim()])), p = form.provider ?? ""
    const fail = (o: { ok: false; cancelled: boolean; error?: unknown }) => { if (o.cancelled) { r.notify({ tone: "info", text: "Cancelled · the server may still apply it" }); void reload("providers"); return }; const msg = errorText(o.error), step = form.kind === "addProvider" ? (/url/i.test(msg) ? 2 : /kind|protocol/i.test(msg) ? 1 : /\bid\b|name/i.test(msg) ? 0 : form.step) : form.step; r.patch((c) => ({ ...c, form: c.form && { ...c.form, step, error: msg } })) }
    const ok = (notice: ViewNotice, fn: (c: ActiveView) => ActiveView = (c) => c) => { secret.clear(); r.patch((c) => fn({ ...c, form: undefined, notice })); return reload("providers") }
    if (form.kind === "addProvider") {
      const name = vals.name ?? "", apiKey = secret.peek(), o = await r.run(`Adding ${name} · fetching its models`, (s) => client.upsertProvider(name, { kind: vals.protocol ?? "openai", baseUrl: vals.baseUrl ?? "", ...(apiKey ? { apiKey } : {}) }, s)); if (!o.ok) return fail(o)
      const d = discNotice(name, o.value.discovery), notice: ViewNotice = d ? { tone: d.tone === "error" ? "error" : "ok", text: `Added ${name} · ${d.text.replace(`${name}: `, "")}` } : { tone: "ok", text: `Added ${name}` }
      await ok(notice, (c) => settle({ ...c, screen: "detail", selected: name, model: undefined, filter: "", filtering: false }))
      if ((Number(o.value.discovery?.modelCount ?? 0) > 0 || store.state.models.some((m) => m.providerId === name)) && defaultModelRef(store.state).startsWith(`${offlineProviderId}/`)) { r.notify({ tone: notice.tone, text: `${notice.text} · the session uses ${offlineProviderId}/offline: pick a model` }); pickModel(name, (m) => r.notify({ tone: "ok", text: `Model → ${m}` })) }
      return
    }
    if (form.kind === "setKey") { const o = await r.run(`Saving the key of ${p}`, (s) => client.setProviderKey(p, secret.peek(), s)); if (!o.ok) return fail(o); const d = discNotice(p, o.value.discovery); return ok({ tone: d?.tone === "error" ? "error" : "ok", text: `Saved the key of ${p} · applies now${d ? ` · ${d.text.replace(`${p}: `, "")}` : ""}` }) }
    if (form.kind === "confirm") { const rmKey = form.action === "removeKey", m = form.model ?? "", o = await r.run<unknown>(rmKey ? `Removing the key of ${p}` : `Deleting the config entry of ${m}`, (s) => rmKey ? client.removeProviderKey(p, s) : client.removeProviderModel(p, m, s)); return o.ok ? ok({ tone: "ok", text: rmKey ? `Removed the saved key of ${p}` : `Deleted the models.toml entry of ${m}` }) : fail(o) }
    const ch = (id: string) => { const f = form.fields.find((x) => x.id === id); return f !== undefined && f.value.trim() !== (f.initial ?? "").trim() }
    if (form.kind === "editModel" && !["displayName", "contextLimit", "outputLimit", "reasoning"].some(ch)) { r.patch((c) => ({ ...c, form: undefined, notice: { tone: "info", text: `No changes to ${form.model ?? ""}` } })); return }
    const patch: ProviderModelPatch = { modelId: form.kind === "editModel" ? (form.model ?? "") : (vals.modelId ?? ""), ...(ch("displayName") ? { displayName: vals.displayName ?? "" } : {}), ...(ch("contextLimit") ? { contextLimit: Number(vals.contextLimit || 0) } : {}), ...(ch("outputLimit") ? { outputLimit: Number(vals.outputLimit || 0) } : {}), ...(ch("reasoning") && vals.reasoning !== "default" ? { reasoning: vals.reasoning === "on" } : {}) }
    const o = await r.run(`Saving ${patch.modelId}`, (s) => client.setProviderModel(p, patch, s)); return o.ok ? ok({ tone: "ok", text: `Saved ${patch.modelId} to models.toml` }, (c) => ({ ...c, model: `${p}/${patch.modelId}` })) : fail(o)
  }
  const close = () => { reloadGrants.cancel(); grantRead++; secret.clear(); r.close() }
  function open(kind: ViewKind, filter = "") {
    close()
    r.set(settle({ kind, screen: "list", filter, filtering: false, ...(kind === "mcp" ? { toolIndex: 0 } : kind === "skills" ? { scroll: 0 } : kind === "bundles" ? { projectTarget: client.directory !== "" } : kind === "rules" ? { grantSession: store.state.selected?.id } : kind === "diff" ? { files: [] } : kind === "agents" ? { selected: store.state.selected?.agent ?? store.state.pendingAgent } : {}) }))
    if (kind === "providers") void client.listProviderProtocols().then((p) => { protocols = p }, (e) => r.notify({ tone: "error", text: `Reading the provider protocols failed: ${errorText(e)}` }))
    if (kind === "diff") loadDiff(); else void reload(kind)
  }
  function key(k: KeyLike) {
    const v = r.get(); if (!v) return; const info = (text: string) => r.notify({ tone: "info", text })
    if (v.form) {
      if (v.busy) { if (k.name === "escape") r.cancel(); return }
      if (k.name === "escape") { secret.clear(); r.set({ ...v, form: undefined, notice: { text: "Cancelled", tone: "info" } }); return }
      if (v.form.kind === "confirm") { if (isEnter(k)) void submitProviderForm(v.form).catch((e) => r.notify({ tone: "error", text: errorText(e) })); return }
      const f = v.form.fields[v.form.step]; if (!f) return
      if (isEnter(k)) {
        const val = f.value.trim(), ctx = Number(v.form.fields.find((x) => x.id === "contextLimit")?.value.trim() || 0)
        const err = f.kind === "secret" ? (!f.optional && !f.masked ? "The key cannot be empty" : undefined) : !val && !f.optional && f.kind !== "choice" ? `${f.id === "modelId" ? "A model id" : f.label} is required` : v.form.kind === "addProvider" && f.id === "name" ? (!/^[A-Za-z0-9_-]{1,64}$/.test(val) ? "Use 1–64 letters, digits, - or _" : val === offlineProviderId ? "hya is reserved for the offline provider" : v.form.existing?.includes(val) ? `Provider ${val} already exists · Esc, then k on its row sets its key` : undefined) : f.id === "baseUrl" ? (!/^https?:\/\/[^\s/?#]+/i.test(val) ? "Enter an http:// or https:// URL" : (val.replace(/^https?:\/\//i, "").split(/[/?#]/, 1)[0] ?? "").includes("@") ? "The URL must not contain credentials; the key goes in the next step" : undefined) : f.kind === "number" && val && Number(val) > 4_294_967_295 ? `${f.label} is at most 4294967295 tokens` : f.id === "outputLimit" && val && ctx > 0 && Number(val) > ctx ? "The output limit must not exceed the context limit" : undefined
        if (err) r.set({ ...v, form: { ...v.form, error: err } }); else if (v.form.step + 1 < v.form.fields.length) r.set({ ...v, form: { ...v.form, step: v.form.step + 1, error: undefined } }); else void submitProviderForm(v.form).catch((e) => r.notify({ tone: "error", text: errorText(e) }))
        return
      }
      if (f.kind === "secret") { if (k.name === "backspace") secret.backspace(); else if (isPrintable(k)) secret.append(k.sequence); else return; r.set({ ...v, form: setMask(v.form, secret.length) }); return }
      if (f.kind === "choice") { const opts = f.options ?? [], at = Math.max(0, opts.findIndex((o) => o.id === f.value)), step = k.name === "up" || (k.name === "tab" && k.shift) ? -1 : k.name === "down" || k.name === "tab" ? 1 : 0; if (step && opts.length) r.set({ ...v, form: setField(v.form, opts[(at + step + opts.length) % opts.length]!.id) }); else if (isPrintable(k) && Number(k.sequence) >= 1 && Number(k.sequence) <= opts.length) r.set({ ...v, form: setField(v.form, opts[Number(k.sequence) - 1]!.id) }); return }
      if (k.name === "backspace") r.set({ ...v, form: setField(v.form, f.value.slice(0, -1)) })
      else if (k.ctrl && !k.meta && k.name === "u") r.set({ ...v, form: setField(v.form, "") })
      else if (isPrintable(k) && (f.kind !== "number" || /[0-9]/.test(k.sequence))) r.set({ ...v, form: setField(v.form, f.value + k.sequence) })
      return
    }
    if (v.auth) {
      if (k.name === "escape") { r.set({ ...v, auth: undefined, notice: { tone: "info", text: "Login cancelled" } }); return }
      if (isEnter(k) && v.auth.code) { const { server, code } = v.auth; act(`Completing login for ${server}`, (s) => client.completeMcpAuth(server, code, s), async () => { r.patch((c) => ({ ...c, auth: undefined })); await reload("mcp"); r.notify({ tone: "ok", text: `Logged in to ${server}` }) }, { errPfx: "Login failed: ", cancelText: "Cancelled", onCancel: () => r.patch((c) => ({ ...c, auth: undefined })) }); return }
      if (k.name === "backspace") r.set({ ...v, auth: { ...v.auth, code: v.auth.code.slice(0, -1) } }); else if (isPrintable(k)) r.set({ ...v, auth: { ...v.auth, code: v.auth.code + k.sequence } })
      return
    }
    const runBundle = (label: string, done: string, fn: (s: AbortSignal) => Promise<void>, opts: { rebind?: boolean } = {}) => { r.patch((c) => ({ ...c, popup: undefined })); act(label, async (s) => { await fn(s); const sid = store.state.selected?.id; if (opts.rebind && sid && !turnActive(store.state) && !hasBusyDescendant(store.state)) await client.refreshBundles(s, sid).catch(() => undefined); await refreshExtensions(); await reload("bundles") }, () => r.notify({ tone: "ok", text: done }), { cancelText: `${label} cancelled` }) }
    if (v.popup) {
      const p = v.popup; if (k.name === "escape") { r.set({ ...v, popup: undefined }); return }
      if (p.kind === "uninstall") { if (isEnter(k)) runBundle(`Uninstalling ${p.bundleId}`, `Uninstalled ${p.bundleId}`, (s) => client.uninstallBundle(p.bundleId, p.project, s), { rebind: true }); return }
      if (p.step === "path") { if (isEnter(k)) { const path = p.path.trim(); if (!path) r.set({ ...v, popup: { ...p, error: "Type the path of a .hyabundle package" } }); else if (!v.projectTarget) { const abs = isAbsolute(path) ? path : resolve(directory, path); runBundle("Installing", `Installed ${abs}`, (s) => client.installBundle(abs, false, s), { rebind: true }) } else r.set({ ...v, popup: { kind: "install", step: "target", path, project: false } }) } else if (k.name === "backspace") r.set({ ...v, popup: { ...p, path: p.path.slice(0, -1) } }); else if (isPrintable(k)) r.set({ ...v, popup: { ...p, path: p.path + k.sequence } }); return }
      if (isEnter(k)) { const abs = isAbsolute(p.path) ? p.path : resolve(directory, p.path); runBundle("Installing", `Installed ${abs}${p.project ? " into the project" : ""}`, (s) => client.installBundle(abs, p.project, s), { rebind: true }) }
      else if (k.sequence === "u" || k.sequence === "p") r.set({ ...v, popup: { ...p, project: k.sequence === "p" } })
      else if (["tab", "up", "down"].includes(k.name)) r.set({ ...v, popup: { ...p, project: !p.project } })
      return
    }
    if (v.confirm) {
      if (k.name === "escape") { r.set({ ...v, confirm: undefined }); return }
      if (isEnter(k)) { const id = v.confirm; r.patch((c) => ({ ...c, confirm: undefined })); act(`Deleting ${id}`, (s) => client.deleteSavedRule(id, s), async () => { r.notify({ tone: "ok", text: `Deleted rule ${id}` }); await reload("rules") }, { clear: false, errPfx: "Delete failed: ", onCancel: () => void reload("rules") }) }
      return
    }
    if (v.kind === "diff") {
      if (v.busy) { if (k.name === "escape") r.cancel(); return }; if (k.name === "escape") { close(); return }
      const sc: Record<string, () => void> = { up: () => ui.diff?.line(-1), down: () => ui.diff?.line(1), pageup: () => ui.diff?.page(-1), pagedown: () => ui.diff?.page(1), home: () => ui.diff?.top(), end: () => ui.diff?.bottom() }
      if (sc[k.name]) { sc[k.name]!(); return }
      if (!k.ctrl && !k.meta) { const ids = viewIds(v); if (k.sequence === "n" || k.sequence === "]") r.set({ ...v, selected: stepId(ids, v.selected, 1) }); else if (k.sequence === "p" || k.sequence === "[") r.set({ ...v, selected: stepId(ids, v.selected, -1) }); else if (k.sequence === "r") loadDiff() }
      return
    }
    if (!v.busy && !v.filtering && v.screen === "detail" && (v.kind === "mcp" || v.kind === "skills")) {
      const page = v.kind === "mcp" ? 10 : Math.max(1, (process.stdout.rows || 24) - 8), max = v.kind === "mcp" ? Math.max(0, (store.state.mcpServers.find((x) => x.name === v.selected)?.tools?.length ?? 0) - 1) : Math.max(0, (store.state.skills.find((x) => x.name === v.selected) ? wrapBody(store.state.skills.find((x) => x.name === v.selected)!.content ?? "", Math.max(20, store.state.columns - 4)).length : 0) - page - 1)
      const cur = (v.kind === "mcp" ? v.toolIndex : v.scroll) ?? 0, d = ({ up: -1, down: 1, pageup: -page, pagedown: page, home: -cur, end: max - cur } as Record<string, number>)[k.name]
      if (d !== undefined) { const n = Math.max(0, Math.min(max, cur + d)); r.set(v.kind === "mcp" ? { ...v, toolIndex: n } : { ...v, scroll: n }); return }
    }
    const ids = viewIds(v)
    if (v.kind === "providers" && v.screen === "detail" && !v.busy && (k.name === "up" || k.name === "down")) { r.set({ ...v, model: stepId(ids, v.model, k.name === "up" ? -1 : 1) }); return }
    const nav = commonListKey(v, k, ids, { hasDetail: ["providers", "mcp", "skills", "bundles"].includes(v.kind), filterInDetail: v.kind === "providers", page: v.kind === "skills" ? Math.max(1, (process.stdout.rows || 24) - 8) : undefined })
    if (nav.type === "cancelBusy") { r.cancel(); return }; if (nav.type === "close") { close(); return }
    if (nav.type === "update") { const n = nav.view; r.set(v.kind === "providers" && v.screen !== n.screen ? settle({ ...n, ...(n.screen === "detail" ? { filter: "", filtering: false, model: undefined } : { model: undefined, test: undefined }) }) : v.kind === "mcp" && v.screen === "list" && n.screen === "detail" ? { ...n, toolIndex: 0 } : v.kind === "skills" && v.screen !== n.screen ? { ...n, scroll: 0 } : settle(n)); return }
    if (k.ctrl || k.meta || v.busy) { if (v.busy && k.sequence.length === 1) info(`Busy: ${v.busy.label} · Esc cancels`); return }
    const ch = k.sequence
    if (v.kind === "providers") {
      const p = store.state.providers.find((x) => x.id === v.selected)
      if (ch === "a") { if (!protocols.length) { info("The server has not listed its provider protocols yet · try again"); return }; const opts = protocols.map((x) => ({ id: x.kind, label: x.kind, detail: `${x.supportsOauth ? "OAuth · " : ""}${x.description ?? ""}` })), pre = (opts.find((o) => o.id === "openai") ?? opts[0])!; r.set({ ...v, notice: undefined, form: { kind: "addProvider", title: "Add provider", step: 0, existing: store.state.providers.map((x) => x.id), fields: [{ id: "name", label: "Name", kind: "text", value: "", placeholder: "letters, digits, - or _" }, { id: "protocol", label: "Protocol", kind: "choice", value: pre.id, options: opts }, { id: "baseUrl", label: "Base URL", kind: "text", value: "", placeholder: "https://api.example.com/v1" }, { id: "key", label: "API key", kind: "secret", value: "", masked: 0, optional: true, placeholder: "hidden · Enter skips" }] } }); return }
      if (!"kxrtmed".includes(ch) || ch.length !== 1) return; if (!p) { info("No provider selected · a adds one"); return }
      if (p.id === offlineProviderId && "kxrmed".includes(ch)) { info("hya is the built-in offline provider: no key, no model list to fetch or edit"); return }
      if (ch === "k") { r.set({ ...v, notice: undefined, form: { kind: "setKey", title: `API key · ${p.id}`, step: 0, provider: p.id, fields: [{ id: "key", label: "API key", kind: "secret", value: "", masked: 0, placeholder: "hidden · paste or type" }] } }); return }
      if (ch === "x") { if (p.keySource !== "saved" && p.keySource !== "oauth") info(`${p.id} has no saved key${p.keySource === "config" ? " (its key comes from models.toml)" : ""}`); else r.set({ ...v, notice: undefined, form: { kind: "confirm", title: "Confirm", step: 0, fields: [], action: "removeKey", provider: p.id, confirmText: `Remove the saved key of ${p.id}? · Enter removes · Esc cancels` } }); return }
      if (ch === "r") { act(`Fetching the models of ${p.id}`, (s) => client.refreshProvider(p.id, s), async (val) => { r.notify(discNotice(p.id, val.discovery) ?? { tone: "ok", text: `Refreshed ${p.id}` }); await reload("providers") }, { errPfx: `${p.id}: `, cancelText: "Refresh cancelled" }); return }
      if (v.screen !== "detail") { info("Enter opens the provider's models first"); return }
      if (ch === "m") { r.set({ ...v, notice: undefined, form: { kind: "addModel", title: `Add model · ${p.id}`, step: 0, provider: p.id, fields: [{ id: "modelId", label: "Model id", kind: "text", value: "", placeholder: "the id the provider serves" }, ...limitFields()] } }); return }
      const m = shownModels(store.state.models, p.id, v.filter).find((x) => x.id === v.model); if (!m) { info("No model selected · m adds one"); return }; const mid = localModelId(m)
      if (ch === "t") act(`Testing ${p.id}/${mid}`, (s) => client.testProviderModel(p.id, mid, s), (val) => r.patch((c) => ({ ...c, test: { ...val, provider: p.id, model: mid } })), { errPfx: `Test of ${p.id}/${mid} failed: `, cancelText: "Test cancelled" })
      else if (ch === "e") r.set({ ...v, notice: undefined, form: { kind: "editModel", title: `Edit model · ${p.id}/${mid}`, step: 0, provider: p.id, model: mid, fields: limitFields(m) } })
      else if (m.source !== "config" && m.source !== "override") info(`${mid} comes from the ${m.source || "remote"} list: it has no models.toml entry to delete`)
      else r.set({ ...v, notice: undefined, form: { kind: "confirm", title: "Confirm", step: 0, fields: [], action: "deleteModel", provider: p.id, model: mid, confirmText: `Delete the models.toml entry of ${mid}? · Enter deletes · Esc cancels` } })
    } else if (v.kind === "mcp") {
      if (ch === "r") { act("Refreshing", () => client.getMcpStatus(), (val) => { store.set("mcpServers", val); r.patch((c) => ({ ...settle(c), notice: { tone: "ok", text: "Refreshed" } })) }, { errPfx: "Refresh failed: " }); return }
      if (!"cxa".includes(ch) || ch.length !== 1) return; const srv = store.state.mcpServers.find((x) => x.name === v.selected); if (!srv) { info("No server selected"); return }
      if (ch === "a" && !srv.authRequired) { info(`${srv.name} does not need a login`); return }
      const meta = { c: [`Connecting ${srv.name}`, `Connected ${srv.name}`, "Connect"], x: [`Disconnecting ${srv.name}`, `Disconnected ${srv.name}`, "Disconnect"], a: [`Starting login for ${srv.name}`, "", "Login"] }[ch]!
      act<unknown>(meta[0]!, (s) => ch === "c" ? client.connectMcp(srv.name, s) : ch === "x" ? client.disconnectMcp(srv.name, s) : client.startMcpAuth(srv.name, s), async (val) => { if (ch !== "a") { await reload("mcp"); r.notify({ tone: "ok", text: meta[1]! }); return }; const url = (val as { authorizationUrl?: string }).authorizationUrl ?? ""; if (!url) r.notify({ tone: "error", text: "The server did not return an authorization URL" }); else r.patch((c) => ({ ...c, notice: copyText(url) ? undefined : { tone: "info", text: "Could not copy the URL: copy it by hand" }, auth: { server: srv.name, url, code: "" } })) }, { errPfx: `${meta[2]} failed: `, cancelText: "Cancelled" })
    } else if (v.kind === "skills") {
      if (ch === "r" && v.screen === "list") { act("Refreshing", (s) => readSkills(s).then(() => r.patch(settle)), () => r.notify({ tone: "ok", text: `Refreshed · ${plural(store.state.skills.length, "skill")}` }), { clear: false, errPfx: "Refresh failed: " }); return }
      if (!v.selected) { if (ch === "u" || ch === "y") info("No skill selected"); return }
      if (ch === "u") { close(); fillInput(`/skill:${v.selected} `); store.set("status", `/skill:${v.selected} · type the request, Enter sends`) }
      else if (ch === "y") { const sk = store.state.skills.find((x) => x.name === v.selected); if (!sk?.location || sk.location.startsWith("<")) info("Built-in skill has no file"); else r.notify(copyText(sk.location) ? { tone: "ok", text: `Copied ${sk.location}${store.state.serverLabel ? " (a path on the remote backend)" : ""}` } : { tone: "error", text: `This terminal does not accept OSC 52 copies · ${sk.location}` }) }
    } else if (v.kind === "bundles") {
      if (ch === "r") { runBundle("Refreshing", "Bundles refreshed", (s) => client.refreshBundles(s, store.state.selected?.id)); return }
      if (ch === "i") { r.set({ ...v, notice: undefined, popup: { kind: "install", step: "path", path: "" } }); return }
      if (!"xet".includes(ch) || ch.length !== 1) return; const row = bRows().find((x) => x.key === v.selected); if (!row) { info("No bundle selected"); return }; const b = row.bundle
      if (ch === "x") { if (!b.removable) info(`${b.id} ships with hya and cannot be uninstalled; e disables it`); else r.set({ ...v, notice: undefined, popup: { kind: "uninstall", key: row.key, bundleId: b.id, project: b.scope === "project" } }) }
      else if (ch === "e") { const en = b.enabled !== true; runBundle(`${en ? "Enabling" : "Disabling"} ${b.id}`, `${b.id} ${en ? "enabled" : "disabled"}`, async (s) => { await client.setBundleEnabled(b.id, en, s); if (b.components?.tui) savePreferences({ extensionEnabled: { ...(loadPreferences(preferencesPath(process.env)).preferences.extensionEnabled ?? {}), [extensionManager.enabledKey(b.id)]: en } }) }, { rebind: true }) }
      // Trust follows the loaded extension catalog by bundle ID; `b` is display-only listing metadata.
      else { const ext = extensionManager.list().find((e) => e.id === b.id); if (!ext) info(`${b.id} has no loaded TUI extension to trust`); else { const tr = !ext.jit; runBundle(`${tr ? "Trusting" : "Untrusting"} ${b.id}`, tr ? `${b.id} trusted: its TUI extension runs on the JIT (no VM memory cap)` : `${b.id} untrusted: its TUI extension runs in the VM`, () => setExtensionTrust(b.id, tr, savePreferences)) } }
    } else if (v.kind === "agents") {
      if (ch === "r") { act("Refreshing", () => client.listAgentModels(store.state.selected?.id), (val) => { store.set("agentModelRows", val); r.patch((c) => ({ ...settle(c), notice: { tone: "ok", text: "Refreshed" } })) }, { errPfx: "Refresh failed: " }); return }
      const row = store.state.agentModelRows.find((x) => x.agentId === v.selected); if (!row) { if (isEnter(k) || "mtc".includes(ch)) info("No agent selected"); return }
      const write = (label: string, call: (s: AbortSignal) => Promise<string>) => act(label, call, async (msg) => { r.notify({ tone: "ok", text: msg }); await reload("agents") }, { onCancel: () => void reload("agents") })
      const saveModel = (m?: AgentModelSelection) => row.configured ? write(`Saving ${row.agentId}'s model`, async (s) => { const sv = await client.saveAgentModelConfiguration(row.agentId, m, s), w = sv.configurationPath ? ` · saved to ${sv.configurationPath}` : ""; return m ? `${row.agentId} → ${m.providerId}/${m.modelId}${w}` : `Cleared ${row.agentId}'s configured model${w}` }) : write(m ? `Saving ${row.agentId}'s default` : `Clearing ${row.agentId}'s preference`, async (s) => { await client.setAgentModel(row.agentId, m, undefined, s); return m ? `${row.agentId} → ${m.providerId}/${m.modelId}` : `Cleared ${row.agentId}'s preference` })
      if (isEnter(k)) { const sec = agentSec(row); if (sec === "primary") void selectAgent(row.agentId).then(close, (e) => r.notify({ tone: "error", text: errorText(e) })); else info(`${row.agentId} is a ${sec === "system" ? "system agent" : "child agent"}; only primary agents run a session`) }
      else if (ch === "m") openPicker({ title: `Model · ${row.agentId}'s default`, rows: modelRows(store.state.models, agentRef(row)), hint: "Enter picks · Esc cancels", onSelect: (s) => { const [pid, mid] = s.id.split(/\/(.+)/, 2); if (pid && mid) saveModel({ providerId: pid, modelId: mid }) } })
      else if (ch === "t") openPicker({ title: `Thinking effort · ${row.agentId}'s default`, rows: effortRows(store.state.models.find((m) => m.id === agentRef(row)), row.effortSource === "AGENT_EFFORT_SOURCE_PREFERENCE" ? row.effort : undefined, row.effort || "default"), hint: "Enter picks · Esc cancels", onSelect: (s) => { const e = s.id === "default" ? "" : s.id; write(`Saving ${row.agentId}'s effort`, async (sig) => { await client.setAgentEffort(row.agentId, e, sig); return e ? `${row.agentId} effort → ${e}` : `Cleared ${row.agentId}'s effort` }) } })
      else if (ch === "c") { if (row.configured) info(`${row.agentId}'s model is pinned in ${row.configurationPath || "its configuration"}; m changes it`); else if (!row.preference?.providerId) info(`${row.agentId} has no remembered preference`); else saveModel(undefined) }
    } else if (v.kind === "rules") {
      if (ch === "r") { act("Refreshing", () => reload("rules"), () => r.notify({ tone: "ok", text: "Refreshed" }), { clear: false, errPfx: "Refresh failed: " }); return }
      if (ch === "d") { const row = shownRules(v, store.state.savedRules).find((x) => ruleRowId(x) === v.selected); if (!row) { info("No rule selected"); return }; if ("session" in row) act("Revoking grant", (s) => client.revokeSessionGrant(row.session, row.id, s), (val) => { grantRead++; r.patch((c) => settle({ ...c, grants: c.grants?.filter((x) => x.id !== row.id), notice: { tone: "ok", text: val.revoked ? "Revoked grant" : "Grant already inactive" } })); grantsChanged(row.session) }, { clear: false, errPfx: "Revoke failed: ", onCancel: () => grantsChanged(row.session) }); else r.set({ ...v, notice: undefined, confirm: row.id }) }
    }
  }
  function paste(text: string) {
    const v = r.get(); if (!v || v.busy) return
    if (v.form) { const f = v.form.fields[v.form.step]; if (!f || f.kind === "choice") return; if (f.kind === "secret") { secret.append(text); r.set({ ...v, form: setMask(v.form, secret.length) }); return }; let c = text.replace(/\x1b\[[0-9;]*[A-Za-z]/g, "").replace(/[\r\n\t]+/g, "").replace(/[\x00-\x1f\x7f]/g, ""); if (f.kind === "number") c = c.replace(/[^0-9]/g, ""); if (c) r.set({ ...v, form: setField(v.form, f.value + c) }) }
    else if (v.filtering) r.set(settle({ ...v, filter: v.filter + text.replace(/[\r\n]+/g, "") }))
  }
  const grantsChanged = (s?: string) => { const open = r.get()?.grantSession; if (open && (!s || s === open)) reloadGrants.schedule() }
  return { open, close, key, paste, grantsChanged, dispose: close }
}

const BusyLine = (props: { busy: ViewBusy }) => { const frame = useSpinner(), [now, setNow] = createSignal(Date.now()), t = setInterval(() => setNow(Date.now()), 1000); onCleanup(() => clearInterval(t)); return <text height={1} flexShrink={0} wrapMode="none"><span style={{ fg: colors.activity }}>{frame()}</span><span style={{ fg: colors.fg }}>{` ${props.busy.label}… ${Math.max(0, Math.floor((now() - props.busy.startedAt) / 1000))}s`}</span><span style={{ fg: colors.muted }}>{" · Esc cancels"}</span></text> }
interface ShellProps { owner: string; title: string; header?: string; subHeader?: string; headerExtra?: JSX.Element; rows?: readonly ListDetailRow[]; highlighted?: string; visible?: number; empty?: string; body?: JSX.Element; rowPrefixPad?: string; aboveBusy?: JSX.Element; hideBusy?: boolean; busy?: ViewBusy; notice?: ViewNotice; filter?: string; filtering?: boolean; hint: string; overlay?: JSX.Element }
function ListDetailShell(input: { spec: () => ShellProps }) {
  const { store, ui } = useApp(), size = useTerminalDimensions(), p = () => input.spec()
  const shown = () => { const all = p().rows ?? [], at = Math.max(0, all.findIndex((r) => !r.divider && r.id === p().highlighted)), w = pickerWindow(all.length, at, p().visible ?? Math.max(3, size().height - 10)); return all.slice(w.start, w.end) }
  return (
    <>
      <box position="absolute" top={0} left={0} width="100%" height="100%" zIndex={50} border paddingX={1} flexDirection="column" borderColor={keyboardOwner(store.state, ui.command?.active() ?? false) === p().owner ? colors.focus : colors.border} titleColor={colors.heading} title={p().title} backgroundColor={colors.bg}>
        <Show when={p().header !== undefined}><text height={1} flexShrink={0} wrapMode="none" fg={colors.fg}>{p().header}</text></Show>{p().headerExtra}
        <Show when={p().subHeader !== undefined}><text height={1} flexShrink={0} wrapMode="none" fg={colors.muted}>{p().subHeader}</text></Show>
        <box flexGrow={1} flexDirection="column"><Show when={p().body} fallback={<><For each={shown()}>{(r) => r.divider ? <text height={1} wrapMode="none" fg={colors.muted}>{r.text}</text> : <text height={1} wrapMode="none"><span style={{ fg: colors.focus }}>{r.id === p().highlighted ? (p().rowPrefixPad ? "▸" : "▸ ") : (p().rowPrefixPad ? " " : "  ")}</span><Show when={p().rowPrefixPad !== undefined}><span style={{ fg: colors.fg }}>{r.badge ?? p().rowPrefixPad}</span></Show><span style={{ fg: r.id === p().highlighted ? colors.focus : r.muted ? colors.muted : colors.fg }}>{r.text}</span></text>}</For><Show when={(p().rows?.length ?? 0) === 0 && p().empty}><text height={1} wrapMode="none" fg={colors.muted}>{`${p().rowPrefixPad ? "   " : "  "}${p().empty}`}</text></Show></>}>{p().body}</Show></box>
        {p().aboveBusy}<Show when={!p().hideBusy && p().busy}>{(b) => <BusyLine busy={b()} />}</Show>
        <Show when={p().notice}>{(n) => <text width="100%" flexShrink={0} wrapMode="word" fg={n().tone === "error" ? colors.error : n().tone === "ok" ? colors.success : colors.fg}>{n().text}</text>}</Show>
        <Show when={p().filtering || p().filter}><text height={1} flexShrink={0} wrapMode="none"><span style={{ fg: colors.muted }}>Filter </span><span style={{ fg: colors.fg }}>{p().filter}</span><span style={{ fg: colors.focus }}>{p().filtering ? "▏" : ""}</span></text></Show>
        <text width="100%" flexShrink={0} wrapMode="word" fg={colors.muted}>{p().hint}</text>
      </box>
      {p().overlay}
    </>
  )
}

const diffTone = (t: Tone) => t === "add" ? diffColors.add : t === "remove" ? diffColors.remove : t === "hunk" ? diffColors.hunk : t === "error" ? colors.error : diffColors.context
const testText = (t: ProviderTestResult) => t.ok ? [`✓ ${t.provider}/${t.model} replied`, `${Number(t.latencyMs ?? 0)} ms`, t.finishReason ? `finish ${t.finishReason}` : "", (t.text ?? "").replace(/\s+/g, " ").trim() ? `"${truncate((t.text ?? "").replace(/\s+/g, " ").trim(), 40)}"` : "empty reply"].filter(Boolean).join(" · ") : `✗ ${t.provider}/${t.model} failed · ${Number(t.latencyMs ?? 0)} ms · ${[t.errorCode, t.errorMessage].filter(Boolean).join(": ") || "no reply"}`

export function ActiveViewOverlay() {
  const { store, ui } = useApp(), size = useTerminalDimensions(); let diffScroll: ScrollBoxRenderable | undefined
  ui.diff = { line: (d) => diffScroll?.scrollBy(d), page: (d) => diffScroll?.scrollBy(d * pageStep(diffScroll.viewport.height)), top: () => { if (diffScroll) diffScroll.scrollTop = 0 }, bottom: () => { if (diffScroll) diffScroll.scrollTop = diffScroll.scrollHeight } }
  onCleanup(() => { ui.diff = undefined })
  return (
    <Show when={store.state.activeView}>{(v: () => ActiveView) => {
      const cw = () => Math.max(20, size().width - 4), lw = () => Math.max(18, cw() - 2), det = () => v().screen === "detail"
      if (v().kind === "diff") {
        const fw = () => Math.min(36, Math.max(16, Math.floor(size().width * 0.28))), fs = () => v().files ?? [], cur = () => fs().find((f) => f.path === v().selected), win = () => pickerWindow(fs().length, Math.max(0, fs().findIndex((f) => f.path === v().selected)), Math.max(1, size().height - 7))
        return (
          <box position="absolute" top={0} left={0} width="100%" height="100%" zIndex={50} border flexDirection="row" borderColor={keyboardOwner(store.state, ui.command?.active() ?? false) === "diff" ? colors.focus : colors.border} titleColor={colors.heading} title={cur() ? `Diff › ${cur()!.path}` : "Diff"} backgroundColor={colors.bg}>
            <box width={fw()} flexShrink={0} flexDirection="column" border={["right"]} borderColor={colors.border} paddingX={1}><text height={1} wrapMode="none" fg={colors.heading}>{`Files (${fs().length})`}</text><For each={fs().slice(win().start, win().end)}>{(f) => { const selected = () => f.path === v().selected; const rowText = () => { const l = `${selected() ? "▸ " : "  "}${f.path}`, c = `+${f.additions} -${f.deletions}`; return truncate(`${l}${" ".repeat(Math.max(1, fw() - 2 - Bun.stringWidth(l) - Bun.stringWidth(c)))}${c}`, fw() - 2) }; return <text height={1} wrapMode="none" fg={selected() ? colors.focus : colors.fg}>{rowText()}</text> }}</For><Show when={!fs().length}><text height={1} wrapMode="none" fg={colors.muted}>{store.state.gitBranch ? "No changes" : "Not a git repository"}</text></Show></box>
            <box flexGrow={1} flexDirection="column" paddingX={1}><scrollbox ref={(el: ScrollBoxRenderable) => (diffScroll = el)} width="100%" flexGrow={1}><For each={cur()?.lines ?? []}>{(l) => <text width="100%" wrapMode="none" fg={diffTone(l.tone)}>{l.text || " "}</text>}</For></scrollbox><Show when={v().busy}>{(b) => <BusyLine busy={b()} />}</Show><text height={1} wrapMode="none" fg={v().notice?.tone === "error" ? colors.error : colors.muted}>{v().busy ? `${v().busy!.label}… · Esc cancels` : v().notice ? v().notice!.text : "↑↓ scroll · n/p file · r reload · Esc close"}</text></box>
          </box>
        )
      }
      const baseHint = (l: string, d?: string) => v().busy ? `${v().busy!.label}… · Esc cancels` : v().filtering ? "Type to filter · Enter keeps · Esc clears" : det() && d ? d : l
      const spec = (): ShellProps => {
        const cur = v(), k = cur.kind, common = { owner: k, highlighted: cur.selected, busy: cur.busy, notice: cur.notice, filter: cur.filter, filtering: cur.filtering }
        if (k === "providers") {
          const p = store.state.providers.find((x) => x.id === cur.selected), mw = Math.min(40, Math.max(10, lw() - 52)), fHint = (f: FormState) => f.kind === "confirm" ? "Enter confirms · Esc cancels" : `${f.fields[f.step]?.kind === "choice" ? `↑↓ or 1-${f.fields[f.step]?.options?.length ?? 1} choose · ` : f.fields[f.step]?.kind === "secret" ? "Type or paste key (hidden) · " : ""}${f.step + 1 >= f.fields.length ? (f.kind === "addProvider" ? "Enter adds" : "Enter saves") : "Enter next"} · Esc cancels`
          return {
            ...common, title: det() ? `Providers › ${cur.selected ?? ""}` : "Providers", highlighted: det() ? cur.model : cur.selected, visible: Math.max(3, size().height - 11), hideBusy: Boolean(cur.form),
            header: det() ? (p ? [p.id, p.kind || "offline", p.baseUrl, keySourceText(p.keySource), authText(p.auth), plural(Number(p.modelCount ?? 0), "model")].filter(Boolean).join(" · ") : cur.selected ?? "") : `${store.state.providers.filter((x) => x.id !== offlineProviderId).length} configured · changes apply at once, no restart`,
            subHeader: `  ${det() ? truncate(`${viewCell("MODEL", mw)} ${viewCell("NAME", 16)} ${viewCell("SOURCE", 8)} ${viewCell("CTX / OUT", 13)} REASONING`, lw()) : truncate(`${viewCell("PROVIDER", 16)} ${viewCell("PROTOCOL", 16)} ${viewCell("KEY", 10)} ${viewCell("STATUS", 13)} MODELS`, lw())}`,
            rows: det() ? shownModels(store.state.models, cur.selected, cur.filter).map((m) => ({ id: m.id, text: truncate(`${viewCell(localModelId(m), mw)} ${viewCell(m.displayName && m.displayName !== localModelId(m) ? m.displayName : "", 16)} ${viewCell(m.source || "—", 8)} ${viewCell(`${tokCount(m.contextLimit)} / ${tokCount(m.outputLimit)}`, 13)} ${m.reasoning ? "reasoning" : ""}`.trimEnd(), lw()) })) : shownProviders(store.state.providers, cur.filter).map((x) => ({ id: x.id, text: truncate(`${viewCell(x.id, 16)} ${viewCell(x.id === offlineProviderId && !x.kind ? "offline" : (x.kind || "—"), 16)} ${viewCell(keySourceText(x.keySource), 10)} ${viewCell(authText(x.auth), 13)} ${plural(Number(x.modelCount ?? 0), "model")}`.trimEnd(), lw()), muted: x.id === offlineProviderId && !x.kind })),
            empty: det() ? (cur.filter ? "No model matches the filter" : "No models · r fetches the list · m adds one by hand") : (cur.filter ? "No provider matches the filter" : "No providers yet · a adds one"),
            aboveBusy: <Show when={det() && cur.test}>{(t) => <text height={1} wrapMode="none" fg={t().ok ? colors.success : colors.error}>{testText(t())}</text>}</Show>,
            hint: baseHint("↑↓ move · Enter open · a add · k key · x remove key · r refresh · / filter · Esc close", "↑↓ move · t test · m add model · e edit · d delete override · k key · r refresh · / filter · Esc back"),
            overlay: <Show when={cur.form}>{(f) => { const w = Math.max(30, Math.min(76, size().width - 4)); return <box position="absolute" top={3} left={Math.max(0, Math.floor((size().width - w) / 2))} width={w} zIndex={60} border paddingX={1} flexDirection="column" borderColor={keyboardOwner(store.state, ui.command?.active() ?? false) === "providerForm" ? colors.focus : colors.border} titleColor={colors.heading} title={f().kind === "addProvider" || f().kind === "addModel" ? `${f().title} · ${f().step + 1}/${f().fields.length}` : f().title} backgroundColor={colors.panel}><Show when={f().kind !== "confirm"} fallback={<text width="100%" wrapMode="word" fg={colors.fg}>{f().confirmText ?? ""}</text>}><For each={f().fields}>{(fld, i) => { const st = () => i() < f().step ? "done" : i() === f().step ? "current" : "later", shown = () => fld.kind === "secret" ? "•".repeat(fld.masked ?? 0) : fld.kind === "choice" ? (fld.options?.find((o) => o.id === fld.value)?.label ?? fld.value) : fld.value; return <><text height={1} wrapMode="none"><span style={{ fg: st() === "current" ? colors.focus : colors.muted }}>{`${st() === "current" ? "▸" : " "} ${fld.label.padEnd(14)}`}</span><Show when={st() !== "later"}><span style={{ fg: colors.fg }}>{shown() || (fld.kind === "secret" && st() === "done" ? "(none)" : "")}</span></Show><Show when={st() === "current" && fld.kind !== "choice"}><span style={{ fg: colors.focus }}>▏</span><span style={{ fg: colors.muted }}>{shown() ? "" : ` ${fld.placeholder ?? ""}`}</span></Show></text><Show when={st() === "current" && fld.kind === "choice"}><For each={fld.options ?? []}>{(o, oi) => <text height={1} wrapMode="none"><span style={{ fg: o.id === fld.value ? colors.focus : colors.fg }}>{`    ${o.id === fld.value ? "●" : "○"} ${oi() + 1}. ${o.label.padEnd(16)}`}</span><span style={{ fg: colors.muted }}>{o.detail ?? ""}</span></text>}</For></Show></> }}</For></Show><Show when={f().error}><text width="100%" wrapMode="word" fg={colors.error}>{`✗ ${f().error}`}</text></Show><Show when={cur.busy} fallback={<text width="100%" wrapMode="word" fg={colors.muted}>{fHint(f())}</text>}>{(b) => <BusyLine busy={b()} />}</Show></box> }}</Show>,
          }
        }
        if (k === "mcp") {
          const srv = store.state.mcpServers.find((x) => x.name === cur.selected), tools = srv?.tools ?? [], tw = pickerWindow(tools.length, cur.toolIndex ?? 0, Math.max(1, size().height - 9))
          return {
            ...common, title: det() ? `MCP › ${cur.selected ?? ""}` : "MCP servers", hideBusy: Boolean(cur.auth),
            header: det() ? (srv ? `${srv.name} · ${serverStateText(srv.state)}` : "") : plural(store.state.mcpServers.length, "configured server"),
            subHeader: det() ? undefined : `  ${truncate(`${viewCell("SERVER", 20)} ${viewCell("STATE", 14)} ${viewCell("TOOLS", 10)} ${viewCell("AUTH", 14)} ERROR`, lw())}`,
            rows: det() ? undefined : shownServers(store.state.mcpServers, cur.filter).map((s) => ({ id: s.name, text: truncate(`${viewCell(s.name, 20)} ${viewCell(serverStateText(s.state), 14)} ${viewCell(plural(s.tools?.length ?? 0, "tool"), 10)} ${viewCell(s.authRequired ? "auth required" : "", 14)} ${s.error || ""}`.trimEnd(), lw()) })),
            empty: cur.filter ? "No server matches the filter" : "No MCP servers configured",
            body: det() ? <><For each={tools.slice(tw.start, tw.end).map((t, i) => ({ t, at: tw.start + i }))}>{(x) => <text height={1} wrapMode="none"><span style={{ fg: colors.focus }}>{x.at === (cur.toolIndex ?? 0) ? "▸ " : "  "}</span><span style={{ fg: x.at === (cur.toolIndex ?? 0) ? colors.focus : colors.fg }}>{x.t.startsWith(`mcp__${cur.selected ?? ""}__`) ? x.t.slice((cur.selected ?? "").length + 7) : x.t}</span></text>}</For><Show when={!tools.length}><text height={1} wrapMode="none" fg={colors.muted}>{"  No tools"}</text></Show></> : undefined,
            aboveBusy: <Show when={cur.auth}>{(a) => <box flexDirection="column" flexShrink={0}><text width="100%" wrapMode="word" fg={colors.link} attributes={TextAttributes.UNDERLINE}>{`Open ${a().url} (copied to the clipboard)`}</text><text height={1} wrapMode="none"><span style={{ fg: colors.muted }}>Code </span><span style={{ fg: colors.fg }}>{a().code}</span><span style={{ fg: colors.focus }}>▏</span></text></box>}</Show>,
            hint: cur.auth ? (cur.auth.code ? "Enter completes the login · Esc cancels" : "Type the callback code · Esc cancels") : baseHint("↑↓ move · Enter tools · c connect · x disconnect · a auth · r refresh · / filter · Esc close", "↑↓ move · c connect · x disconnect · a auth · r refresh · Esc back"),
          }
        }
        if (k === "skills") {
          const sks = store.state.skills, sk = sks.find((x) => x.name === cur.selected), nw = Math.max(12, Math.min(28, Math.max(0, ...sks.map((s) => Bun.stringWidth(s.name))))), body = wrapBody(sk?.content ?? "", cw()), vis = Math.max(1, size().height - 9 - wrapLineCount(sk?.description ?? "", cw())), st = Math.max(0, Math.min(cur.scroll ?? 0, Math.max(0, body.length - vis)))
          return {
            ...common, title: det() ? `Skills › ${cur.selected ?? ""}` : "Skills",
            header: det() ? undefined : `${plural(sks.length, "skill")}${store.state.skillDiagnostics.length ? ` · ${plural(store.state.skillDiagnostics.length, "warning")}` : ""} · ${store.state.projects.find((p) => p.id === store.state.activeProjectId)?.name ?? store.state.selected?.workdir ?? "global"}`,
            headerExtra: det() ? undefined : <For each={store.state.skillDiagnostics.slice(0, 3)}>{(d) => <text height={1} flexShrink={0} wrapMode="none" fg={colors.warning}>{`! ${d.message}`}</text>}</For>,
            subHeader: det() ? undefined : `  ${truncate(`${viewCell("SKILL", nw)} ${lw() >= 60 ? `${viewCell("SOURCE", 8)} ` : ""}DESCRIPTION`, lw())}`,
            rows: det() ? undefined : skillLinesGrouped(sks, cur.filter).map((l, i) => l.kind === "divider" ? { id: `div:${i}`, text: groupRule(l.title, cw()), divider: true } : { id: l.skill.name, text: truncate(`${viewCell(l.skill.name, nw)} ${lw() >= 60 ? `${viewCell(skillGroup(l.skill).split(" ")[0] || "builtin", 8)} ` : ""}${l.skill.description ?? ""}`.trimEnd(), lw()) }),
            empty: cur.filter ? "No skill matches the filter" : "No skills · add .hya/skills/<name>/SKILL.md",
            body: det() && sk ? <><text height={1} wrapMode="none"><b style={{ fg: colors.heading }}>{sk.name}</b><span style={{ fg: colors.muted }}>{` · ${skillGroup(sk).split(" ")[0] || "builtin"}`}</span></text><text height={1} wrapMode="none" fg={colors.muted}>{!sk.location || sk.location === "<built-in>" ? "<built-in> (hya/core-skills)" : sk.location}</text><text width="100%" wrapMode="word" fg={colors.fg}>{sk.description ?? ""}</text><text height={1} wrapMode="none" fg={colors.border}>{"─".repeat(cw())}</text><box flexGrow={1} flexDirection="column"><For each={body.slice(st, st + vis)}>{(l) => <text height={1} wrapMode="none" fg={colors.fg}>{l || " "}</text>}</For></box></> : undefined,
            hint: baseHint("↑↓ move · Enter details · u use · y copy path · r refresh · / filter · Esc close", "↑↓ PgUp PgDn scroll · u use · y copy path · Esc back"),
          }
        }
        if (k === "bundles") {
          const all = bundleRows(store.state.bundles, extensionManager.list()), sel = all.find((x) => x.key === cur.selected), p = cur.popup
          const popLines = !p ? [] : p.kind === "uninstall" ? [`Uninstall ${p.bundleId}${p.project ? " from the project" : ""}? Enter confirms`] : p.step === "path" ? [`Package (.hyabundle) path: ${p.path}▏`, ...(p.error ? [p.error] : [])] : [`Install ${p.path}`, `Scope: ${p.project ? "user   [project]" : "[user]   project"}`]
          const detLines = sel ? (() => { const b = sel.bundle, c = b.components ?? {}, ls = (l: string, xs?: readonly string[]) => xs?.length ? [`${l}: ${xs.join(", ")}`] : []; return [`${b.id} ${b.version ?? ""} · ${b.scope ?? "—"} · ${b.state ?? ""}`, ...(b.description ? [b.description] : []), ...(b.error ? [`Error: ${b.error}`] : []), ...ls("Agents", c.agents), ...ls("Skills", c.skills), ...ls("Tools", c.tools), ...ls("MCP servers", c.mcpServers), ...ls("APIs", c.apis), `TUI extension: ${bundleExtText(sel)}`, b.removable ? "Removable: yes" : "Removable: no (ships with hya)"] })() : []
          return {
            ...common, title: det() ? `Bundles › ${sel?.bundle.id ?? ""}` : "Bundles", hideBusy: Boolean(p),
            header: det() ? undefined : `${plural(all.length, "bundle")} · ${all.filter((x) => x.bundle.enabled).length} enabled · ${all.filter((x) => x.bundle.components?.tui).length} with a TUI extension`,
            subHeader: det() ? undefined : `  ${truncate(`${viewCell("BUNDLE", 30)} ${viewCell("VERSION", 9)} ${viewCell("SCOPE", 11)} ${viewCell("STATE", 9)} ${viewCell("TUI", 12)} CONTENTS`, lw())}`,
            rows: det() ? undefined : shownBundles(all, cur.filter).map((r) => ({ id: r.key, text: truncate(`${viewCell(r.bundle.id, 30)} ${viewCell(r.bundle.version ?? "", 9)} ${viewCell(r.bundle.scope === "first_party" ? "first-party" : (r.bundle.scope ?? "—"), 11)} ${viewCell(r.bundle.state ?? "", 9)} ${viewCell(bundleExtText(r), 12)} ${bundleContents(r.bundle)}`.trimEnd(), lw()), muted: r.bundle.state !== "active" })),
            empty: cur.filter ? "No bundle matches the filter" : "No bundles", body: det() ? <For each={detLines.map((l) => truncate(l, lw()))}>{(l) => <text height={1} wrapMode="none" fg={colors.fg}>{l}</text>}</For> : undefined,
            aboveBusy: <Show when={p}><box flexDirection="column" flexShrink={0}><For each={popLines}>{(l) => <text width="100%" wrapMode="word" fg={colors.fg}>{l}</text>}</For></box></Show>,
            hint: !p ? baseHint("↑↓ move · Enter details · i install · x uninstall · e enable/disable · t trust · r refresh · / filter · Esc close", "↑↓ move · i install · x uninstall · e enable/disable · t trust · r refresh · Esc back") : p.kind === "uninstall" ? "Enter uninstalls · Esc cancels" : p.step === "path" ? "Type the package path · Enter next · Esc cancels" : "u user · p project · Enter installs · Esc cancels",
          }
        }
        if (k === "agents") {
          const ag = store.state.selected?.agent ?? store.state.pendingAgent, mw = Math.max(12, Math.min(28, lw() - 55))
          return {
            ...common, title: "Agents", header: `${plural(store.state.agentModelRows.length, "agent")} · ● runs this session`, rowPrefixPad: "  ", empty: cur.filter ? "No agent matches the filter" : "No agents",
            subHeader: `   ${truncate(`${viewCell("AGENT", 28)} ${viewCell("EFFECTIVE MODEL", mw)} ${viewCell("SOURCE", 11)} EFFORT`, lw())}`,
            rows: agentLinesGrouped(store.state.agentModelRows, cur.filter).map((l, i) => l.kind === "divider" ? { id: `div:${i}`, text: groupRule(l.title, lw() + 3), divider: true } : { id: l.row.agentId, badge: l.row.agentId === ag ? "● " : "  ", text: truncate(`${viewCell(l.row.agentId, 28)} ${viewCell(agentRef(l.row), mw)} ${viewCell(({ SESSION: "session", CONFIGURED: "configured", REMEMBERED: "remembered", DEFAULT: "default" }[(l.row.source ?? "").replace(/^AGENT_MODEL_SOURCE_/, "")] ?? "—"), 11)} ${l.row.effort || "default"}`.trimEnd(), lw()) }),
            hint: baseHint("↑↓ move · Enter select · m model · t effort · c clear · r refresh · / filter · Esc close"),
          }
        }
        const conf = store.state.savedRules.find((x) => x.id === cur.confirm)
        return {
          ...common, title: "Saved Rules", header: `${store.state.savedRules.length} saved rules · ${cur.grants?.length ?? 0} active grants`,
          subHeader: `  ${truncate(`${viewCell("BUCKET", 6)} ${viewCell("SCOPE", 12)} ${viewCell("RULE", Math.max(8, lw() - 33))} · SAVED`, lw())}`,
          rows: shownRules(cur, store.state.savedRules).map((x) => ({ id: ruleRowId(x), text: "session" in x ? grantLine(x) : truncate(`${viewCell(ruleBucket(x), 6)} ${viewCell(ruleProj(x, store.state.projects), 12)} ${viewCell(ruleText(x), Math.max(8, lw() - 33))} · ${relativeTime(x.timeCreated) ? `${relativeTime(x.timeCreated)} ago` : "—"}`, lw()) })),
          empty: cur.filter ? "No rule or grant matches the filter" : "No permission rules or active grants",
          aboveBusy: <Show when={conf}>{(x) => <text width="100%" wrapMode="word" fg={colors.warning}>{`Delete ${x().tool || "*"} ${x().pattern || "*"}? Enter confirms · Esc cancels`}</text>}</Show>,
          hint: cur.confirm && !cur.busy ? "Enter deletes · Esc cancels" : baseHint("↑↓ move · d delete/revoke · r refresh · / filter · Esc close"),
        }
      }
      return <ListDetailShell spec={spec} />
    }}</Show>
  )
}
