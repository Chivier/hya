import catalog from "./operations.json"
import type { TextareaAction } from "@opentui/core"
import { answerPrompt, revertReadOnlyStatus, startupInput, type StructureControl, type SwitchableComponent } from "./app/controller"
import { HttpError, parseApiCommand, type CommandSummary, type HyaClient, type SessionInfo, type UpdateBundlesMode } from "./client"
import { copyNotice } from "./composer/input"
import { dropLastGrapheme, limitGraphemes } from "./composer/text"
import { switchableComponents, loadPreferences, preferencesPath, type TuiPreferences } from "./config/tuiConfig"
import { extensionManager } from "./extensions/manager"
import { sandboxPolicies, type SandboxPolicy } from "./extensions/sandbox"
import { activeInheritedBindingRows, bindingScopes, bindingSettings, composerKeyBindings, customKeybindings, findBindingSetting, inheritedBindingRows, isKeyOverridden, keyBindings, parseShortcut, sameShortcut, setCustomKeybindings, validateCustomKeybindings, type BindingSetting, type CommandBindingScope, type ComposerKeyBinding, type CustomKeybindings, type KeyAction } from "./keys"
import { bubblePane, closePane, defaultPaneLayout, insertPane, isSelectablePane, layoutBreakpoints, movePane, movePaneFocus, openLayoutPane, paneKinds, paneLeaves, parseSwitch, projectsSidebarVisible, resizePane, rotatePaneFocus, setPaneKind, sidebarTooNarrowNotice, sidebarVisible, splitPane, visiblePaneLayout, wrapPane, type LayoutDirection, type PaneDirection, type PaneKind, type PaneLayout, type Rect } from "./state/panes"
import { type AppStore, type BackendInfo, formatUpdateProgress, lastReplyText, transcriptViews, canonicalMode, currentModel, effectiveMode, effortRows, forkSourceText, isKnownEffort, modelBaseReference, modelReference, modelRows, modeRows, relativeTime, reloadAllTargets, reloadSummary, reloadTargetDescriptions, reloadTargets, sessionCostText, sessionNumbers, sessionRows, sessionTree, startupLines, strategyText, stripTerminalControls, thinkingEffortLabel, truncate, webTabBackgroundNotice, type PickerAction, type PickerRow, type PickerSpec, type ReloadOutcome, type ReloadTarget } from "./state/store"
import { autoThemeFor, autoThemeSetting, resolveThemeSetting, setTheme, setThemeSetting, terminalThemeMode, themeSetting, themes, type ThemeDefinition } from "./theme"
import { defaultModelRef, invalidEffortSuffix, viewKeyHelp } from "./views/views"

type ApiOp = { method: string; path: string; operationId: string; streaming: boolean }
const apiList = catalog as ApiOp[]
export const operations = () => apiList.map((o) => `${o.method.padEnd(6)} ${o.path}  ${o.operationId}${o.streaming ? " [stream]" : ""}`).sort().join("\n")
export const apiOperationNames = apiList.map((o) => `${o.method} ${o.path}`)
export const brief = (v: unknown) => { const s = JSON.stringify(v, null, 2) ?? "null"; return s.length > 20_000 ? `${s.slice(0, 20_000)}\n… output truncated` : s }

export interface CompletionContext { panes?: { id: string; kind: string }[]; layoutContainers?: { id: string; children: string[]; removable: boolean }[]; backendCommands: string[]; models: string[]; sessions: { id: string; title?: string }[]; interactions: string[]; agents: string[]; apiOperations: string[]; permissionModes?: string[]; webTab?: boolean; presets?: string[]; extensionCommands?: string[] }
export class SecretEntry {
  private value = ""
  get mask() { return "•".repeat(this.value.length) }
  get length() { return this.value.length }
  append(text: string) { this.value = limitGraphemes(this.value + text.replace(/[\r\n\x00-\x1f\x7f]/g, ""), 4096) }
  backspace() { this.value = dropLastGrapheme(this.value) }
  take() { const r = this.value.trim(); this.value = ""; return r }
  peek() { return this.value.trim() }
  clear() { this.value = "" }
}

export type ReloadOptions = { force?: boolean; binary?: boolean; full?: boolean }
export type AppActions = { reviewPending(): Promise<void>; refresh(): Promise<void>; refreshMessages(): Promise<void>; openSession(id: string): Promise<boolean>; newSession(agent?: string, model?: string): Promise<void>; newTemporarySession(agent?: string, model?: string): Promise<void>; switchProject(id: string): Promise<boolean>; refreshProjects(): Promise<void>; openProviders(): void; openDiff(): void; openMcp(): void; openBundles(): void; openRules(): void; openAgents(): void; openSkills(filter?: string): void; openProjectOverlay(): void; scheduleRefresh(): void; sessionUsed(id: string): void; cancelTurn(): Promise<void>; quit(mode: "archive" | "background"): void; resume(id?: string): Promise<void>; openPicker(spec: PickerSpec): void; openHelp(): void; projectTrust(args: readonly string[]): Promise<void>; requestPermissionMode(mode: string): Promise<void>; savePreferences(patch: Partial<TuiPreferences>): void; loadPaneLayout(): { layout: PaneLayout; path: string }; structure?: StructureControl; expandChip?(index?: number): boolean; pasteClipboard?(raw: boolean): Promise<boolean>; paneBounds?(): ReadonlyMap<string, Rect>; copyText(text: string): boolean; openEditor(): Promise<void> | void; undo(): Promise<void>; reload(targets: readonly ReloadTarget[], opts?: ReloadOptions): Promise<ReloadOutcome[]>; sendPrompt?(text: string): Promise<void>; redo(): Promise<void>; fork(): void; reconnect(): Promise<void>; connectRemote(args: readonly string[]): Promise<void>; disconnectRemote(): Promise<void>; deleteSession(id: string): Promise<void> }
export type CommandContext = { store: AppStore; client: HyaClient; actions: AppActions; registry?: CommandRegistry }
export type CommandInvocation = { name: string; args: string[]; argumentsText: string; text: string }
export type ArgumentPosition = { words: string[]; current: string; head: string }
export type Completion = string | { replacement: string; label: string }
export type CommandSpec = { name: string; description: string; argumentHint?: string; terminalOnly?: boolean; complete?(pos: ArgumentPosition, ctx: CompletionContext, reg?: CommandRegistry): Completion[]; run(ctx: CommandContext, inv: CommandInvocation): Promise<void> | void }
export type CommandEntry = { name: string; description: string; argumentHint?: string; source: "local" | "command" | "skill" | "extension"; scope?: string }
export type CommandSuggestion = { label: string; replacement: string; kind: "command" | "argument"; runOnEnter: boolean }

export const commandSuggestionLimit = 12, skillCommandPrefix = "skill:"
export const requiresArgument = (hint?: string) => hint !== undefined && !hint.startsWith("["), looksLikePath = (name: string) => /^\/[^/\s]*\/\S*/.test(name)
export const matchValues = (head: string, prefix: string, values: string[]) => [...new Set(values)].filter((v) => v.toLowerCase().startsWith(prefix.toLowerCase())).sort((a, b) => a.localeCompare(b)).map((v) => `${head}${v}`)

export class CommandRegistry {
  private readonly specs = new Map<string, CommandSpec>()
  constructor(private readonly fallback: (ctx: CommandContext, inv: CommandInvocation) => Promise<void>) {}
  register(spec: CommandSpec): this { if (this.specs.has(spec.name)) throw new Error(`Duplicate command ${spec.name}`); this.specs.set(spec.name, spec); return this }
  get = (n: string) => this.specs.get(n); names = () => [...this.specs.keys()]; list = () => [...this.specs.values()]
  parse(text: string): CommandInvocation { const [name = "", ...args] = text.split(/\s+/); return { name, args, argumentsText: text.slice(name.length).trimStart(), text } }
  async dispatch(text: string, ctx: CommandContext) { const inv = this.parse(text), spec = this.specs.get(inv.name); await (spec ? spec.run({ ...ctx, registry: this }, inv) : this.fallback({ ...ctx, registry: this }, inv)) }
  complete(input: string, ctx: CompletionContext): Completion[] {
    const sp = input.indexOf(" "); if (sp < 0) return []
    const spec = this.specs.get(input.slice(0, sp)); if (!spec?.complete) return []
    const words = input.slice(sp + 1).split(" "), current = words.at(-1) ?? ""
    return spec.complete({ words, current, head: input.slice(0, input.length - current.length) }, ctx, this)
  }
}
export function completeCommand(input: string, ctx: CompletionContext, reg: CommandRegistry = createCommandRegistry()): Completion[] {
  if (!input.startsWith("/")) return []
  return input.indexOf(" ") < 0 ? matchValues("", input, [...reg.list().filter((s) => !(ctx.webTab && s.terminalOnly)).map((s) => s.name), ...(ctx.extensionCommands ?? []).map((n) => n.startsWith("/") ? n : `/${n}`), ...ctx.backendCommands.map((n) => `/${n}`)]) : reg.complete(input, ctx)
}
export function mergeCommandEntries(local: CommandSpec[], backend: CommandSummary[], opts: { skillCommands?: boolean; extensionCommands?: readonly { readonly name: string; readonly description: string; readonly argumentHint?: string; readonly extension: string }[] } = {}): CommandEntry[] {
  const by = new Map<string, CommandEntry>()
  for (const e of opts.extensionCommands ?? []) { const n = e.name.startsWith("/") ? e.name : `/${e.name}`; if (!by.has(n)) by.set(n, { name: n, description: e.description, ...(e.argumentHint ? { argumentHint: e.argumentHint } : {}), source: "extension", scope: e.extension }) }
  for (const s of local) if (!by.has(s.name)) by.set(s.name, { name: s.name, description: s.description, argumentHint: s.argumentHint, source: "local" })
  for (const c of backend) { const n = `/${c.name}`, src = c.source === "skill" ? "skill" : "command"; if (!by.has(n) && !(src === "skill" && opts.skillCommands === false)) by.set(n, { name: n, description: c.description ?? "", ...(c.argumentHint ? { argumentHint: c.argumentHint } : {}), source: src, ...(c.scope ? { scope: c.scope } : {}) }) }
  return [...by.values()].sort((a, b) => a.name.localeCompare(b.name))
}
const matchScore = (name: string, q: string): number | undefined => { if (!q) return 0; if (name === q) return 3; if (name.startsWith(q)) return 2; if (name.includes(q)) return 1; let i = 0; for (const c of q) { i = name.indexOf(c, i); if (i < 0) return undefined; i++ }; return 0 }
export const filterCommands = (entries: CommandEntry[], q: string) => entries.map((e) => ({ e, s: matchScore(e.name.slice(1).toLowerCase(), q.toLowerCase()) })).filter((x): x is { e: CommandEntry; s: number } => x.s !== undefined).sort((a, b) => b.s - a.s || a.e.name.localeCompare(b.e.name)).map((x) => x.e)
export const suggestCommandInput = (input: string, entries: () => CommandEntry[], complete: (i: string) => Completion[]): CommandSuggestion[] => !input.startsWith("/") ? [] : /\s/.test(input) ? complete(input).map((x) => typeof x === "string" ? { label: x, replacement: x } : x).filter((x) => x.replacement !== input).map((x) => ({ ...x, kind: "argument", runOnEnter: false })) : filterCommands(entries(), input.slice(1)).map((e) => ({ label: `${e.name}${e.argumentHint ? ` ${e.argumentHint}` : ""}  ${e.description}  [${e.source}${e.scope ? ` · ${e.scope}` : ""}]`, replacement: e.name, kind: "command", runOnEnter: !requiresArgument(e.argumentHint) }))
export function closestCommand(name: string, names: readonly string[]): string | undefined {
  const low = name.toLowerCase(); if (!low) return undefined
  if (names.includes(`${skillCommandPrefix}${name}`)) return `${skillCommandPrefix}${name}`
  const lim = Math.max(1, Math.floor(low.length / 3)), dist = (a: string, b: string) => { let p = Array.from({ length: b.length + 1 }, (_, i) => i); for (let i = 1; i <= a.length; i++) { const cur = [i]; for (let j = 1; j <= b.length; j++) cur[j] = Math.min(p[j]! + 1, cur[j - 1]! + 1, p[j - 1]! + (a[i - 1] === b[j - 1] ? 0 : 1)); p = cur }; return p[b.length]! }
  let best: { n: string; d: number } | undefined
  for (const c of names) { const d = dist(low, c.toLowerCase()); if (d <= lim && (!best || d < best.d || (d === best.d && c < best.n))) best = { n: c, d } }
  return best?.n ?? [...names].sort().find((c) => c.toLowerCase().startsWith(low))
}

