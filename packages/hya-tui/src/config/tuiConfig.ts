import { existsSync, mkdirSync, readFileSync, renameSync, rmSync, writeFileSync } from "node:fs"
import { basename, dirname, join } from "node:path"
import { sandboxPolicies, type SandboxPolicy } from "../extensions/sandbox"
import { validateCustomKeybindings, type CustomKeybindings } from "../keyBindings"
import { hyaConfigDir, hyaProfileStateDir } from "../paths"
import { extensionPanelKey, parsePaneLayout, type PaneLayout } from "../state/panes"
import { autoThemeSetting, findTheme } from "../theme"

export const statusSegments = ["model", "mode", "ctx", "connection", "agent", "cwd", "git", "tokens", "jobs", "session"] as const
export type StatusSegment = typeof statusSegments[number]
export const defaultSegments: readonly StatusSegment[] = ["model", "mode", "cwd", "git", "ctx", "tokens", "jobs"]
export const startupSections = ["context", "skills", "commands", "mcp", "bundles", "extensions"] as const
export type StartupSection = typeof startupSections[number]
export interface TuiStructure { startup: { enabled: boolean; resources: "compact" | "full"; sections: StartupSection[]; quiet: boolean }; todos: { enabled: boolean; max_rows: number }; subagents: { enabled: boolean }; statusline: { enabled: boolean; segments: StatusSegment[]; placement: "below" | "band" }; composer: { style: "box" | "band"; border_info: StatusSegment[]; paste: { collapse_lines: number; collapse_chars: number; wrap: boolean; image_resize: boolean } }; sidebar: { enabled: boolean }; commands: { skill_commands: boolean } }
export type ComponentName = keyof TuiStructure
export const switchableComponents = ["startup", "statusline", "todos", "subagents", "sidebar"] as const satisfies readonly ComponentName[]
export const builtinPresetNames = ["minimal", "statusline", "dock", "workspace"] as const
export type BuiltinPreset = typeof builtinPresetNames[number]
export const defaultPreset: BuiltinPreset = "statusline", availablePresets: readonly BuiltinPreset[] = builtinPresetNames
export const isBuiltinPreset = (n: string): n is BuiltinPreset => (builtinPresetNames as readonly string[]).includes(n)
export const presetDescriptions: Record<BuiltinPreset, string> = { minimal: "transcript and input; model and mode on the input border", statusline: "transcript, input, and one status row below it (default)", dock: "status band right above a ╰─ input, with open todo and running subagent rows", workspace: "the tiled workspace: Projects, Sessions, Todos, Context sidebars and the layout tree" }
export function builtinPreset(name: BuiltinPreset): TuiStructure {
  const s: TuiStructure = { startup: { enabled: true, resources: "compact", sections: [...startupSections], quiet: false }, todos: { enabled: false, max_rows: 3 }, subagents: { enabled: false }, statusline: { enabled: true, segments: [...defaultSegments], placement: "below" }, composer: { style: "box", border_info: [], paste: { collapse_lines: 10, collapse_chars: 1000, wrap: true, image_resize: true } }, sidebar: { enabled: false }, commands: { skill_commands: true } }
  if (name === "minimal") { s.statusline.enabled = false; s.composer.border_info = ["model", "mode"] }
  else if (name === "dock") { s.composer.style = "band"; s.statusline.placement = "band"; s.todos.enabled = s.subagents.enabled = true }
  else if (name === "workspace") s.sidebar.enabled = s.todos.enabled = s.subagents.enabled = true
  return s
}

export const tuiTomlEnv = "HYA_TUI_TOML", tuiConfigVersion = 2, maxPresetDepth = 8
export interface LoadedTuiConfig { path: string; exists: boolean; raw?: Record<string, unknown>; warnings: string[] }
export interface SessionOverrides { preset?: string; enabled?: Partial<Record<typeof switchableComponents[number], boolean>> }
export type DeclarativePreferences = Pick<TuiPreferences, "theme" | "vim" | "notifications" | "permissionMode" | "keybindings">
export type PaneSettings = Record<string, Record<string, unknown> & { enabled?: boolean }>
export interface ResolvedTuiConfig { preferences: DeclarativePreferences; panes: PaneSettings; preset: string; presetSource: "default" | "tui.toml" | "this session"; chain: string[]; structure: TuiStructure; sources: Record<string, string>; warnings: string[] }

