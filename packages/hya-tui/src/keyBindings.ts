import type { TextareaAction } from "@opentui/core"

export type KeyAction = "interrupt" | "quit" | "eof" | "complete" | "openCommands" | "focusPaneLeft" | "focusPaneRight" | "focusPaneUp" | "focusPaneDown" | "cycleMode" | "refresh" | "toggleSidebar" | "toggleProjectsCapture" | "toggleThinking" | "toggleTools" | "pageUp" | "pageDown" | "scrollTop" | "scrollBottom" | "help" | "chord" | "externalEditor" | "undo" | "redo" | "fork" | "reviewPending" | "pasteClipboard"
export type CommandBindingScope = "workspace" | "conversation"
export const bindingScopes = ["workspace", "conversation", "pane"] as const
export type BindingScope = (typeof bindingScopes)[number]
export type KeyLike = { name: string; ctrl: boolean; meta: boolean; super?: boolean; option?: boolean; shift: boolean; sequence: string }
export type KeyContext = { composerEmpty?: boolean; chord?: "ctrl+x" }
export type KeyBinding = { action: KeyAction; label: string; description: string; matches(key: KeyLike, ctx: KeyContext): boolean }
export type ComposerKeyBinding = { name: string; ctrl?: boolean; shift?: boolean; meta?: boolean; action: TextareaAction }
export type CommandKeybinding = { command: string; scope: CommandBindingScope }
export type CustomKeybindings = Record<string, CommandKeybinding | null>
export type BindingSetting = { id: KeyAction; scope: BindingScope; command?: string; keys: string[]; description: string; context: string }
type Shortcut = { label: string; key: KeyLike }

const plain = (k: KeyLike) => !k.ctrl && !k.meta && !k.option && !k.super && !k.shift
export const isShiftTab = (k: KeyLike) => (k.name === "tab" && k.shift && !k.ctrl && !k.meta) || k.sequence === "\x1b[Z"
const names: Record<string, string> = { esc: "escape", enter: "return", keypadenter: "kpenter", plus: "+", space: "space", pgup: "pageup", pgdn: "pagedown", arrowleft: "left", arrowright: "right", arrowup: "up", arrowdown: "down" }
const labels: Record<string, string> = { "+": "Plus", escape: "Esc", return: "Enter", linefeed: "Linefeed", kpenter: "KeypadEnter", pageup: "PgUp", pagedown: "PgDn", backspace: "Backspace", delete: "Delete", tab: "Tab" }
const namedKeys = new Set(["left", "right", "up", "down", "home", "end", "pageup", "pagedown", "escape", "return", "linefeed", "kpenter", "tab", "backspace", "delete", "space"]), ctrlAliases: Record<string, string> = { i: "tab", m: "return", j: "linefeed", h: "backspace" }

export function parseShortcut(text: string): Shortcut {
  const parts = text.toLowerCase().split("+"), raw = parts.pop() ?? "", name = names[raw] ?? raw
  const mods = parts.map((p) => p === "cmd" || p === "command" ? "super" : p === "control" ? "ctrl" : p === "meta" || p === "option" ? "alt" : p)
  if (new Set(mods).size !== mods.length || mods.some((p) => !["ctrl", "alt", "shift", "super"].includes(p))) throw new Error(`Invalid shortcut: ${text}`)
  const ctrl = mods.includes("ctrl"), meta = mods.includes("alt"), shift = mods.includes("shift"), sup = mods.includes("super")
  if (!namedKeys.has(name) && !/^f([1-9]|1[0-2])$/.test(name) && !/^[!-~]$/.test(name)) throw new Error(`Unknown shortcut key: ${text}`)
  return { label: `${ctrl ? "Ctrl+" : ""}${meta ? "Alt+" : ""}${shift ? "Shift+" : ""}${sup ? "Super+" : ""}${labels[name] ?? (name[0]!.toUpperCase() + name.slice(1))}`, key: { name, ctrl, meta, shift, super: sup, sequence: name } }
}
const equiv = (k: KeyLike): KeyLike[] => k.ctrl && !k.meta && !k.shift && !k.super && ctrlAliases[k.name] ? [k, { ...k, name: ctrlAliases[k.name]!, ctrl: false, sequence: "" }] : [k]
const matchesShortcut = (s: Shortcut, k: KeyLike) => equiv(s.key).some((e) => equiv(k).some((a) => ((e.name.length === 1 && !e.ctrl && !e.meta && !e.shift && !e.super && a.sequence === e.name) || (a.name === e.name && a.shift === e.shift)) && a.ctrl === e.ctrl && Boolean(a.meta || a.option) === e.meta && Boolean(a.super) === Boolean(e.super)))
export const sameShortcut = (a: string, b: string) => matchesShortcut(parseShortcut(a), parseShortcut(b).key)