export const layoutNeedsWorkspace = 'The layout tree belongs to the workspace preset · /set preset workspace for this session, or preset = "workspace" in tui.toml'
const needStruct = (a: AppActions): StructureControl => { if (!a.structure) throw new Error("TUI config unavailable in this client"); return a.structure }
export const showConfig = ({ store, actions }: CommandContext) => { store.set("statusText", needStruct(actions).describe()); store.set("view", "config") }
export const enableSidebar = (a: AppActions) => needStruct(a).setEnabled("sidebar", true)
export const toBackground = ({ store, actions }: CommandContext) => { if (store.state.webTab) { store.set("status", webTabBackgroundNotice); return } actions.quit("background") }
export const backendText = (b: BackendInfo | undefined, serverPid?: number, now = Date.now()) => b?.remoteBridge ? "remote · through this TUI's relay bridge (/disconnect-remote leaves it)" : ["daemon", (b?.pid ?? serverPid) ? `pid ${b?.pid ?? serverPid}` : "", b?.db ? `db ${b.db}` : "", b?.startedAt ? `started ${relativeTime(new Date(b.startedAt).toISOString(), now)} ago` : "", !b || b.explicit ? "via --backend/--server" : ""].filter(Boolean).join(" · ")
export async function setExtensionTrust(id: string, trusted: boolean, save: (p: { extensionTrusted: Record<string, boolean> }) => void) { if (extensionManager.list().some((e) => e.id === id)) await extensionManager.setTrusted(id, trusted); save({ extensionTrusted: { ...(loadPreferences(preferencesPath(process.env)).preferences.extensionTrusted ?? {}), [id]: trusted } }) }
async function persistAgentModel(ctx: CommandContext, session: SessionInfo, ref: string) { const [base, effort] = ref.split("#", 2), [providerId, ...rest] = base!.split("/"), modelId = rest.join("/"); if (!providerId || !modelId) return; try { await ctx.client.setAgentModel(session.agent, { providerId, modelId }, session.id) } catch (e) { if (e instanceof HttpError && e.status === 409) return; throw e }; if (effort) await ctx.client.setAgentEffort(session.agent, effort) }
export function openModelPicker(ctx: CommandContext, opts: { title?: string; highlight?: string; onChosen?: (m: string) => void } = {}) {
  const { store, client, actions } = ctx; if (store.state.selected?.parent) { store.set("status", revertReadOnlyStatus); return }
  const sel = store.state.selected, rows = modelRows(store.state.models, sel ? modelReference(sel) : (store.state.pendingModel ?? "")), first = opts.highlight ? rows.findIndex((r) => r.tag === opts.highlight) : -1
  actions.openPicker({
    title: opts.title ?? "Model", rows: first < 0 ? rows : rows.map((r, i) => ({ ...r, current: i === first })),
    onSelect: async (row) => {
      if (store.state.selected?.parent) { store.set("status", revertReadOnlyStatus); return }
      const s = store.state.selected; if (!s) { store.set("pendingModel", row.id); store.set("status", `Model → ${row.id} · applies when the session is created`); opts.onChosen?.(row.id); return }
      const upd = await client.updateSessionModel(s.id, row.id); store.syncSession(upd); await persistAgentModel(ctx, upd, row.id); store.set("status", `Model → ${row.id}`); opts.onChosen?.(row.id); await actions.refresh()
    },
  })
}
export async function selectAgent({ store, client, actions }: CommandContext, agent: string) {
  if (store.state.selected?.parent) { store.set("status", revertReadOnlyStatus); return }
  const s = store.state.selected; if (!s) { store.set("pendingAgent", agent); store.set("status", `Agent → ${agent} · applies when the session is created`); return }
  store.syncSession(await client.updateSession(s.id, { agent })); store.set("status", `Agent → ${agent}`); await actions.refresh()
}
const effortBase = ({ store }: CommandContext) => store.state.selected ? modelBaseReference(store.state.selected) : defaultModelRef({ ...store.state, selected: undefined }).split("#", 1)[0]!
export async function selectEffort(ctx: CommandContext, effort: string) {
  const { store, client, actions } = ctx; if (store.state.selected?.parent) { store.set("status", revertReadOnlyStatus); return }
  const base = effortBase(ctx); if (!base) throw new Error("No model is available; configure a provider on the backend")
  const [providerId, ...rest] = base.split("/"), modelId = rest.join("/"); if (!providerId || !modelId) throw new Error(`Invalid model reference ${base}`)
  if (!isKnownEffort(store.state.models.find((r) => r.id === base), effort)) throw new Error(`Unknown thinking effort ${effort} for ${base}`)
  const value = effort === "default" ? "" : effort; let s = store.state.selected
  if (s?.model?.variant) { s = await client.updateSessionModel(s.id, base); store.syncSession(s) }
  const agentDecides = s?.effortSource === "EFFORT_SOURCE_AGENT"; if (s && agentDecides) await client.setAgentEffort(s.agent, value)
  if (!agentDecides || !value) await client.setModelEffortPreference(providerId, modelId, value)
  if (s) store.syncSession(await client.request<SessionInfo>("GET", `/v2/sessions/${encodeURIComponent(s.id)}`))
  store.set("status", `Thinking effort → ${effort}`); await actions.refresh()
}
export function openEffortPicker(ctx: CommandContext) {
  const { store, actions } = ctx; if (store.state.selected?.parent) { store.set("status", revertReadOnlyStatus); return }
  const base = effortBase(ctx); if (!base) throw new Error("No model is available; configure a provider on the backend")
  const s = store.state.selected, model = s ? currentModel(store.state) : store.state.models.find((r) => r.id === base)
  actions.openPicker({ title: "Thinking effort", rows: effortRows(model, s?.effectiveEffort || undefined, s?.effectiveEffort || model?.reasoningDefault || "default"), onSelect: (r) => selectEffort(ctx, r.id) })
}

export const sessionPickerActions: readonly PickerAction[] = [
  { id: "rename", key: "f2", label: "F2 rename", prompt: "value" },
  { id: "delete", key: "d", ctrl: true, label: "Ctrl+D delete", prompt: "confirm", confirmText: 'Delete "{label}"? This cannot be undone · Enter confirms · Esc cancels' },
  { id: "archived", key: "a", ctrl: true, label: "Ctrl+A archived sessions (show or hide; opening one unarchives it)", prompt: "none" },
  { id: "allProjects", key: "f3", label: "F3 all projects", prompt: "none" },
]
async function openSessionsPicker(ctx: CommandContext, showArchived = true) {
  const { store, client, actions } = ctx, allProjects = store.state.sessionsPickerAllProjects, sessions = showArchived ? await client.listSessions({ includeArchived: true }) : store.state.sessions, archived = new Set(sessions.filter((s) => s.archived).map((s) => s.id))
  actions.openPicker({
    title: ["Sessions", ...(allProjects ? ["all projects"] : []), ...(showArchived ? ["archived included"] : [])].join(" · "),
    rows: sessionRows(sessions, store.state.selected?.id, Date.now(), { activeProjectId: store.state.activeProjectId, allProjects, numbered: store.state.sessions }),
    hint: `F2 rename · Ctrl+D del · Ctrl+A ${showArchived ? "hides" : "shows"} archived · F3 all · Esc closes`,
    actions: sessionPickerActions.map((a) => a.id === "delete" ? { ...a, disabled: (row) => sessions.find((s) => s.id === row.id)?.parent ? "Archive the subagent or delete the root" : undefined } : a),
    onSelect: async (r) => r.id === "__new__" ? actions.newSession() : archived.has(r.id) ? actions.resume(r.id) : void (await actions.openSession(r.id)),
    onAction: async (id, row, value) => {
      if (id === "archived") return openSessionsPicker(ctx, !showArchived)
      if (id === "allProjects") { store.set("sessionsPickerAllProjects", !allProjects); return openSessionsPicker(ctx, showArchived) }
      if (id === "rename") { const title = (value ?? "").trim(); if (!title) { store.set("status", "Rename cancelled: title cannot be empty"); return }; const info = await client.updateSession(row.id, { title }); if (store.state.selected?.id === row.id) store.set("selected", info); await actions.refresh(); store.set("status", `Renamed to ${title}`); await openSessionsPicker(ctx, showArchived) }
      else if (id === "delete") { if (sessions.find((s) => s.id === row.id)?.parent) { store.set("status", "Archive the subagent or delete the root"); return }; await actions.deleteSession(row.id); const wasOpen = store.state.selected?.id === row.id; await actions.refresh(); if (wasOpen) { const next = sessionTree(store.state.sessions)[0]?.session; if (next) await actions.openSession(next.id); else store.set("selected", undefined) }; store.set("status", `Deleted session ${row.id}`) }
    },
  })
}