const isTable = (v: unknown): v is Record<string, unknown> => typeof v === "object" && v !== null && !Array.isArray(v)
const parseMsg = (e: unknown) => (e instanceof Error ? e.message : String(e)).replace(/^TOML Parse error:\s*/, "")
export const tuiConfigPath = (env: Record<string, string | undefined>) => env[tuiTomlEnv] || (env.HYA_TUI_CONFIG ? join(dirname(env.HYA_TUI_CONFIG), "tui.toml") : join(hyaConfigDir(env) ?? ".config/hya", "tui.toml"))
export function tomlErrorLine(source: string, message: string): number | undefined {
  const lines = source.split("\n")
  for (let n = 1; n <= Math.min(lines.length, 2000); n++) { try { Bun.TOML.parse(`${lines.slice(0, n).join("\n")}\n`) } catch (e) { if (parseMsg(e) === message) return n } }
}
export function parseTuiConfig(source: string, path: string): Pick<LoadedTuiConfig, "raw" | "warnings"> {
  try { const raw: unknown = Bun.TOML.parse(source); return isTable(raw) ? { raw, warnings: [] } : { warnings: [`Ignored ${path}: not a TOML table`] } }
  catch (e) { const msg = parseMsg(e), line = tomlErrorLine(source, msg); return { warnings: [`Ignored ${path}${line ? ` (line ${line})` : ""}: ${msg}; using the ${defaultPreset} preset`] } }
}
export const loadTuiConfig = (path: string): LoadedTuiConfig => { try { return { path, exists: true, ...parseTuiConfig(readFileSync(path, "utf8"), path) } } catch (e) { return (e as NodeJS.ErrnoException).code === "ENOENT" ? { path, exists: false, warnings: [] } : { path, exists: true, warnings: [`Ignored unreadable ${path}: ${e instanceof Error ? e.message : String(e)}`] } } }

type Rule = { read(v: unknown): unknown; expected: string; list?: { known: readonly string[]; noun: string } }
type TableRule = { table: Record<string, Rule> }
const bool: Rule = { read: (v) => typeof v === "boolean" ? v : undefined, expected: "true or false" }
const int = (min: number, max = Number.MAX_SAFE_INTEGER): Rule => ({ read: (v) => Number.isInteger(v) && (v as number) >= min && (v as number) <= max ? v : undefined, expected: max === Number.MAX_SAFE_INTEGER ? `an integer ≥ ${min}` : `an integer from ${min} to ${max}` })
const oneOf = (vs: readonly string[]): Rule => ({ read: (v) => typeof v === "string" && vs.includes(v) ? v : undefined, expected: vs.map((x) => JSON.stringify(x)).join(" or ") })
const listOf = (known: readonly string[], noun: string): Rule => ({ read: (v) => Array.isArray(v) && v.every((x) => typeof x === "string") ? v : undefined, expected: `an array of ${noun} names (${known.join(", ")})`, list: { known, noun } })
const rules: Record<ComponentName, Record<string, Rule | TableRule>> = {
  startup: { enabled: bool, resources: oneOf(["compact", "full"]), sections: listOf(startupSections, "section"), quiet: bool },
  todos: { enabled: bool, max_rows: int(1, 6) }, subagents: { enabled: bool },
  statusline: { enabled: bool, segments: listOf(statusSegments, "segment"), placement: oneOf(["below", "band"]) },
  composer: { style: oneOf(["box", "band"]), border_info: listOf(statusSegments, "segment"), paste: { table: { collapse_lines: int(0), collapse_chars: int(1), wrap: bool, image_resize: bool } } },
  sidebar: { enabled: bool }, commands: { skill_commands: bool },
}
const laterKeys: Record<ComponentName, readonly string[]> = { startup: [], todos: [], subagents: [], statusline: [], composer: ["attachments"], sidebar: ["left", "right", "min_columns"], commands: [] }
const laterComponents = ["layout", "transcript"] as const, prefKeys = ["theme", "vim", "notifications", "permission_mode", "keys"], compNames = Object.keys(rules) as ComponentName[]
const notSupported = (k: string) => `${k} is not supported in this version; ignored`