let currentCustom: CustomKeybindings = {}, compiledCustom: { shortcut: Shortcut; binding: CommandKeybinding | null }[] = []
export function validateCustomKeybindings(value: unknown): CustomKeybindings {
  if (typeof value !== "object" || value === null || Array.isArray(value)) throw new Error("keybindings must be an object of shortcut labels to command bindings")
  const next: CustomKeybindings = {}
  for (const [text, binding] of Object.entries(value)) {
    const sc = parseShortcut(text)
    for (const prev of Object.keys(next)) if (prev !== sc.label && matchesShortcut(parseShortcut(prev), sc.key)) throw new Error(`${sc.label} shares a terminal key with ${prev}; keep one override`)
    if (Object.hasOwn(next, sc.label)) throw new Error(`Duplicate shortcut: ${sc.label}`)
    if (binding === null) { next[sc.label] = null; continue }
    if (typeof binding !== "object" || binding === null || Array.isArray(binding)) throw new Error(`Binding for ${text} must be an object`)
    const r = binding as Record<string, unknown>
    if (typeof r.command !== "string" || !/^\/[^\s/]+(?:[ \t].*)?$/.test(r.command) || /[\r\n\x00-\x1f\x7f]/.test(r.command)) throw new Error(`Binding for ${text} must contain a single slash command`)
    if (r.scope !== "workspace" && r.scope !== "conversation") throw new Error(`Binding for ${text} needs scope workspace or conversation`)
    next[sc.label] = { command: r.command, scope: r.scope }
  }
  return next
}
export const customKeybindings = (): CustomKeybindings => Object.fromEntries(Object.entries(currentCustom).map(([k, b]) => [k, b === null ? null : { ...b }]))
export function setCustomKeybindings(value: CustomKeybindings) { const n = validateCustomKeybindings(value); compiledCustom = Object.entries(n).map(([l, binding]) => ({ shortcut: parseShortcut(l), binding })); currentCustom = n }
export const isKeyDisabled = (key: KeyLike) => compiledCustom.some((e) => e.binding === null && matchesShortcut(e.shortcut, key))
export const isKeyOverridden = (label: string) => { try { const sc = parseShortcut(label.startsWith("Ctrl+X ") ? "Ctrl+X" : label.replace(/ \(empty input\)$/, "")); return compiledCustom.some((e) => matchesShortcut(e.shortcut, sc.key)) } catch { return false } }
export const resolveCommandBinding = (key: KeyLike): CommandKeybinding | undefined => { const h = compiledCustom.find((e) => e.binding !== null && matchesShortcut(e.shortcut, key)); return h?.binding ? { ...h.binding } : undefined }