const kbUsage = "Usage: /keybind [list [scope] | show <action, command or shortcut> | set <shortcut> [--scope workspace|conversation] <command...> | unset <shortcut> | reset <shortcut|all>]"
const kbCols = { shortcut: "Shortcut", label: "Action / command", tag: "Scope" }, kbHint = "Esc closes · unset disables · reset restores defaults"
const kbSettingRow = (s: BindingSetting): PickerRow => ({ id: s.id, label: s.id, tag: s.scope, shortcut: s.keys.join(" / ") || "unassigned", detail: `${s.command ? `Command: ${s.command}. ` : ""}${s.context} ${s.description}` })
const kbCustomRows = (): PickerRow[] => Object.entries(customKeybindings()).filter((e): e is [string, NonNullable<typeof e[1]>] => e[1] !== null).map(([k, b]) => ({ id: `custom:${k}`, label: b.command, shortcut: k, tag: b.scope, detail: `Command: ${b.command}. Custom shortcut (${b.scope}); modals and command input take precedence.` }))
const kbOpen = (c: CommandContext, title: string, rows: PickerRow[], hint?: string) => c.actions.openPicker({ title, rows, detailPane: true, columns: kbCols, maxRows: rows.length === 1 ? 1 : 8, ...(hint ? { hint } : {}), onSelect: () => undefined })
const kbErr = (c: CommandContext, title: string, detail: string) => { c.actions.openPicker({ title, rows: [{ id: "error", label: title.includes("not saved") ? "Not saved" : "Error", detail }], detailPane: true, onSelect: () => undefined }); throw new Error(detail) }
const kbSave = (c: CommandContext, next: CustomKeybindings) => { const v = validateCustomKeybindings(next); c.actions.savePreferences({ keybindings: v }); setCustomKeybindings(v) }
const normKey = (k: string) => k.startsWith("Ctrl+X ") ? "Ctrl+X" : k.replace(/ \(empty input\)$/, "")

function runKeybind(ctx: CommandContext, { args, argumentsText }: CommandInvocation) {
  if (args[0] === "set" || args[0] === "reset" || args[0] === "unset") {
    try {
      const next = customKeybindings()
      if (args[0] !== "set") {
        if (args.length !== 2) throw new Error(kbUsage)
        if (args[0] === "reset" && args[1] === "all") kbSave(ctx, {})
        else { const key = parseShortcut(args[1]!).label; if (args[0] === "unset") { for (const p of Object.keys(next)) if (p !== key && sameShortcut(p, key)) delete next[p]; next[key] = null } else { if (!Object.hasOwn(next, key)) throw new Error(`No override for ${key}`); delete next[key] }; kbSave(ctx, next) }
        kbOpen(ctx, args[0] === "unset" ? "Keybind unset" : "Keybind reset", [{ id: "removed", label: args[1]!, detail: args[0] === "unset" ? "Shortcut disabled. /keybind reset restores its default." : "Override removed; default behavior restored." }]); return
      }
      const m = /^set\s+(\S+)\s+(?:--scope\s+(\S+)\s+)?([\s\S]+)$/.exec(argumentsText); if (!m) throw new Error(kbUsage)
      const key = parseShortcut(m[1]!).label, command = m[3]!, scope = m[2] ?? bindingSettings().find((s) => s.command?.split(" ")[0] === command.split(" ")[0])?.scope ?? "conversation"
      if (scope !== "workspace" && scope !== "conversation") throw new Error("Custom binding scope must be workspace or conversation")
      for (const p of Object.keys(next)) if (p !== key && sameShortcut(p, key)) delete next[p]
      next[key] = { command, scope: scope as CommandBindingScope }; kbSave(ctx, next)
      kbOpen(ctx, `Keybind saved · ${key}`, [kbCustomRows().find((r) => r.shortcut === key)!], kbHint)
    } catch (e) { kbErr(ctx, "Keybind · not saved", e instanceof Error ? e.message : String(e)) }
    return
  }
  if (args[0] === "show") {
    if (args.length < 2) kbErr(ctx, "Keybind · error", "Usage: /keybind show <shortcut, action or command>. Example: /keybind show Ctrl+W")
    const target = args.slice(1).join(" "); let sc = target; try { sc = parseShortcut(target).label } catch {}
    const saved = customKeybindings()
    if (Object.hasOwn(saved, sc) && saved[sc] === null) { kbOpen(ctx, `Keybinding · ${sc}`, [{ id: `disabled:${sc}`, label: "disabled", shortcut: sc, tag: "all contexts", detail: "Disabled by /keybind unset. /keybind reset restores the default. Command input retains ownership so settings can be repaired." }], kbHint); return }
    const custom = kbCustomRows().find((r) => r.shortcut === sc || r.detail?.startsWith(`Command: ${target}.`))
    if (custom) { kbOpen(ctx, `Keybinding · ${custom.shortcut}`, [custom], kbHint); return }
    const hits = inheritedBindingRows().filter((r) => r.shortcut === sc || r.id === target), setting = findBindingSetting(target) ?? bindingSettings().find((e) => e.keys.some((k) => { try { return sameShortcut(normKey(k), sc) } catch { return false } }))
    if (setting && !hits.length) { kbOpen(ctx, `Keybinding · ${setting.id}`, [kbSettingRow(setting)], "Inspection only · Esc closes"); return }
    if (hits.length) { kbOpen(ctx, `Keybinding · ${sc}`, [...(setting ? [kbSettingRow(setting)] : []), ...hits]); return }
    kbErr(ctx, "Keybind · error", `No binding for ${target}. Use /keybind list to browse assigned shortcuts.`)
  }
  if ((args.length && args[0] !== "list") || args.length > 2 || (args[1] && !bindingScopes.some((s) => s === args[1]))) throw new Error(kbUsage)
  const scope = args[1]
  ctx.actions.openPicker({
    title: `Keybindings${scope ? ` · ${scope}` : ""}`, rows: [...kbCustomRows(), ...activeInheritedBindingRows(), ...bindingSettings().filter((s) => s.keys.length > 0).map(kbSettingRow)].filter((r) => !scope || r.tag === scope),
    detailPane: true, columns: kbCols, maxRows: 8, hint: "↑↓ select · type to filter · Enter details · Esc closes",
    onSelect: (r) => { if (r.id.startsWith("custom:")) kbOpen(ctx, `Keybinding · ${r.shortcut}`, [r], kbHint); else if (r.id.startsWith("editor:") || r.id.startsWith("context:")) kbOpen(ctx, `Keybinding · ${r.shortcut}`, [r]); else { const s = findBindingSetting(r.id); if (s) kbOpen(ctx, `Keybinding · ${s.id}`, [kbSettingRow(s)], "Inspection only · Esc closes") } },
  })
}
const completeKeybind: NonNullable<CommandSpec["complete"]> = ({ words, current, head }, ctx, reg) => {
  if (words.length === 1) return matchValues(head, current, ["list", "reset", "set", "show", "unset"])
  const [sub] = words, cmds = () => [...(reg?.names() ?? []), ...ctx.backendCommands.map((n) => `/${n}`)]
  if (words.length === 2) return matchValues(head, current, sub === "list" ? [...bindingScopes] : sub === "show" ? [...Object.keys(customKeybindings()), ...inheritedBindingRows().map((r) => r.shortcut!), ...bindingSettings().flatMap((s) => [s.id, ...(s.command ? [s.command] : [])])] : sub === "reset" ? ["all", ...Object.keys(customKeybindings())] : sub === "unset" ? [...Object.keys(customKeybindings()), ...bindingSettings().flatMap((e) => e.keys.map(normKey)), ...activeInheritedBindingRows().map((r) => r.shortcut!)] : sub === "set" ? ["F5", "F6", "F7", "F8", "F9", "F10", "Alt+G", "Alt+K"] : [])
  if (sub !== "set") return []
  if (words.length === 3) return matchValues(head, current, ["--scope", ...cmds()])
  if (words[2] === "--scope" && words.length === 4) return matchValues(head, current, ["workspace", "conversation"])
  if (words[2] === "--scope" && words.length === 5) return matchValues(head, current, cmds())
  const pfx = /^\/keybind\s+set\s+\S+\s+(?:--scope\s+\S+\s+)?/.exec(head)?.[0]
  return pfx && reg ? reg.complete(head.slice(pfx.length) + current, ctx).map((c) => typeof c === "string" ? pfx + c : { replacement: pfx + c.replacement, label: pfx + c.label }) : []
}

function reportReload({ store, registry }: CommandContext, summary: string, resources: boolean) {
  const st = store.state.structure.startup, lines = resources ? startupLines({ ...startupInput(store.state, registry?.names() ?? []), notices: [] }, { resources: st.resources, quiet: st.quiet, sections: st.sections }, Math.max(20, store.state.columns - 4)) : []
  store.set("status", [summary, ...lines.map((l) => l.text)].join("\n"))
}
const sw = ["on", "off"], efforts = ["default", "none", "minimal", "low", "medium", "high", "xhigh", "max"], effHint = "[default|none|minimal|low|medium|high|xhigh|max]"
const matchSessions = ({ head, current }: ArgumentPosition, ss: CompletionContext["sessions"]): Completion[] => ss.filter((s) => s.id.toLowerCase().startsWith(current.toLowerCase()) || s.title?.toLowerCase().startsWith(current.toLowerCase())).map((s) => ({ replacement: `${head}${s.id}`, label: `${head}${s.title ? `${s.title} (${s.id})` : s.id}` })).sort((a, b) => a.label.localeCompare(b.label))
const respondPerm = async (ctx: CommandContext, id: string, allowed: boolean) => { const g = ctx.store.state.interactions.find((i) => i.id === id)?.group; await (g ? ctx.client.respondInteraction(id, { permissionGroup: allowed ? { decision: "PERMISSION_GROUP_DECISION_ALLOW", scope: "APPROVAL_SCOPE_STEP" } : { decision: "PERMISSION_GROUP_DECISION_DENY_GROUP" } }) : ctx.client.respondPermission(id, allowed)); await ctx.store.refreshInteractions(ctx.client.listInteractions) }
const cmd = (name: string, description: string, run: CommandSpec["run"], argumentHint?: string, complete?: CommandSpec["complete"], terminalOnly?: boolean): CommandSpec => ({ name, description, run, ...(argumentHint ? { argumentHint } : {}), ...(complete ? { complete } : {}), ...(terminalOnly ? { terminalOnly } : {}) })
const w1 = (vals: (c: CompletionContext) => string[]): NonNullable<CommandSpec["complete"]> => ({ words, current, head }, c) => words.length === 1 ? matchValues(head, current, vals(c)) : []
const savedToggle = (name: string, desc: string, prefKey: "vim" | "notifications", get: (s: AppStore["state"]) => boolean, set: (st: AppStore, v: boolean) => void, msg: (v: boolean) => string) => cmd(name, desc, ({ store, actions }, { args }) => { const on = parseSwitch(args[0], get(store.state), `Usage: ${name} [on|off]`); set(store, on); const text = msg(on); try { actions.savePreferences({ [prefKey]: on }); store.set("status", text) } catch (e) { store.set("status", `${text} · not saved: ${e instanceof Error ? e.message : String(e)}`) } }, "[on|off]", w1(() => sw))