function applyTable(target: Record<string, unknown>, tr: Record<string, Rule | TableRule>, later: readonly string[], sources: Record<string, string>, warnings: string[], table: Record<string, unknown>, layer: string, prefix: string, path: string) {
  for (const [k, v] of Object.entries(table)) {
    const name = `${prefix}.${k}`, rule = tr[k]
    if (!Object.hasOwn(tr, k) || !rule) { warnings.push(later.includes(k) ? notSupported(name) : `Unknown key ${name}; ignored`); continue }
    if ("table" in rule) { if (!isTable(v)) warnings.push(`${name} must be a table; ignored`); else applyTable(target[k] as Record<string, unknown>, rule.table, [], sources, warnings, v, layer, name, `${path}.${k}`); continue }
    const val = rule.read(v); if (val === undefined) { warnings.push(`${name}: expected ${rule.expected}; ignored`); continue }
    if (rule.list) { const names = val as string[], bad = names.filter((x) => !rule.list!.known.includes(x)); if (bad.length) warnings.push(`${name}: unknown ${rule.list.noun}${bad.length === 1 ? "" : "s"} ${bad.join(", ")}; ignored`); target[k] = [...new Set(names.filter((x) => !bad.includes(x)))] }
    else target[k] = val
    sources[`${path}.${k}`] = layer
  }
}
const applyComp = (s: TuiStructure, src: Record<string, string>, w: string[], c: ComponentName, t: unknown, layer: string, pfx: string) => isTable(t) ? applyTable(s[c] as unknown as Record<string, unknown>, rules[c], laterKeys[c], src, w, t, layer, `${pfx}${c}`, c) : w.push(`${pfx}${c} must be a table; ignored`)
function applyPanes(panes: PaneSettings, val: unknown, warnings: string[], pfx: string) {
  if (!isTable(val)) { warnings.push(`${pfx}panes must be a table; ignored`); return }
  for (const [k, st] of Object.entries(val)) {
    const name = `${pfx}panes.${k}`; if (!extensionPanelKey.test(k) || !isTable(st)) { warnings.push(`${name}: expected a "<bundle>#<pane>" table; ignored`); continue }
    const { enabled, ...rest } = st; if (enabled !== undefined && typeof enabled !== "boolean") warnings.push(`${name}.enabled: expected true or false; ignored`)
    panes[k] = { ...panes[k], ...rest, ...(typeof enabled === "boolean" ? { enabled } : {}) }
  }
}
function userPresets(raw: Record<string, unknown>, warnings: string[]): Map<string, Record<string, unknown>> {
  const out = new Map<string, Record<string, unknown>>(); if (raw.presets === undefined) return out
  if (!isTable(raw.presets)) { warnings.push("presets must be a table of named presets; ignored"); return out }
  for (const [n, t] of Object.entries(raw.presets)) { if (isBuiltinPreset(n)) warnings.push(`presets.${n}: ${n} is a built-in preset; choose another name. Ignored`); else if (!isTable(t)) warnings.push(`presets.${n} must be a table; ignored`); else out.set(n, t) }
  return out
}
export function structureEntries(structure: TuiStructure): [string, unknown][] {
  const out: [string, unknown][] = [], walk = (v: Record<string, unknown>, pfx: string) => { for (const [k, x] of Object.entries(v)) isTable(x) ? walk(x, `${pfx}.${k}`) : out.push([`${pfx}.${k}`, x]) }
  for (const c of compNames) walk(structure[c] as unknown as Record<string, unknown>, c); return out
}
export const presetNames = (raw?: Record<string, unknown>) => [...availablePresets, ...(raw ? userPresets(raw, []).keys() : [])]