const kb = (action: KeyAction, label: string, description: string, matches: KeyBinding["matches"]): KeyBinding => ({ action, label, description, matches })
export const keyBindings: readonly KeyBinding[] = [
  ...(["left", "right", "up", "down"] as const).map((d) => kb(`focusPane${d[0]!.toUpperCase()}${d.slice(1)}` as KeyAction, `Alt+${d[0]!.toUpperCase()}${d.slice(1)}`, d === "left" ? "Previous pane in visual reading order (wrap)" : d === "right" ? "Next pane in visual reading order (wrap)" : `Nearest selectable pane ${d === "up" ? "above" : "below"}`, (k) => (k.meta || k.option === true) && !k.ctrl && !k.shift && k.name === d)),
  kb("openCommands", "Ctrl+X /", "Focus the command pane without changing the message draft", (k, c) => c.chord === "ctrl+x" && !k.ctrl && !k.meta && k.sequence === "/"),
  kb("chord", "Ctrl+X", "Open commands with Ctrl+X / while drafting; any other next key cancels the prefix", (k, c) => k.ctrl && !k.meta && !k.shift && k.name === "x" && c.chord === undefined),
  kb("interrupt", "Esc", "Close the open list, else deny/reject a shown prompt (empty input), else return from a subagent view, else cancel the running turn, else clear the input", (k) => k.name === "escape" && !k.ctrl && !k.shift),
  kb("quit", "Ctrl+C", "Clear the input; press again within 2 s to quit and archive the session (like /exit; /resume brings it back)", (k) => k.ctrl && !k.meta && k.name === "c"),
  kb("eof", "Ctrl+D", "On an empty input: quit and leave the session running on the backend (like /to-background); in a WebUI tab, close the tab instead. Otherwise delete the character under the cursor", (k, c) => k.ctrl && !k.meta && !k.shift && k.name === "d" && c.composerEmpty === true),
  kb("pasteClipboard", "Ctrl+V", "Paste from the system clipboard: an image becomes an image chip, else text (not over SSH; in a browser the browser's own paste applies)", (k) => k.ctrl && !k.meta && !k.shift && k.name === "v"),
  kb("cycleMode", "Shift+Tab", "Cycle permission modes (also available via /permissions)", isShiftTab),
  kb("complete", "Tab", "Complete the selected file reference in a prompt", (k) => plain(k) && (k.name === "tab" || k.sequence === "\t")),
  kb("openCommands", "/", "Focus the command pane when the message editor is empty; use Ctrl+X / while writing a message", (k, c) => !k.ctrl && !k.meta && k.sequence === "/" && c.composerEmpty === true),
  kb("pageUp", "PgUp", "Scroll the transcript up one page", (k) => k.name === "pageup" && !k.ctrl),
  kb("pageDown", "PgDn", "Scroll the transcript down one page", (k) => k.name === "pagedown" && !k.ctrl),
  kb("scrollTop", "Home (empty input)", "Jump to the top of the transcript when the composer is empty", (k, c) => k.name === "home" && plain(k) && c.composerEmpty === true),
  kb("scrollBottom", "End (empty input)", "Jump to the newest line and follow it when the composer is empty", (k, c) => k.name === "end" && plain(k) && c.composerEmpty === true),
  kb("help", "?", "Show every key and command (when the input is empty; otherwise types ?)", (k, c) => k.sequence === "?" && !k.ctrl && !k.meta && c.composerEmpty === true),
]
export const resolveBinding = (key: KeyLike, ctx: KeyContext = {}, bindings: readonly KeyBinding[] = keyBindings): KeyAction | undefined => isKeyDisabled(key) ? undefined : bindings.find((b) => b.matches(key, ctx))?.action
export const composerKeyBindings: readonly ComposerKeyBinding[] = [{ name: "return", action: "submit" }, { name: "kpenter", action: "submit" }, { name: "linefeed", action: "newline" }, { name: "j", ctrl: true, action: "newline" }, { name: "return", shift: true, action: "newline" }, { name: "return", meta: true, action: "newline" }, { name: "kpenter", meta: true, action: "newline" }, { name: "p", ctrl: true, action: "move-up" }, { name: "n", ctrl: true, action: "move-down" }, { name: "home", action: "visual-line-home" }, { name: "end", action: "visual-line-end" }]
const actionInfo: Record<KeyAction, [BindingScope, string?]> = { interrupt: ["conversation", "/cancel"], quit: ["workspace", "/exit"], eof: ["workspace", "/to-background"], complete: ["conversation"], openCommands: ["workspace"], focusPaneLeft: ["workspace", "/layout focus left"], focusPaneRight: ["workspace", "/layout focus right"], focusPaneUp: ["workspace", "/layout focus up"], focusPaneDown: ["workspace", "/layout focus down"], cycleMode: ["conversation", "/permissions"], refresh: ["workspace", "/refresh"], toggleSidebar: ["workspace", "/sidebar"], toggleProjectsCapture: ["workspace", "/projects-sidebar"], toggleThinking: ["conversation", "/thinking"], toggleTools: ["conversation", "/tools"], pageUp: ["pane"], pageDown: ["pane"], scrollTop: ["pane"], scrollBottom: ["pane"], help: ["workspace", "/help"], chord: ["workspace"], externalEditor: ["conversation", "/editor"], undo: ["conversation", "/undo"], redo: ["conversation", "/redo"], fork: ["conversation", "/fork"], reviewPending: ["workspace", "/pending"], pasteClipboard: ["conversation", "/paste"] }
const scopeCtx: Record<BindingScope, string> = { workspace: "Workspace action across tiled panes. Open modals and command input take precedence; individual key conditions still apply.", conversation: "Conversation focus only. Other panes keep these keys; prompts, completion and Vim can take precedence.", pane: "Use the focused pane; Projects and Layout own their navigation. In conversation focus, scroll the transcript; plain Home/End require an empty message input." }
export function bindingSettings(): BindingSetting[] {
  const map = new Map<KeyAction, BindingSetting>()
  for (const b of keyBindings) { const [scope, command] = actionInfo[b.action], e = map.get(b.action) ?? { id: b.action, scope, ...(command ? { command } : {}), keys: [], description: "", context: scopeCtx[scope] }; if (!isKeyOverridden(b.label)) e.keys.push(b.label); e.description += `${e.description ? " " : ""}${b.description}`; map.set(b.action, e) }
  for (const [id, [scope, command]] of Object.entries(actionInfo) as [KeyAction, [BindingScope, string?]][]) if (!map.has(id)) map.set(id, { id, scope, ...(command ? { command } : {}), keys: [], description: "No default shortcut; use the command or /keybind set.", context: scopeCtx[scope] })
  return [...map.values()]
}
export const findBindingSetting = (target: string) => bindingSettings().find((e) => e.id === target || e.command === target)