const completeLayout: NonNullable<CommandSpec["complete"]> = ({ words, current, head }, ctx) => {
  const [sub] = words, cs = ctx.layoutContainers ?? [], ps = ctx.panes ?? [], groups = ["root", ...cs.map((n) => n.id)], targets = [...groups, ...ps.map((p) => p.id)]
  const cont = (t?: string) => t === "root" ? cs[0] : cs.find((n) => n.id === t), aux = paneKinds.filter((k) => k !== "conversation" && k !== "composer"), idx = (n: number) => Array.from({ length: n }, (_, i) => String(i)), extKeys = () => [...extensionManager.panels().map((p) => p.key), ...extensionManager.panes().map((p) => p.key)]
  if (words.length === 1) return matchValues(head, current, ["split", "insert", "move", "bubble", "wrap", "remove", "assign", "focus", "resize", "close", "reload", "reset", "tree", "show"])
  if (sub === "split") return words.length === 2 ? matchValues(head, current, ["up", "left"]) : words.length === 3 ? matchValues(head, current, aux) : words.length === 4 && words[2] === "extension" ? matchValues(head, current, extKeys()) : []
  if ((sub === "close" || sub === "remove") && words.length === 2) { const rm = ps.filter((p) => p.kind !== "conversation" && p.kind !== "composer"); return matchValues(head, current, [...rm.filter((p) => rm.filter((o) => o.kind === p.kind).length === 1).map((p) => p.kind), ...rm.map((p) => p.id), ...cs.filter((n) => n.removable).map((n) => n.id)]) }
  if (sub === "insert") return words.length === 2 ? matchValues(head, current, groups) : words.length === 3 ? (cont(words[1]) ? matchValues(head, current, idx(cont(words[1])!.children.length + 1)) : []) : words.length === 4 ? matchValues(head, current, aux.filter((k) => k !== "extension")) : []
  if (sub === "move") return words.length === 2 ? matchValues(head, current, targets) : words.length === 3 ? matchValues(head, current, groups) : words.length === 4 && cont(words[2]) ? matchValues(head, current, idx(cont(words[2])!.children.length + (cont(words[2])!.children.includes(words[1] ?? "") ? 0 : 1))) : []
  if (sub === "bubble") return words.length === 2 ? matchValues(head, current, targets) : words.length === 3 ? matchValues(head, current, ["previous", "next"]) : []
  if (sub === "wrap") return words.length === 2 ? matchValues(head, current, targets) : words.length === 3 ? matchValues(head, current, ["row", "column"]) : words.length === 4 ? matchValues(head, current, aux.filter((k) => k !== "extension")) : words.length === 5 ? matchValues(head, current, ["before", "after"]) : []
  if (sub === "assign") return words.length === 2 ? matchValues(head, current, [...paneKinds]) : words.length === 3 && words[1] === "extension" ? matchValues(head, current, extKeys()) : []
  return sub === "focus" && words.length === 2 ? matchValues(head, current, ["left", "right", "up", "down", "next", "previous"]) : []
}
function runLayout({ store, actions }: CommandContext, { args }: CommandInvocation) {
  const cur = store.state.paneLayout, c = args[0] ?? "show"
  if (!store.state.structure.sidebar.enabled && c !== "show" && c !== "focus") throw new Error(layoutNeedsWorkspace)
  let next: PaneLayout = cur, reloadedPath: string | undefined
  if (c === "tree") { if (args.length !== 1) throw new Error("Usage: /layout tree"); next = openLayoutPane(cur) }
  else if (c === "show") {}
  else if (c === "insert") { const [, ct, i, k] = args; if (args.length !== 4 || !ct || !i || !/^\d+$/.test(i) || !paneKinds.includes(k as PaneKind)) throw new Error("Usage: /layout insert <container-id|root> <index> <job>"); next = insertPane(cur, ct, Number(i), k as PaneKind) }
  else if (c === "bubble") { const [, t, d] = args; if (args.length !== 3 || !t || (d !== "previous" && d !== "next")) throw new Error("Usage: /layout bubble <node-id|pane-name|root> <previous|next>"); next = bubblePane(cur, t, d) }
  else if (c === "move") { const [, t, ct, i] = args; if (args.length !== 4 || !t || !ct || !i || !/^\d+$/.test(i)) throw new Error("Usage: /layout move <node-id|pane-name> <container-id|root> <index>"); next = movePane(cur, t, ct, Number(i)) }
  else if (c === "wrap") { const [, t, d, k, p = "before"] = args; if (args.length < 4 || args.length > 5 || !t || (d !== "row" && d !== "column") || !paneKinds.includes(k as PaneKind) || (p !== "before" && p !== "after")) throw new Error("Usage: /layout wrap <node-id|pane-name|root> <row|column> <job> [before|after]"); next = wrapPane(cur, t, d as LayoutDirection, k as PaneKind, p === "before") }
  else if (c === "remove") { if (args.length !== 2 || !args[1]) throw new Error("Usage: /layout remove <node-id|pane-name>"); next = closePane(cur, args[1]) }
  else if (c === "split") { const d = args[1], k = args[2] ?? "status"; if ((d !== "up" && d !== "left") || !paneKinds.includes(k as PaneKind) || args.length > (k === "extension" ? 4 : 3)) throw new Error("Usage: /layout split <up|left> [job] (extension <bundle>#<panel>)"); next = splitPane(cur, d === "up" ? "horizontal" : "vertical", k as PaneKind, true, args[3]) }
  else if (c === "assign") { const k = args[1]; if (!k || !paneKinds.includes(k as PaneKind)) throw new Error(`Usage: /layout assign <${paneKinds.join("|")}> (extension <bundle>#<panel>)`); next = setPaneKind(cur, k as PaneKind, args[2]) }
  else if (c === "focus") {
    const t = args[1]; if (!t) throw new Error("Usage: /layout focus <left|right|up|down|next|previous|pane-id>")
    const vis = visiblePaneLayout(cur, store.state.columns, store.state.sidebar, store.state.projectsSidebar, extensionManager.visiblePaneOptions())
    if (["left", "right", "up", "down"].includes(t)) next = { ...cur, active: movePaneFocus(vis, t as PaneDirection, actions.paneBounds?.()).active }
    else if (t === "next" || t === "previous") next = { ...cur, active: rotatePaneFocus(vis, t === "next" ? 1 : -1, actions.paneBounds?.()).active }
    else if (paneLeaves(vis.root).some((p) => p.id === t && isSelectablePane(p))) next = { ...cur, active: t }
    else throw new Error(`Pane ${t} is unselectable, hidden, or unknown`)
  } else if (c === "resize") { const p = args[1]; if (!p || !/^[+-]\d{1,2}$/.test(p) || Number(p) === 0) throw new Error("Usage: /layout resize <+10|-10> (percentage points)"); next = resizePane(cur, Number(p) / 100) }
  else if (c === "close") { if (args.length > 2) throw new Error("Usage: /layout close [pane-name|node-id]"); next = closePane(cur, args[1]) }
  else if (c === "reload") { if (args.length !== 1) throw new Error("Usage: /layout reload"); const l = actions.loadPaneLayout(); next = l.layout; reloadedPath = l.path }
  else if (c === "reset") next = defaultPaneLayout()
  else throw new Error("Usage: /layout [split|insert|move|bubble|wrap|remove|assign|focus|resize|close|reload|reset|tree|show]")
  store.set("view", "chat"); const active = paneLeaves(next.root).find((p) => p.id === next.active)
  if (next !== cur) { store.setPaneLayout(next); try { if (!reloadedPath) actions.savePreferences({ paneLayout: next }) } catch (e) { store.set("status", `Layout changed, not saved: ${e instanceof Error ? e.message : String(e)}`); return } }
  store.set("status", `${reloadedPath ? `Layout reloaded from ${reloadedPath}` : "Layout"} · ${paneLeaves(next.root).length} pane${paneLeaves(next.root).length === 1 ? "" : "s"} · ${active?.id ?? "?"} ${active?.kind ?? ""} · split|assign|focus|resize|close|reload|reset`)
}
async function runExtensions({ store, actions }: CommandContext, { args: [c, target] }: CommandInvocation) {
  if (c === "enable" || c === "disable") { if (!target) throw new Error(`Usage: /extensions ${c} <bundle id>`); actions.savePreferences({ extensionEnabled: { ...(loadPreferences(preferencesPath(process.env)).preferences.extensionEnabled ?? {}), [extensionManager.enabledKey(target)]: c === "enable" } }); await extensionManager.setEnabled(target, c === "enable"); store.set("status", `Extension ${target} ${c}d`); return }
  if (c === "reload") { if (!target) throw new Error("Usage: /extensions reload <bundle id>"); await extensionManager.reload(target); store.set("status", `Extension ${target} reloaded`); return }
  if (c === "trust" || c === "untrust") { if (!target) throw new Error(`Usage: /extensions ${c} <bundle id>`); await setExtensionTrust(target, c === "trust", actions.savePreferences); store.set("status", c === "trust" ? `Extension ${target} trusted: runs on the JIT (no VM memory cap)` : `Extension ${target} untrusted: runs in the VM`); return }
  if (c === "sandbox") { if (!sandboxPolicies.includes(target as SandboxPolicy)) throw new Error(`Usage: /extensions sandbox <${sandboxPolicies.join("|")}>`); actions.savePreferences({ extensionSandbox: target as SandboxPolicy }); extensionManager.configure({ sandbox: target as SandboxPolicy }); for (const e of extensionManager.list()) if (e.state === "running" || e.state === "failed") await extensionManager.reload(e.id); store.set("status", `Extension sandbox policy: ${target}`); return }
  if (c !== undefined) throw new Error("Usage: /extensions [enable|disable|reload|trust|untrust <bundle id>|sandbox <policy>]")
  const lines = [`Bundle TUI extensions · SDK ${extensionManager.sdkVersion() ?? "not installed"} · OS sandbox ${extensionManager.sandboxPolicy()}`, ""], exts = extensionManager.list()
  if (!exts.length) lines.push("None in this scope. A bundle declares one with a `tui:` manifest section (docs/tui-extensions.md).")
  for (const e of exts) {
    const tier = e.jit ? "JIT (trusted)" : "VM", co = e.contributions, fmts = (co as unknown as Record<string, Array<{ id: string; priority: number }> | undefined> | undefined)?.["formatters"]
    lines.push(`${e.id} ${e.version} · ${e.state}${e.reason ? ` · ${e.reason}` : ""}${e.state === "running" ? (e.isolated ? ` · ${tier} + OS sandbox` : ` · ${tier} only (no OS sandbox)`) : ""}`, `  permissions  ${e.permissions.join(", ") || "none"}`,
      ...(co?.panels.length ? [`  panels       ${co.panels.map((p) => `${e.id}#${p.id} (${p.replaces ? `replaces ${p.replaces}` : p.placement})`).join(", ")}`] : []),
      ...(co?.statusItems.length ? [`  status       ${co.statusItems.map((i) => i.label).join(", ")}`] : []),
      ...(co?.renderers.length ? [`  renderers    ${co.renderers.map((r) => `${r.id} → ${r.target} ${r.mode} p${r.priority}`).join(", ")}`] : []),
      ...(fmts?.length ? [`  formatters   ${fmts.map((i) => `${i.id} p${i.priority}`).join(", ")}`] : []),
      ...(co?.interceptors.length ? [`  intercepts   ${co.interceptors.map((i) => `${i.id} → ${i.target} p${i.priority}`).join(", ")}`] : []),
      ...e.warnings.map((w) => `  ! ${w}`), ...e.log.slice(-3).map((l) => `  log: ${l}`))
  }
  lines.push("", "/extensions enable|disable|reload|trust|untrust <id> · /extensions sandbox <required|best-effort|disabled> · /layout split left extension <bundle>#<panel>")
  store.set("statusText", lines.join("\n")); store.set("view", "status")
}

const reloadTargetCommands = (): CommandSpec[] => reloadTargets.map((t: ReloadTarget) => cmd(`/reload-${t}`, reloadTargetDescriptions[t], t === "layout" ? async (ctx) => { const l = ctx.registry?.get("/layout"); if (!l) throw new Error("No /layout command"); await l.run(ctx, ctx.registry!.parse("/layout reload")) } : async (ctx, { args }) => reportReload(ctx, reloadSummary(await ctx.actions.reload([t], { force: args.includes("--force"), binary: args.includes("--binary") })), false)))
const simpleActions: [string, string, (a: AppActions) => void | Promise<void>][] = [
  ["/help", "Show every key and command in a filterable overlay (also ? on an empty input)", (a) => a.openHelp()], ["/undo", "Revert the last prompt: hide it and every later message, restore the files its tools changed, and put the prompt back in the input", (a) => a.undo()],
  ["/redo", "Undo the pending /undo: bring the messages and file changes back (only until the next prompt)", (a) => a.redo()], ["/fork", "Fork the session into a new one: at the latest message, or before a picked prompt (which goes back into the input)", (a) => a.fork()],
  ["/key", "Open the Provider View: providers, keys, add a provider, fetch and test models, edit model metadata", (a) => a.openProviders()], ["/diff", "Open the Diff view: the working tree diff, split per file", (a) => a.openDiff()],
  ["/mcp", "Open the MCP view: server status, tools, connect/disconnect, login", (a) => a.openMcp()], ["/bundles", "Manage installed bundles: install, uninstall, enable, disable, trust", (a) => a.openBundles()],
  ["/rules", "Inspect saved permission rules and revoke active grants", (a) => a.openRules()], ["/project", "Open the Project view: list, open/switch, create, edit roots, rename, delete, or start a temporary session", (a) => a.openProjectOverlay()],
  ["/projects", "Alias for /project", (a) => a.openProjectOverlay()], ["/pending", "Open the oldest pending request in another session", (a) => a.reviewPending()],
  ["/cancel", "Cancel current turn (Esc)", (a) => a.cancelTurn()], ["/refresh", "Refresh all views", async (a) => { await a.refresh(); await a.refreshMessages() }],
  ["/reconnect", "Find or start the backend now (after hya server stop)", (a) => a.reconnect()], ["/disconnect-remote", "Stop the relay bridge and go back to the local backend", (a) => a.disconnectRemote()],
  ["/editor", "Edit the input in $VISUAL / $EDITOR (fallback vi); the text comes back into the input", (a) => a.openEditor()], ["/exit", "Quit the TUI and archive the session (Ctrl+C twice); an unused one is dropped by the daemon. /resume brings an archived one back", (a) => a.quit("archive")],
  ["/quit", "Alias for /exit", (a) => a.quit("archive")],
]

export const updateBundlesModes = ["profile", "compat", "all", "none"] as const
export type ParsedUpdateCommand =
  | { action: "check"; version?: string; bundlesMode?: UpdateBundlesMode }
  | { action: "apply"; version?: string; bundlesMode?: UpdateBundlesMode; force?: boolean }
  | { action: "rollback"; force?: boolean }

export function parseUpdateCommand(args: readonly string[]): ParsedUpdateCommand {
  const usage = "Usage: /update [check|apply|rollback] [--version <v>] [--bundles=profile|compat|all|none] [--force]"
  let i = 0
  let action: "check" | "apply" | "rollback" = "check"
  const first = args[0]
  if (first === "check" || first === "apply" || first === "rollback") {
    action = first
    i = 1
  } else if (first && !first.startsWith("-")) {
    throw new Error(usage)
  }
  let version: string | undefined
  let bundlesMode: UpdateBundlesMode | undefined
  let force = false
  for (; i < args.length; i++) {
    const a = args[i]!
    if (a === "--force") force = true
    else if (a === "--no-bundles") bundlesMode = "none"
    else if (a === "--version") {
      const v = args[++i]
      if (!v || v.startsWith("-")) throw new Error(usage)
      version = v
    } else if (a.startsWith("--version=")) {
      const v = a.slice("--version=".length)
      if (!v) throw new Error(usage)
      version = v
    } else if (a === "--bundles") {
      const m = args[++i]
      if (!m || !(updateBundlesModes as readonly string[]).includes(m)) throw new Error(usage)
      bundlesMode = m as UpdateBundlesMode
    } else if (a.startsWith("--bundles=")) {
      const m = a.slice("--bundles=".length)
      if (!(updateBundlesModes as readonly string[]).includes(m)) throw new Error(usage)
      bundlesMode = m as UpdateBundlesMode
    } else {
      throw new Error(usage)
    }
  }
  if (action === "rollback") {
    if (version !== undefined || bundlesMode !== undefined) throw new Error("Usage: /update rollback [--force]")
    return { action, ...(force ? { force: true } : {}) }
  }
  if (action === "check") {
    if (force) throw new Error("Usage: /update [check] [--version <v>] [--bundles=profile|compat|all|none]")
    return { action, ...(version ? { version } : {}), ...(bundlesMode ? { bundlesMode } : {}) }
  }
  return { action, ...(version ? { version } : {}), ...(bundlesMode ? { bundlesMode } : {}), ...(force ? { force: true } : {}) }
}

const completeUpdate: NonNullable<CommandSpec["complete"]> = ({ words, current, head }) => {
  if (words.length === 1) return matchValues(head, current, ["check", "apply", "rollback", "--version", "--bundles=profile", "--bundles=compat", "--bundles=all", "--bundles=none"])
  const prev = words[words.length - 2]
  if (prev === "--bundles") return matchValues(head, current, [...updateBundlesModes])
  if (prev === "--version") return []
  if (words[0] === "rollback") return matchValues(head, current, ["--force"])
  return matchValues(head, current, ["--version", "--bundles=profile", "--bundles=compat", "--bundles=all", "--bundles=none", ...(words[0] === "apply" ? ["--force", "--no-bundles"] : [])])
}

async function runUpdate({ store, client }: CommandContext, { args }: CommandInvocation) {
  const parsed = parseUpdateCommand(args)
  if (parsed.action === "check") {
    const progressSeq = store.state.updateProgressSeq
    const res = await client.checkUpdate({ ...(parsed.version ? { version: parsed.version } : {}), ...(parsed.bundlesMode ? { bundlesMode: parsed.bundlesMode } : {}) })
    if (store.state.updateProgressSeq === progressSeq) {
      if (!res.inProgress && store.state.updateProgress) {
        store.set("updateProgressSeq", progressSeq + 1)
        store.set("updateProgress", undefined)
      } else if (res.inProgress && !store.state.updateProgress) {
        store.set("updateProgressSeq", progressSeq + 1)
        store.set("updateProgress", { phase: "in_progress", ...(res.targetVersion ? { version: res.targetVersion } : {}), detail: "update in progress" })
      }
    }
    const cur = res.currentVersion || store.state.serverVersion || "unknown"
    const tgt = res.targetVersion || cur
    const lines = [
      res.inProgress ? `Update in progress (${cur} → ${tgt})` : res.updateAvailable ? `Update available: hya ${cur} → ${tgt}` : `Up to date: hya ${cur}`,
      `Zero-downtime hot-reload: ${res.onlineHandoff ? "yes" : `no${res.handoffNote ? ` (${res.handoffNote})` : ""}`}`,
      res.bundlesUpdateNeeded ? `Coordinated bundle updates: yes${res.bundlesToUpdate?.length ? ` (${res.bundlesToUpdate.join(", ")})` : ""}` : "Coordinated bundle updates: none",
      ...(res.summary ? [`Summary: ${res.summary}`] : []),
      ...(res.releaseUrl ? [`Release: ${res.releaseUrl}`] : []),
      ...(res.rollbackAvailable ? [`Rollback available: ${res.previousVersion || "previous"} (/update rollback)`] : []),
      ...(res.updateAvailable && !res.inProgress ? ["Run /update apply to install"] : []),
    ]
    store.set("status", lines.join("\n"))
    return
  }
  if (parsed.action === "apply") {
    const progressSeq = store.state.updateProgressSeq
    const res = await client.applyUpdate({ ...(parsed.version ? { version: parsed.version } : {}), ...(parsed.bundlesMode ? { bundlesMode: parsed.bundlesMode } : {}), ...(parsed.force ? { force: true } : {}) })
    if (res.started) {
      if (store.state.updateProgressSeq === progressSeq) {
        store.set("updateProgressSeq", progressSeq + 1)
        store.set("updateProgress", { phase: "starting", percent: 0, ...(res.targetVersion ? { version: res.targetVersion } : {}), detail: res.message || "starting update" })
        store.set("status", res.message || `Update started${res.targetVersion ? ` → hya ${res.targetVersion}` : ""} · watching progress…`)
      }
    } else {
      store.set("status", res.message || `No update started${res.targetVersion ? ` (${res.targetVersion})` : ""}`)
    }
    return
  }
  const progressSeq = store.state.updateProgressSeq
  const res = await client.rollbackUpdate({ ...(parsed.force ? { force: true } : {}) })
  if (res.started) {
    if (store.state.updateProgressSeq === progressSeq) {
      store.set("updateProgressSeq", progressSeq + 1)
      store.set("updateProgress", { phase: "rolling_back", percent: 0, ...(res.targetVersion ? { version: res.targetVersion } : {}), detail: res.message || "starting rollback" })
      store.set("status", res.message || `Rollback started${res.targetVersion ? ` → hya ${res.targetVersion}` : ""} · watching progress…`)
    }
  } else {
    store.set("status", res.message || "Rollback not available")
  }
}

const compactSession = async ({ store, client, actions }: CommandContext) => {
  const s = store.state.selected
  if (!s) throw new Error("Usage: /compact in a session")
  let r: Awaited<ReturnType<HyaClient["compactSession"]>>
  try {
    r = await client.compactSession(s.id)
  } finally {
    if (store.state.selected?.id === s.id && store.state.compacting?.manual) store.set("compacting", undefined)
  }
  if (store.state.selected?.id !== s.id) return
  store.set("status", `Compacted · ${r.strategy ? strategyText(r.strategy) : "done"}`)
  await actions.refreshMessages()
}

export const nativeCommandSpecs = (): CommandSpec[] => [
  ...simpleActions.map(([n, d, fn]) => cmd(n, d, ({ actions }) => fn(actions))),
  ...reloadTargetCommands(),
  cmd("/keybind", "Browse keybindings or save shortcuts for full commands with arguments", runKeybind, "[list | show <target> | set <key> <command...> | unset <key> | reset <key|all>]", completeKeybind),
  cmd("/config", "Show the TUI structure (tui.toml): preset, components, sources, warnings; reload, edit, or init it", async (ctx, { args }) => { const s = needStruct(ctx.actions); if (args.length > 1) throw new Error("Usage: /config [reload|edit|init]"); if (args[0] === "reload") ctx.store.set("status", `Reloaded tui.toml · preset ${s.reload().preset}`); else if (args[0] === "init") { s.init(); ctx.store.set("status", `Wrote ${s.path}`) } else if (args[0] === "edit") ctx.store.set("status", await s.edit()); else if (args[0] !== undefined) throw new Error("Usage: /config [reload|edit|init]"); showConfig(ctx) }, "[reload|edit|init]", w1(() => ["reload", "edit", "init"])),
  cmd("/set", "Change the TUI structure for this session (not saved): a preset, or a component on or off", ({ store, actions }, { args }) => { const s = needStruct(actions), [t, v] = args, u = `Usage: /set preset <name> | /set <${switchableComponents.join("|")}> on|off`; if (args.length !== 2 || !t || !v) throw new Error(u); if (t === "preset") { s.setPreset(v); store.set("status", `Preset ${v} for this session · tui.toml unchanged`); return }; if (!(switchableComponents as readonly string[]).includes(t)) throw new Error(u); const on = parseSwitch(v, false, u); s.setEnabled(t as SwitchableComponent, on); store.set("status", `${t} ${on ? "on" : "off"} for this session · tui.toml unchanged`) }, "preset <name> | <component> on|off", ({ words, current, head }, c) => words.length === 1 ? matchValues(head, current, ["preset", ...switchableComponents]) : words.length === 2 && words[0] === "preset" ? matchValues(head, current, c.presets ?? []) : words.length === 2 && (switchableComponents as readonly string[]).includes(words[0]!) ? matchValues(head, current, sw) : []),
  cmd("/paste", "Paste the system clipboard (an image first, else text), raw text, or expand a paste or file chip into text", async ({ store, actions }, { args }) => { if (args.length === 0 || (args[0] === "raw" && args.length === 1)) { if (!actions.pasteClipboard || !(await actions.pasteClipboard(args[0] === "raw"))) throw new Error("No message input to paste into"); return }; if (args[0] !== "expand" || args.length > 2 || (args[1] !== undefined && !/^[1-9]\d*$/.test(args[1]))) throw new Error("Usage: /paste [raw] | /paste expand [n]"); const idx = args[1] === undefined ? undefined : Number(args[1]); if (!actions.expandChip?.(idx)) throw new Error(idx === undefined ? "No paste or file chip in the input" : `No paste or file chip ${idx} in the input`); store.set("status", "Expanded the chip into text") }, "[raw] | expand [n]", w1(() => ["raw", "expand"])),
  cmd("/resources", "List the loaded context files, skills, commands, MCP servers, bundles, and TUI extensions, grouped by source", ({ store, registry }) => { const ls = startupLines({ ...startupInput(store.state, registry?.names() ?? []), notices: [] }, { resources: "full", quiet: false, sections: store.state.structure.startup.sections }, Math.max(20, store.state.columns - 4)); store.followTranscript(); store.addTranscriptNotice(ls.length ? ls.map((l) => l.text).join("\n") : "Nothing loaded yet") }),
  cmd("/reload", "Reload tui.toml, keybindings, theme, bundles, TUI extensions, MCP, commands, skills, session generation, and updated TUI/server", async (ctx, inv) => {
    let force = false, binary = false, target: ReloadTarget | undefined
    for (const a of inv.args) {
      if (a === "--force") { force = true; continue }
      if (a === "--binary") { binary = true; continue }
      const hit = reloadTargets.find((n) => n === a)
      if (!hit || target) throw new Error(`Usage: /reload [--force] [${reloadTargets.join("|")}] [--binary]`)
      target = hit
    }
    if (target) {
      if (target === "layout") { const l = ctx.registry?.get("/layout"); if (!l) throw new Error("No /layout command"); await l.run(ctx, ctx.registry!.parse("/layout reload")); return }
      reportReload(ctx, reloadSummary(await ctx.actions.reload([target], { force, binary })), false)
      return
    }
    reportReload(ctx, reloadSummary(await ctx.actions.reload(reloadAllTargets, { force, binary, full: true })), true)
  }, "[--force] [target]", ({ words, current, head }) => words.length === 1 ? matchValues(head, current, ["--force", ...reloadTargets]) : words.length === 2 && words[0] === "--force" ? matchValues(head, current, [...reloadTargets]) : words.length === 2 && words[0] === "server" ? matchValues(head, current, ["--binary"]) : []),
  cmd("/update", "Check for, apply, or roll back a prebuilt hya release with zero-downtime hot-reload", runUpdate, "[check|apply|rollback] [--version <v>] [--bundles=profile|compat|all|none] [--force]", completeUpdate),
  cmd("/layout", "Edit workspace panes: split, insert, move, bubble, wrap, remove, assign, focus, resize, close, reload, reset, tree, or show", runLayout, "[split|insert|move|bubble|wrap|remove|assign|focus|resize|close|reload|reset|tree|show]", completeLayout),
  cmd("/extensions", "Bundle TUI extensions: list, enable, disable, reload, trust (JIT), or set the sandbox policy", runExtensions, "[enable|disable|reload|trust|untrust <bundle id>|sandbox <required|best-effort|disabled>]", ({ words, current, head }) => words.length === 1 ? matchValues(head, current, ["enable", "disable", "reload", "trust", "untrust", "sandbox"]) : words.length === 2 ? matchValues(head, current, words[0] === "sandbox" ? [...sandboxPolicies] : extensionManager.list().map((e) => e.id)) : []),
  cmd("/sessions", "Pick a session (open, rename with F2, or delete with Ctrl+D)", async (ctx) => { ctx.store.set("view", "chat"); await ctx.actions.refresh(); await openSessionsPicker(ctx) }),
  cmd("/resume", "Reopen a session and unarchive it: pick one of the active Project's sessions (archived ones included, newest first), or name its id", ({ actions }, { args }) => actions.resume(args[0]), "[id]", (p, c) => p.words.length === 1 ? matchSessions(p, c.sessions) : []),
  cmd("/new", "Create a session; --temp creates a temporary one (no Project)", async ({ store, actions }, { args }) => { await (args[0] === "--temp" ? actions.newTemporarySession(args[1], args[2]) : actions.newSession(args[0], args[1])); store.setProjectsFocus(false) }, "[agent] [model] | --temp", ({ words, current, head }, c) => words.length === 1 ? matchValues(head, current, ["--temp", ...c.agents]) : words.length === 2 ? matchValues(head, current, c.models) : []),
  cmd("/clear", "Start a fresh session in the active Project (same as /new)", async ({ store, actions }) => { await actions.newSession(); store.setProjectsFocus(false) }),
  cmd("/open", "Open a session", async ({ store, actions }, { args }) => { const t = args[0], id = t && /^\d+(?:\.\d+)*$/.test(t) ? [...sessionNumbers(store.state.sessions, store.state.activeProjectId)].find(([, n]) => n === t)?.[0] : t; if (!id) throw new Error("Usage: /open <session id or number>"); await actions.openSession(id) }, "<id|number>", (p, c) => p.words.length === 1 ? matchSessions(p, c.sessions) : []),
  cmd("/models", "List models", async ({ store, actions }) => { store.set("view", "models"); await actions.refresh() }),
  cmd("/model", "Pick a session model (models grouped by provider), or set one directly; with no session the choice is remembered for the next one", async (ctx, { args }) => { const { store, client, actions } = ctx; if (store.state.selected?.parent) { store.set("status", revertReadOnlyStatus); return }; if (args[0]) { const ref = args[0], bad = invalidEffortSuffix(ref, store.state.models); if (bad !== undefined) throw new Error(bad ? `Unknown thinking effort ${bad} for ${ref.split("#", 1)[0]}` : `Model reference ${ref} ends with an empty "#effort" suffix`); if (!store.state.selected) { store.set("pendingModel", ref); store.set("status", `Model → ${ref} · applies when the session is created`); return }; const upd = await client.updateSessionModel(store.state.selected.id, ref); store.syncSession(upd); await persistAgentModel(ctx, upd, ref); store.set("status", `Model → ${modelReference(upd) || ref}`); await actions.refresh(); return }; if (typeof client.listModels === "function") try { store.setProviderCatalog(store.state.providers, await client.listModels()) } catch {}; openModelPicker(ctx) }, "[provider/model]", w1((c) => c.models)),
  cmd("/effort", "Pick the thinking effort for the current model; choices are remembered per model", (c, { args }) => args[0] ? selectEffort(c, args[0]) : openEffortPicker(c), effHint, ({ current, head }) => matchValues(head, current, efforts)),
  cmd("/think", "Set the thinking effort (alias of /effort)", (c, { args }) => args[0] ? selectEffort(c, args[0]) : openEffortPicker(c), effHint, ({ current, head }) => matchValues(head, current, efforts)),
  cmd("/agent", "Open the Agents view (primary, subagent, and system agents: select, model, effort), or switch to one directly; with no session the choice is remembered for the next one", async (c, { args }) => args[0] ? selectAgent(c, args[0]) : c.actions.openAgents(), "[name]", w1((c) => c.agents)),
  cmd("/rename", "Rename the current session", async ({ store, client }, { argumentsText }) => { const s = store.state.selected, title = argumentsText.trim(); if (!s || !title) throw new Error("Usage: /rename <title> in a session"); store.syncSession(await client.updateSession(s.id, { title })); store.set("status", `Renamed to ${title}`) }, "<title>"),
  cmd("/compact", "Compact the session's context now", compactSession),
  cmd("/summarize", "Alias for /compact", compactSession),
  cmd("/todos", "Show the session's todo list", async ({ store, client }) => { const s = store.state.selected; if (!s) throw new Error("Usage: /todos in a session"); store.set("view", "todos"); store.set("todos", await client.getSessionTodo(s.id)) }),
  cmd("/jobs", "Show the session's background jobs", async ({ store, client }) => { const s = store.state.selected; if (!s) throw new Error("Usage: /jobs in a session"); store.set("view", "jobs"); const info = await client.getSession(s.id).catch(() => undefined); if (info?.jobs) store.set("jobs", info.jobs) }),
  cmd("/status", "Show connection, backend version, directory, session roots, agent, model, cost, client instructions, permission mode, and WebUI", ({ store, client }) => {
    const text = () => {
      const s = store.state.selected, web = store.state.web, instructions = s?.instructions, roots = s?.additionalRoots, cost = sessionCostText(s?.totalCost)
      const firstLine = instructions && truncate(stripTerminalControls(instructions.split(/[\r\n\u2028\u2029]/, 1)[0]!).trim(), 100)
      const genParts: string[] = []
      if (s?.runtimeGeneration) genParts.push(`session gen ${s.runtimeGeneration}`)
      const latestGen = s?.latestGeneration || store.state.serverGeneration
      if (latestGen && latestGen !== s?.runtimeGeneration) genParts.push(`latest ${latestGen}`)
      else if (!s?.runtimeGeneration && latestGen) genParts.push(`gen ${latestGen}`)
      if (s?.reloadPending || s?.bundlesOutdated) genParts.push("reload pending")
      const inst = store.state.serverInstanceId || s?.pinnedServerInstance
      const pendingUpd = store.state.pendingServerUpdate
      const instLine = inst ? `${inst}${store.state.serverDraining || pendingUpd?.currentProcessDraining ? ` [draining${pendingUpd?.version ? ` → ${pendingUpd.version}` : ""}]` : pendingUpd?.version ? ` [update ready: ${pendingUpd.version}]` : ""}` : ""
      const updLine = store.state.updateProgress && !store.state.updateProgress.done ? formatUpdateProgress(store.state.updateProgress) : ""
      return [`Server      ${store.state.serverLabel ? `${store.state.serverLabel} · via ${client.baseUrl}` : client.baseUrl}`, `Version     ${store.state.serverVersion || "unknown"}`, ...(genParts.length ? [`Generation  ${genParts.join(" · ")}`] : []), ...(instLine ? [`Instance    ${instLine}`] : []), ...(updLine ? [`Update      ${updLine}`] : []), `Directory   ${client.directory}`, `Session     ${s ? (s.title || s.id) : "none"}`, ...(s ? [`Roots       ${roots?.[0] ?? "none"}`, ...(roots?.slice(1).map((root) => `            ${root}`) ?? [])] : []), ...(s?.forkedFrom ? [`Forked      ${forkSourceText(s.forkedFrom, store.state.sessions)!.replace(/^forked /, "")}`] : []), `Agent       ${s?.agent ?? "none"}`, `Model       ${s ? (modelReference(s) || "default") : "none"}`, `Thinking    ${s ? thinkingEffortLabel(s) : "default"}`, ...(cost ? [`Cost        ${cost} USD`] : []), ...(instructions ? [`Instructions  ${new TextEncoder().encode(instructions).length} bytes · ${firstLine || "(blank first line)"}`] : []), `Mode        ${canonicalMode(effectiveMode(store.state))}`, `Backend     ${backendText(store.state.backend, store.state.serverPid)}`, ...(web ? [`WebUI       ${web.url ? web.url.replace(/\/$/, "") : `unavailable: ${web.error ?? ""} · hya --port <N>`}`] : [])].join("\n")
    }
    const shown = text(), id = store.state.selected?.id
    store.set("statusText", shown); store.set("view", "status")
    // ACP can change instructions without sending a TUI session metadata update, so reread the session row.
    if (id) void client.getSession(id).then((row) => { store.syncSession(row); if (store.state.view === "status" && store.state.statusText === shown && store.state.selected?.id === id) store.set("statusText", text()) }, () => undefined)
  }),
  cmd("/permissions", "Pick the session's permission mode (default, accept_edits, plan, dont_ask, bypass, bundle modes), or set one directly", async ({ store, client, actions }, { args }) => { if (args[0]) { await actions.requestPermissionMode(args[0]); return }; const modes = await client.listPermissionModes(); store.set("permissionModes", modes); actions.openPicker({ title: "Permission mode", rows: modeRows(modes, effectiveMode(store.state)), onSelect: (r) => actions.requestPermissionMode(r.id) }) }, "[mode]", w1((c) => c.permissionModes ?? [])),
  cmd("/skills", "Open the Skills view: every skill of the scope by source, its file and body; u puts /skill:<name> into the input", ({ actions }, { argumentsText }) => actions.openSkills(argumentsText.trim()), "[filter]", w1((c) => c.backendCommands.filter((n) => n.startsWith(skillCommandPrefix)).map((n) => n.slice(skillCommandPrefix.length)))),
  cmd("/projects-sidebar", "Show or hide the left Projects sidebar. Without an argument it toggles what is visible now", ({ store, actions }, { args }) => { const shown = parseSwitch(args[0], store.state.structure.sidebar.enabled && projectsSidebarVisible(store.state.projectsSidebar, store.state.columns), "Usage: /projects-sidebar [on|off]"); if (shown && !extensionManager.hasSurface("projects")) { store.set("status", "Projects sidebar unavailable: no TUI bundles loaded"); return }; if (shown && !store.state.structure.sidebar.enabled) enableSidebar(actions); store.set("projectsSidebar", shown ? "open" : "closed"); store.set("status", `Projects sidebar ${projectsSidebarVisible(store.state.projectsSidebar, store.state.columns) ? "shown" : "hidden"}`) }, "[on|off]"),
  cmd("/trust", "Show Project trust and detected artifacts, or set trust in permissions.toml", ({ actions }, { args }) => actions.projectTrust(args), "[all|limited|none]", w1(() => ["all", "limited", "none"])),
  cmd("/interactions", "Show pending permissions and questions", async ({ store, actions }) => { store.set("view", "interactions"); await actions.refresh() }),
  cmd("/approve", "Allow a pending permission request", async (c, { args }) => { if (!args[0]) throw new Error("Usage: /approve <interaction id>"); await respondPerm(c, args[0], true) }, "<interaction id>", w1((c) => c.interactions)),
  cmd("/deny", "Reject a pending permission request", async (c, { args }) => { if (!args[0]) throw new Error("Usage: /deny <interaction id>"); await respondPerm(c, args[0], false) }, "<interaction id>", w1((c) => c.interactions)),
  cmd("/answer", "Answer a pending question", async (c, { args }) => { if (!args[0] || args.length < 2) throw new Error("Usage: /answer <interaction id> <text>"); const i = c.store.state.interactions.find((r) => r.id === args[0]); if (!i) throw new Error(`No pending interaction ${args[0]}`); await answerPrompt(c, i, { kind: "answer", answer: args.slice(1).join(" ") }) }, "<interaction id> <text>", w1((c) => c.interactions)),
  cmd("/connect-remote", "Pair with a workstation (hidden URL entry), reconnect with @name, or open a relay link", ({ actions }, { args }) => actions.connectRemote(args), "[link|@name] [--name NAME] [--transport auto|grpc|ws] [--relay-ca <pem>]", ({ current, head }) => current.startsWith("--") ? matchValues(head, current, ["--name", "--transport", "--relay-ca"]) : []),
  cmd("/sidebar", "Show or hide the sidebar", ({ store, actions }, { args }) => { const comp = store.state.structure.sidebar.enabled, shown = parseSwitch(args[0], comp && sidebarVisible(store.state.sidebar, store.state.columns), "Usage: /sidebar [on|off]"); if (shown && extensionManager.bare()) { store.set("status", "Sidebar unavailable: no TUI bundles loaded"); return }; if (shown && !comp) enableSidebar(actions); if (shown && store.state.columns < layoutBreakpoints.sidebar) { store.set("status", sidebarTooNarrowNotice); return }; store.set("sidebar", shown ? "auto" : "closed"); store.set("status", `Sidebar ${shown ? "shown" : "hidden"}`) }, "[on|off]", w1(() => sw)),
  cmd("/thinking", "Expand or collapse reasoning blocks", ({ store }, { args }) => { const on = parseSwitch(args[0], store.state.thinking, "Usage: /thinking [on|off]"); store.setThinking(on); store.set("status", `Reasoning ${on ? "expanded" : "collapsed"}`) }, "[on|off]", w1(() => sw)),
  cmd("/tools", "Expand or collapse tool call cards", ({ store }, { args }) => { const on = parseSwitch(args[0], store.state.tools ?? false, "Usage: /tools [on|off]"); store.setTools(on); store.set("status", `Tool calls ${on ? "expanded" : "collapsed"}`) }, "[on|off]", w1(() => sw)),
  cmd("/theme", "Pick the color theme (live preview while moving; Enter keeps and saves it, Esc restores)", ({ store, actions }) => { const prev = themeSetting(), mode = terminalThemeMode(); actions.openPicker({ title: "Theme", hint: "↑↓ previews · Enter keeps and saves · Esc restores · type to filter", rows: [{ id: autoThemeSetting, label: "Auto", tag: mode ?? "auto", detail: `Follow the terminal background: ${mode ? `${mode} now, so ${themes[autoThemeFor(mode)].label}` : "not reported yet, so hya"} (light → Light, dark → hya)`, current: prev === autoThemeSetting }, ...(Object.values(themes) as ThemeDefinition[]).map((t) => ({ id: t.name, label: t.label, tag: t.kind, detail: t.description, current: t.name === prev }))], onHighlight: (r) => { setTheme(resolveThemeSetting(r.id)) }, onCancel: () => { setThemeSetting(prev) }, onSelect: (r) => { if (!setThemeSetting(r.id)) throw new Error(`Unknown theme ${r.id}`); try { actions.savePreferences({ theme: r.id }); store.set("status", `Theme → ${r.label}`) } catch (e) { store.set("status", `Theme → ${r.label} · not saved: ${e instanceof Error ? e.message : String(e)}`) } } }) }),
  cmd("/copy", "Copy the last assistant reply's text to the clipboard (OSC 52)", ({ store, actions }) => { const t = lastReplyText(transcriptViews(store.state)); store.set("status", t === undefined ? "Nothing to copy: no assistant reply yet" : copyNotice(t, actions.copyText(t))) }),
  savedToggle("/vim", "Turn vim mode in the input on or off (saved); Esc switches to normal mode", "vim", (s) => s.vim, (st, v) => st.setVim(v), (v) => v ? "Vim mode on · Esc for normal mode, i to insert" : "Vim mode off"),
  savedToggle("/notifications", "Turn desktop notifications on or off (saved): a turn finishing, or a permission/question ask, while the terminal is unfocused", "notifications", (s) => s.notifications, (st, v) => st.set("notifications", v), (v) => `Desktop notifications ${v ? "on" : "off"}`),
  cmd("/to-background", "Quit the TUI at once and leave the session running on the backend daemon, not archived (Ctrl+D on an empty input). Not in a WebUI tab: close the tab instead", toBackground, undefined, undefined, true),
  cmd("/api", "List all v2 HTTP operations, or call one", async ({ store, client }, { args, text }) => { store.set("view", "api"); if (args.length) { const req = parseApiCommand(text); store.set("apiOutput", `${req.method} ${req.path}\n\n${brief(await client.request(req.method, req.path, req.body))}\n\n/api shows the operation catalog.`) } else store.set("apiOutput", `Use /api METHOD /v2/path [JSON object].\n\n${operations()}`) }, "[METHOD /v2/path [JSON object]]", ({ words, current, head }, c) => words.length === 1 ? matchValues(head, current, ["GET", "POST", "PUT", "PATCH", "DELETE"]) : words.length === 2 ? matchValues(head, current, c.apiOperations.filter((o) => o.startsWith(`${words[0]!.toUpperCase()} `)).map((o) => o.slice(words[0]!.length + 1))) : []),
]

export const unknownCommandMessage = (name: string, localNames: readonly string[], backend: readonly CommandSummary[]) => name.startsWith(skillCommandPrefix) ? `Unknown skill ${name.slice(skillCommandPrefix.length) || "(no name)"} · /skills lists them` : (() => { const c = closestCommand(name, [...localNames.map((n) => n.slice(1)), ...backend.map((x) => x.name)]); return `Unknown command /${name}${c ? ` · did you mean /${c}?` : ""} · / lists commands` })()
export async function backendCommand(ctx: CommandContext, inv: CommandInvocation): Promise<void> {
  const { store, client, actions } = ctx, name = inv.name.slice(1)
  let known: boolean | undefined = store.state.backendCommands.some((c) => c.name === name) ? true : undefined
  if (!known) { try { const cmds = await client.listCommands(store.state.selected?.id); store.set("backendCommands", cmds); known = cmds.some((c) => c.name === name) } catch {} }
  if (known === false) { if (looksLikePath(inv.name) && actions.sendPrompt) { await actions.sendPrompt(inv.text); return }; throw new Error(unknownCommandMessage(name, ctx.registry?.names() ?? [], store.state.backendCommands)) }
  if (store.state.selected?.parent) { store.set("status", revertReadOnlyStatus); return }
  if (!store.state.selected) await actions.newSession()
  const sel = store.state.selected; if (!sel) throw new Error("Session creation failed")
  // Like a prompt, the command marks its session used before the request, so /exit archives it even while the turn is being created.
  actions.sessionUsed(sel.id)
  const turn = await client.createCommandTurn(sel.id, name, inv.argumentsText)
  if (!name.startsWith(skillCommandPrefix)) store.rememberCommand(turn.id, inv.text)
  store.set("turnId", turn.id); if (!turn.id) store.set("status", `Command ${name} finished`); actions.scheduleRefresh()
}
export const createCommandRegistry = () => { const r = new CommandRegistry(backendCommand); for (const s of nativeCommandSpecs()) r.register(s); return r }

export const helpGroups = ["Composer", "Vim", "Transcript", "Turns", "Prompts", "Modes", "Pickers", "Layout", "Providers", "Diff", "Mcp", "Bundles", "Rules", "Agents", "Skills", "Views", "App", "Commands"] as const
export type HelpGroup = (typeof helpGroups)[number]
export interface HelpRow { group: HelpGroup; keys: string; description: string; source?: "local" | "server" | "skill" }
export const helpPickerHint = "↑↓ scroll · type to filter (a key, a command, or a group) · Esc closes"
const actionGroups: Record<KeyAction, HelpGroup> = { interrupt: "Turns", quit: "App", eof: "App", complete: "Composer", openCommands: "Composer", focusPaneLeft: "Views", focusPaneRight: "Views", focusPaneUp: "Views", focusPaneDown: "Views", cycleMode: "Modes", reviewPending: "Prompts", refresh: "Views", toggleSidebar: "Views", toggleProjectsCapture: "Views", toggleThinking: "Views", toggleTools: "Views", pageUp: "Transcript", pageDown: "Transcript", scrollTop: "Transcript", scrollBottom: "Transcript", help: "Views", chord: "Composer", externalEditor: "Composer", pasteClipboard: "Composer", undo: "Turns", redo: "Turns", fork: "Turns" }
const keyNames: Record<string, string> = { return: "Enter", kpenter: "Keypad Enter", linefeed: "Ctrl+J", home: "Home", end: "End" }
export const composerKeyLabel = (b: ComposerKeyBinding) => b.name === "linefeed" ? "Ctrl+J" : `${b.ctrl ? "Ctrl+" : ""}${b.meta ? "Alt+" : ""}${b.shift ? "Shift+" : ""}${keyNames[b.name] ?? (b.name.length === 1 ? b.name.toUpperCase() : b.name)}`
const editDesc: Partial<Record<TextareaAction, string>> = { submit: "Send the input (a prompt or !command)", newline: "Insert a newline (WebUI and terminals that report Shift+Enter; otherwise use Ctrl+J or Alt+Enter)", "move-up": "Cursor up one row; on the first row, recall the previous prompt (like Up)", "move-down": "Cursor down one row; on the last row while browsing history, the next prompt (like Down)", "visual-line-home": "Cursor to the start of the line (Home also scrolls to the top when the input is empty)", "visual-line-end": "Cursor to the end of the line (End also scrolls to the bottom when the input is empty)" }
const hr = (group: HelpGroup, rows: [string, string][]): HelpRow[] => rows.map(([keys, description]) => ({ group, keys, description }))
const staticHelp: HelpRow[] = [
  ...hr("Layout", [["Up / Down", "Layout pane: select a tree node or action"], ["Left / Right", "Layout pane: select parent or first child"], ["Shift+Up / Shift+Down", "Layout tree: bubble the cursor node to the previous / next sibling, preserving its size"], ["Home / End", "Layout pane: select first or last row"], ["Enter", "Layout pane: edit the selected node, choose an action, or save a weight"], ["Shift+Enter / Space / Ctrl+J / Linefeed", "Layout tree: mark/unmark the cursor node; WebUI Shift+Enter arrives as line feed"], ["i", "Layout tree: insert before the cursor; at root choose a child position"], ["w", "Layout tree: start wrapping the marked node, otherwise the cursor node"], ["r / c", "Layout wrap prefix: choose row or column"], ["Tab", "Layout direct wrap chooser: toggle new pane before/after the target"], ["Esc", "Layout pane: cancel a form/prefix, return to the tree, or clear the mark"], ["Backspace / Delete", "Layout tree: remove marked/cursor auxiliary pane; groups ask confirmation. Weight form: erase text"]]),
  ...hr("Vim", [["Esc", "Insert mode: switch to normal mode (an open list closes first). Normal mode: the usual Esc (deny a prompt, cancel the turn, clear the input)"], ["i a I A o O", "Insert at / after the cursor, at the first non-blank / line end, on a new line below / above"], ["h j k l", "Left, down, up, right; a count repeats any motion (3w, 2j)"], ["w b e", "Next word, previous word, end of word"], ["0 ^ $", "Line start, first non-blank, last character"], ["gg / G", "First / last line (a count picks the line: 3G)"], ["x / dd / D", "Delete the character, the line (a count: 2dd), to the line end"], ["d c y + motion", "Delete / change / yank over a motion (dw de db d$ cw cb y$); dd cc yy take lines"], ["C / s / S", "Change to the line end, the character, the line"], ["p / P", "Put the last deleted or yanked text after / before the cursor (lines below / above)"], ["u / Ctrl+R", "Undo / redo"], ["Enter", "Send the input (normal mode)"]]),
  ...hr("Transcript", [["Mouse drag", "Select text; on release it is copied to the clipboard (OSC 52) and the status line says Copied N chars"], ["Mouse wheel", "Scroll the transcript"], ["Click Thinking / a tool card", "Expand or collapse that block; a task card opens the subagent's session"]]),
  ...hr("Views", [["Drag a sidebar border", "Resize the pane beside it (the right sidebar stays at least 29 columns); the width is saved with the layout"]]),
  ...hr("Prompts", [["Project Trust: Up / Down, Enter, Esc", "Choose Trust All or Limited to save in permissions.toml. Do not trust or Esc declines this opening. /trust none saves a block."], ["1 / 2 / 3", "Permission prompt, input empty: allow once / always allow / deny"], ["1–6", "Grouped approval: step / turn / session / always (when offered) / deny / review individually"], ["PgUp / PgDn", "Grouped approval: scroll long patterns and subjects"], ["Space / x", "Grouped approval: toggle subjects / advance to the next page"], ["1-9", "Question prompt, input empty: pick that option"], ["Up / Down, Enter", "Move the highlighted option, choose it"], ["text + Enter", "Question prompt: answer with the typed text"], ["Esc", "Input empty: deny the permission / reject the question"]]),
]
const srcMap: Record<CommandEntry["source"], NonNullable<HelpRow["source"]>> = { local: "local", extension: "local", command: "server", skill: "skill" }
export function helpRows(commands: readonly CommandEntry[]): HelpRow[] {
  const byAct = new Map<string, { labels: string[]; desc: string }>()
  for (const b of composerKeyBindings) { const l = composerKeyLabel(b); if (isKeyOverridden(l)) continue; const e = byAct.get(b.action) ?? { labels: [], desc: editDesc[b.action] ?? b.action }; if (!e.labels.includes(l)) e.labels.push(l); byAct.set(b.action, e) }
  const comp: HelpRow[] = []
  for (const e of byAct.values()) { let k = ""; for (const l of e.labels) { if (k && `${k} / ${l}`.length > 26) { comp.push({ group: "Composer", keys: k, description: e.desc }); k = l } else k = k ? `${k} / ${l}` : l }; if (k) comp.push({ group: "Composer", keys: k, description: e.desc }) }
  const rows: HelpRow[] = [
    ...comp, ...hr("Composer", [["Up / Down", "On the first wrapped row: previous prompt (from a ! draft, previous ! command); on the last row while browsing: next prompt, then your draft; in the command pane: move suggestions"], ["Shift+Up / Down", "In the command pane: previous / next submitted command"], ["Command pane: Esc", "Return to the prior input, keeping the command draft"], ["Command pane: Enter", "Run the typed command; a suggestion is taken instead when it completes the typed name or was picked with Up / Down / Shift+Tab, and one that needs an argument is completed rather than run"], ["!<command>", "Run a shell command in the session (ShellTurn)"], ["@<text>", "Pick a file path to reference (Up/Down, Tab/Enter insert, Esc closes)"]]),
    ...staticHelp, ...keyBindings.filter((b) => !isKeyOverridden(b.label)).map((b) => ({ group: actionGroups[b.action], keys: b.label, description: b.description })),
    ...hr("Pickers", [["Up / Down, Shift+Tab / Tab", "Move the highlight (wraps around)"], ["Enter, click", "Choose the highlighted row"], ["type, Backspace, Ctrl+U", "Filter the rows, widen, clear the filter"], ["Esc", "Close the picker (Ctrl+C closes it too and keeps its quit meaning)"], ...sessionPickerActions.map((a): [string, string] => [a.label.split(" ")[0]!, `/sessions: ${a.label}${a.prompt === "confirm" ? " (asks to confirm)" : a.prompt === "value" ? " (edit inline, Enter saves)" : ""}`])]),
    ...viewKeyHelp, ...commands.map((e): HelpRow => ({ group: "Commands", keys: `${e.name}${e.argumentHint ? ` ${e.argumentHint}` : ""}`, description: e.description, source: srcMap[e.source] })),
    ...Object.entries(customKeybindings()).filter((e): e is [string, NonNullable<typeof e[1]>] => e[1] !== null).map(([keys, b]): HelpRow => ({ group: "Views", keys, description: `Run ${b.command} (${b.scope}; custom /keybind shortcut)` })),
  ]
  return rows.map((r, i) => ({ r, i })).sort((a, b) => helpGroups.indexOf(a.r.group) - helpGroups.indexOf(b.r.group) || a.i - b.i).map((x) => x.r)
}
export const helpPickerRows = (cmds: readonly CommandEntry[]): PickerRow[] => helpRows(cmds).map((r) => ({ id: `${r.group}:${r.keys}`, label: r.keys, tag: r.source ?? r.group.toLowerCase(), detail: r.description }))