export function resolveTuiConfig(raw: Record<string, unknown> | undefined, session: SessionOverrides = {}): ResolvedTuiConfig {
  const warnings: string[] = [], file = raw ?? {}
  for (const [k, v] of Object.entries(file)) {
    if (k === "version") { if (!Number.isInteger(v)) warnings.push("version must be an integer; ignored"); else if ((v as number) > tuiConfigVersion) warnings.push(`version ${v} is newer than this TUI (${tuiConfigVersion}); reading the keys it knows`) }
    else if (k === "preset") { if (typeof v !== "string") warnings.push(`preset must be a preset name; using ${defaultPreset}`) }
    else if (k !== "presets" && k !== "panes" && !prefKeys.includes(k) && !(compNames as string[]).includes(k)) warnings.push((laterComponents as readonly string[]).includes(k) ? notSupported(`[${k}]`) : `Unknown key ${k}; ignored`)
  }
  const presets = userPresets(file, warnings), filePreset = typeof file.preset === "string" ? file.preset : undefined
  let preset = session.preset ?? filePreset ?? defaultPreset, presetSource: ResolvedTuiConfig["presetSource"] = session.preset ? "this session" : filePreset ? "tui.toml" : "default"
  const layers: { name: string; table: Record<string, unknown> }[] = []; let cur = preset, base: BuiltinPreset | undefined
  for (;;) {
    if (isBuiltinPreset(cur)) { base = cur; break }
    const tbl = presets.get(cur)
    if (!tbl) { warnings.push(`Unknown preset ${cur}; using ${defaultPreset}`); break }
    if (layers.some((l) => l.name === cur)) { warnings.push(`presets.${cur}: extends cycle (${[...layers.map((l) => l.name).reverse(), cur].join(" → ")}); using ${defaultPreset}`); break }
    if (layers.length >= maxPresetDepth) { warnings.push(`preset ${preset}: more than ${maxPresetDepth} presets in its extends chain; using ${defaultPreset}`); break }
    layers.unshift({ name: cur, table: tbl })
    if (tbl.extends !== undefined && typeof tbl.extends !== "string") warnings.push(`presets.${cur}.extends must be a preset name; extending ${defaultPreset}`)
    cur = typeof tbl.extends === "string" ? tbl.extends : defaultPreset
  }
  if (!base) { preset = defaultPreset; presetSource = "default"; base = defaultPreset; layers.length = 0 }
  const structure = builtinPreset(base), panes: PaneSettings = {}, sources = Object.fromEntries(structureEntries(structure).map(([k]) => [k, `preset ${base}`]))
  for (const l of layers) for (const [k, v] of Object.entries(l.table)) {
    if (k === "extends") continue; const pfx = `presets.${l.name}.`
    if ((compNames as string[]).includes(k)) applyComp(structure, sources, warnings, k as ComponentName, v, `preset ${l.name}`, pfx)
    else if (k === "panes") applyPanes(panes, v, warnings, pfx)
    else warnings.push((laterComponents as readonly string[]).includes(k) ? notSupported(`${pfx}${k}`) : `Unknown key ${pfx}${k}; ignored`)
  }
  for (const c of compNames) if (file[c] !== undefined) applyComp(structure, sources, warnings, c, file[c], "tui.toml", "")
  for (const [c, en] of Object.entries(session.enabled ?? {})) if (en !== undefined) { structure[c as typeof switchableComponents[number]].enabled = en; sources[`${c}.enabled`] = "this session" }
  if (file.panes !== undefined) applyPanes(panes, file.panes, warnings, "")
  const preferences: DeclarativePreferences = {}
  if (file.theme !== undefined) { if (typeof file.theme === "string" && (file.theme === autoThemeSetting || findTheme(file.theme))) preferences.theme = file.theme; else warnings.push("theme: expected auto or a known theme name; ignored") }
  for (const k of ["vim", "notifications"] as const) if (file[k] !== undefined) { if (typeof file[k] === "boolean") preferences[k] = file[k] as boolean; else warnings.push(`${k}: expected true or false; ignored`) }
  if (file.permission_mode !== undefined) { if (typeof file.permission_mode === "string" && file.permission_mode.trim()) preferences.permissionMode = file.permission_mode; else warnings.push("permission_mode: expected a non-empty string; ignored") }
  if (file.keys !== undefined) {
    if (!isTable(file.keys)) warnings.push("keys must be a table; ignored")
    else { let acc: Record<string, unknown> = {}, bindings = {}; for (const [k, b] of Object.entries(file.keys)) { try { const n = { ...acc, [k]: b }; bindings = validateCustomKeybindings(n); acc = n } catch (e) { warnings.push(`keys.${k}: ${(e as Error).message}; ignored`) } }; preferences.keybindings = bindings }
  }
  return { preferences, panes, preset, presetSource, chain: [...layers.map((l) => l.name).reverse(), base], structure, sources, warnings }
}
export const tuiConfigTemplate = () => [`#:schema https://hya.ed-aisys.com/schema/v3/tui.json`, `version = ${tuiConfigVersion}`, `# theme = "hya" | vim = false | notifications = true | permission_mode = "default"`, `# Built-in presets:`, ...builtinPresetNames.map((n) => `#   ${n.padEnd(10)} ${presetDescriptions[n]}`), `# preset = "${defaultPreset}"`, `# [presets.focus]\n# extends = "minimal"\n# statusline = { enabled = true, segments = ["model", "mode", "ctx"] }`, `# [keys]\n# F6 = { command = "/layout focus left", scope = "workspace" }`, `# [panes."hya/multi-agent#subagents"]\n# enabled = true`, `[startup]\n# enabled = true\n# resources = "compact"\n# sections = [${startupSections.map((s) => `"${s}"`).join(", ")}]\n# quiet = false`, `[todos]\n# enabled = false\n# max_rows = 3`, `[subagents]\n# enabled = false`, `[statusline]\n# enabled = true\n# segments = ["model", "mode", "cwd", "git", "ctx", "tokens", "jobs"]\n# placement = "below"`, `[composer]\n# style = "box"\n# border_info = []`, `[composer.paste]\n# collapse_lines = 10\n# collapse_chars = 1000\n# wrap = true\n# image_resize = true`, `[sidebar]\n# enabled = false`, `[commands]\n# skill_commands = true\n`].join("\n")
export function initTuiConfig(path: string): void { if (existsSync(path)) throw new Error(`${path} already exists; /config edit opens it`); mkdirSync(dirname(path), { recursive: true }); writeFileSync(path, tuiConfigTemplate(), { flag: "wx" }) }

export interface TuiPreferences { keybindings?: CustomKeybindings; theme?: string; vim?: boolean; notifications?: boolean; permissionMode?: string; paneLayout?: PaneLayout; extensionEnabled?: Record<string, boolean>; extensionSandbox?: SandboxPolicy; extensionTrusted?: Record<string, boolean>; seenNotices?: string[] }
export interface LoadedPreferences { preferences: TuiPreferences; warning?: string }
export const preferencesEnv = "HYA_TUI_STATE"

const isBoolMap = (v: unknown) => isTable(v) && Object.values(v).every((x) => typeof x === "boolean")
const validators: Record<keyof TuiPreferences, (v: unknown) => boolean> = {
  keybindings: (v) => { try { validateCustomKeybindings(v); return true } catch { return false } },
  theme: (v) => typeof v === "string" && v.length > 0, vim: (v) => typeof v === "boolean", notifications: (v) => typeof v === "boolean",
  permissionMode: (v) => typeof v === "string" && v.trim().length > 0, paneLayout: (v) => parsePaneLayout(v) !== undefined,
  extensionEnabled: isBoolMap, extensionSandbox: (v) => sandboxPolicies.includes(v as SandboxPolicy), extensionTrusted: isBoolMap,
  seenNotices: (v) => Array.isArray(v) && v.every((x) => typeof x === "string"),
}
export const preferencesPath = (env: Record<string, string | undefined>) => env[preferencesEnv] || env.HYA_TUI_CONFIG || join(hyaProfileStateDir(env), "tui-state.json")
function readRaw(path: string): Record<string, unknown> | undefined | null {
  let text: string; try { text = readFileSync(path, "utf8") } catch (e) { return (e as NodeJS.ErrnoException).code === "ENOENT" ? undefined : null }
  try { const v: unknown = JSON.parse(text); return isTable(v) ? v : null } catch { return null }
}
export function loadPreferences(path: string): LoadedPreferences {
  const raw = readRaw(path)
  if (raw === undefined) return { preferences: {} }
  if (raw === null) return { preferences: {}, warning: `Ignored unreadable TUI preferences ${path}` }
  const prefs: Record<string, unknown> = {}; let warning: string | undefined
  for (const [k, ok] of Object.entries(validators)) {
    if (!(k in raw)) continue
    if (k === "keybindings") { try { prefs[k] = validateCustomKeybindings(raw[k]) } catch (e) { warning = `Ignored invalid keybindings in ${path}: ${String(e)}` } }
    else if (k === "paneLayout") { const l = parsePaneLayout(raw[k]); if (l) prefs[k] = l }
    else if (ok(raw[k])) prefs[k] = raw[k]
  }
  return { preferences: prefs as TuiPreferences, ...(warning ? { warning } : {}) }
}
export function loadPaneLayout(path: string): PaneLayout {
  const raw = readRaw(path)
  if (raw === undefined) throw new Error(`TUI preferences file not found: ${path}; save a layout first with /layout reset`)
  if (raw === null) throw new Error(`Cannot read TUI preferences JSON object: ${path}`)
  if (!("paneLayout" in raw)) throw new Error(`No paneLayout in ${path}; save a layout first with /layout reset`)
  const l = parsePaneLayout(raw.paneLayout); if (!l) throw new Error(`Invalid paneLayout in ${path}; see docs/tui.md#tiled-workspace`); return l
}
let writes = 0
export function savePreferences(path: string, patch: Partial<TuiPreferences>) {
  const next = { ...(readRaw(path) ?? {}), ...patch }, dir = dirname(path); mkdirSync(dir, { recursive: true })
  const temp = join(dir, `.${basename(path)}.${process.pid}.${++writes}.tmp`)
  try { writeFileSync(temp, `${JSON.stringify(next, null, 2)}\n`); renameSync(temp, path) } catch (e) { rmSync(temp, { force: true }); throw e }
}

export type SwitchableComponent = typeof switchableComponents[number]
export interface StructureControl { readonly path: string; resolved(): ResolvedTuiConfig; reload(): ResolvedTuiConfig; reloadPreference(t: "theme" | "keybindings"): string | undefined; preferredPermissionMode(): string | undefined; setPreset(name: string): void; setEnabled(c: SwitchableComponent, on: boolean): void; init(): void; edit(): Promise<string>; presets(): string[]; describe(): string }
