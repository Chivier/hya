import { EditBuffer, TextAttributes, type BoxRenderable, type ColorInput, type InputRenderable, type KeyEvent, type MouseEvent, type PasteEvent, type ScrollBoxRenderable, type TextareaRenderable } from "@opentui/core"
import { useKeyboard, usePaste, useRenderer, useTerminalDimensions } from "@opentui/solid"
import { batch, createEffect, createMemo, createSignal, For, Match, on, onCleanup, Show, Switch, type Component, type JSX } from "solid-js"
import { forkPendingStatus, notConnectedStatus, readOnlyStatus, relayLinkRefusedStatus } from "../app/controller"
import { useApp, type CommandPaneHandle, type DiffScroller, type PaneInputHandle } from "../app/context"
import { containsRelayLink, historyEntry } from "../cli"
import { commandSuggestionLimit, suggestCommandInput, type CommandSuggestion } from "../commands"
import { chipRows, createQuitGuard, escapeAction, foldsPaste, imageMentionPaths, initialVimState, InputHistory, insertMention, isShellInput, maxAttachmentRows, mentionAt, pastedPaths, quitWindowMs, sanitizePaste, spacedImageMentions, vimKey, type AttachmentPreview, type ChipRow, type MentionToken, type VimResult } from "../composer/input"
import { ExtensionPane, ExtensionPanel } from "../extensions/Host"
import { extensionManager, type HookTree } from "../extensions/manager"
import { RenderTree } from "../extensions/renderTree"
import type { JsonValue, RenderNode } from "../extensions/wire"
import { composerKeyBindings, isKeyDisabled, resolveBinding, resolveCommandBinding } from "../keyBindings"
import { createLayoutEditor, focusedPane, isSelectablePane, keyboardOwner, layoutBreakpoints, layoutEditorBack, layoutEditorChoose, layoutEditorHeading, layoutEditorHint, layoutEditorKey, layoutEditorPaste, layoutEditorPreview, layoutEditorRows, layoutRects, paneDefinitions, paneKinds, paneLeaves, paneNodes, projectsSidebarVisible, reconcileLayoutEditor, setContainerBoundary, setPaneSize, sidebarMinColumns, sidebarTooNarrowNotice, visiblePaneRoot, wrapPane, type BundledPaneKind, type LayoutDirection, type LayoutEditorOutcome, type PaneDefinition, type PaneKind, type PaneLeaf, type PaneNode, type Rect } from "../state/panes"
import { bandRule, borderInfoText, bypassConfirmText, canonicalMode, childDockRows, currentPrompt, defaultPickerHint, dockRowCount, effectiveMode, hasBusyDescendant, isShiftTab, mainContent, mainTitle, modeDisplay, modelReference, pageStep, pendingLines, pickerMaxRows, pickerRows, pickerWindow, promptArmMs, promptKey, secretMask, separator, sessionUpdateBanner, shownServer, statusLine, statusLineShown, todoDockRows, turnActive, workingLineText, type ActivePicker, type AppState, type DockRow, type PromptView, type SegmentTone } from "../state/store"
import { attachColors, colors } from "../theme"
import { tuiVersion } from "../version"
import { toneColor, Transcript, useClick, useSpinner } from "./Transcript"

export const composerMaxRows = 8, quitHint = "Press Ctrl+C again to quit", chordHint = "Ctrl+X · / opens commands"
const segColor = (t: SegmentTone) => t === "fg" ? colors.fg : t === "accent" ? colors.focus : t === "warning" ? colors.warning : t === "error" ? colors.error : colors.muted
const sameSeg = (a: { text: string; tone: SegmentTone } | undefined, b: { text: string; tone: SegmentTone } | undefined) => a === b || (Boolean(a && b) && a!.text === b!.text && a!.tone === b!.tone)
const sameLine = (a: ReturnType<typeof statusLine>, b: ReturnType<typeof statusLine>) => a.left.length === b.left.length && sameSeg(a.right, b.right) && a.left.every((s, i) => sameSeg(s, b.left[i]))
export function StatusLine(props: { width: number }) {
  const { store } = useApp(), inner = () => Math.max(1, Math.floor(props.width) - 2)
  const line = createMemo(() => statusLine(store.state, store.state.structure.statusline.segments, inner()), undefined, { equals: sameLine })
  const gap = createMemo(() => { const f = line(); if (!f.right) return 0; const l = f.left.reduce((s, p, i) => s + Bun.stringWidth(p.text) + (i ? separator.length : 0), 0); return Math.max(2, inner() - l - Bun.stringWidth(f.right.text)) })
  return <box width="100%" height={1} flexShrink={0} paddingX={1}><text height={1} wrapMode="none"><For each={line().left}>{(p, i) => <><Show when={i() > 0}><span style={{ fg: colors.border }}>{separator}</span></Show><span style={{ fg: segColor(p.tone) }}>{p.text}</span></>}</For><Show when={line().right}>{(r) => <span style={{ fg: segColor(r().tone) }}>{" ".repeat(gap()) + r().text}</span>}</Show></text></box>
}

function promptHint(v: PromptView, draft: boolean, mode: string, visible: boolean) {
  if (!visible) return `Resize taller to view and answer · ${v.id}`
  if (v.group && !draft) return "1–6 or j/k ↑↓ Enter · Esc denies · Space subjects · x next · PgUp/Dn details"
  const n = v.group ? 6 : v.options.length
  if (v.kind === "permission") return draft ? `Clear the input to answer with 1-${n} · or /approve ${v.id}` : `1-${n} or ↑↓ Enter · Esc denies · ${v.id} · mode ${mode}`
  const custom = v.options.some((o) => o.choice.kind === "other")
  if (draft) return `${custom ? "Enter sends the input as the answer" : "Enter accepts a listed option"} · ${v.id}`
  return `1-${n} or ↑↓ Enter${custom ? " · type an answer + Enter" : ""} · Esc rejects · ${v.id}`
}
function GroupDetails(props: { view: PromptView; group: NonNullable<PromptView["group"]> }) {
  const { ui } = useApp(); let scroll: ScrollBoxRenderable | undefined
  const page = (d: -1 | 1) => { if (!scroll || scroll.scrollHeight <= scroll.viewport.height) return false; scroll.scrollBy(d * pageStep(scroll.viewport.height)); return true }
  ui.pageApprovalDetails = page; onCleanup(() => { if (ui.pageApprovalDetails === page) delete ui.pageApprovalDetails })
  createEffect(on([() => props.view.id, () => props.group.subjectsLabel], () => { if (scroll) scroll.scrollTop = 0 }))
  return <scrollbox ref={(el: ScrollBoxRenderable) => { scroll = el }} width="100%" height={2 + props.view.body.length} flexShrink={0} scrollX={false}><text width="100%" wrapMode="char" fg={colors.fg}>{props.group.pattern || " "}</text><text height={1} wrapMode="none" fg={colors.muted}>{props.group.subjectsLabel}</text><Show when={props.view.body.length > 0}><box width="100%" flexDirection="column" border={["left"]} borderColor={colors.border} paddingLeft={1}><For each={props.view.body}>{(l) => <text width="100%" wrapMode="char" fg={toneColor(l.tone)}>{l.text}</text>}</For></box></Show></scrollbox>
}
const dockTone = (t: DockRow["tone"]) => t === "activity" ? colors.activity : t === "warning" ? colors.warning : t === "success" ? colors.success : colors.muted
export function Dock(props: { width: number; promptVisible: () => boolean }) {
  const { store, controller } = useApp(), size = useTerminalDimensions()
  const pLines = createMemo(() => pendingLines(store.state, Math.max(10, (props.width ?? size().width) - 2)))
  const children = createMemo(() => childDockRows(store.state))
  const todos = createMemo(() => todoDockRows(store.state, store.state.columns))
  const prompt = createMemo(() => currentPrompt(store.state))
  const renderRows = (rows: DockRow[]) => <For each={rows}>{(r) => <text height={1} wrapMode="none"><span style={{ fg: dockTone(r.tone) }}>{` ${r.glyph}`}</span><span style={{ fg: r.tone === "muted" ? colors.muted : colors.fg }}>{` ${r.text}`}</span></text>}</For>
  return (
    <>
      <Show when={pLines().length > 0}><box width="100%" flexShrink={0} backgroundColor={colors.panel} flexDirection="column" paddingX={1}><text height={1} wrapMode="none" fg={colors.warning}>{`Pending (${pLines().length})`}</text><For each={pLines().slice(0, 3)}>{(l) => <text height={1} wrapMode="none" fg={colors.fg}>{l}</text>}</For><text height={1} wrapMode="none" fg={colors.muted}>{`${pLines().length > 3 ? `+${pLines().length - 3} more · ` : ""}/pending review request · /sessions past chats · /interactions details`}</text></box></Show>
      <Show when={children().length > 0}>{renderRows(children())}</Show><Show when={todos().length > 0}>{renderRows(todos())}</Show>
      <Show when={prompt()}>{(shown) => {
        const view = () => shown().view, idx = () => store.promptIndex(view().id)
        return (
          <box width="100%" flexShrink={0} backgroundColor={colors.panel} flexDirection="column" paddingX={1}>
            <text height={1} wrapMode="none" fg={colors.warning}>{`${view().kind === "question" ? "Question" : "Permission"}${view().step ? ` ${view().step!.index + 1}/${view().step!.count}` : ""}${view().total > 1 ? ` · ${view().position + 1} of ${view().total}` : ""}`}</text>
            <text height={1} wrapMode="none"><b style={{ fg: colors.fg }}>{view().headline}</b><Show when={view().group}>{(g) => <span style={{ fg: colors.warning }}>{` · [${g().effect}]`}</span>}</Show></text>
            <text height={1} wrapMode="none" fg={colors.muted}>{`asked by ${view().asker}`}</text>
            <Show when={view().group} fallback={<Show when={view().body.length > 0}><box width="100%" flexDirection="column" border={["left"]} borderColor={colors.border} paddingLeft={1}><For each={view().body}>{(l) => <text width="100%" height={1} wrapMode="none" fg={toneColor(l.tone)}>{l.text || " "}</text>}</For></box></Show>}>{(g) => <GroupDetails view={view()} group={g()} />}</Show>
            <For each={view().options}>{(opt, r) => <text height={1} wrapMode="none" onMouseDown={() => controller.answer(shown().interaction, opt.choice)}><span style={{ fg: r() === idx() ? colors.focus : colors.fg }}>{`${r() === idx() ? "▸" : " "} ${opt.digit ?? r() + 1}  ${opt.label}`}</span><span style={{ fg: colors.muted }}>{opt.detail ? `  ${opt.detail}` : ""}</span></text>}</For>
            <text height={1} wrapMode="none" fg={colors.muted}>{promptHint(view(), store.state.draft, modeDisplay(effectiveMode(store.state), store.state.permissionModes).text, props.promptVisible())}</text>
          </box>
        )
      }}</Show>
      <Show when={store.state.modeConfirm}><text width="100%" height={1} flexShrink={0} wrapMode="none" bg={colors.panel}><span style={{ fg: colors.error }}>{"⚠ "}</span><b style={{ fg: colors.error }}>{bypassConfirmText.slice(0, bypassConfirmText.indexOf(" · "))}</b><span style={{ fg: colors.fg }}>{bypassConfirmText.slice(bypassConfirmText.indexOf(" · "))}</span></text></Show>
    </>
  )
}

type ComposerProps = Pick<PaneRenderProps, "width" | "height" | "focused">
type ComposerLayoutProps = ComposerProps & { promptVisible: () => boolean; registerHeight: (measure: () => number) => void }

// OpenTUI offsets count display cells, but all composer edits and saved
// selections use UTF-16 indices. Let the native buffer measure tabs, newlines
// and grapheme clusters with the same width policy as the active terminal.
function cursorIndex(editor: TextareaRenderable) {
  return editor.getTextRange(0, editor.cursorOffset).length
}
function useCursorSetter() {
  const renderer = useRenderer()
  let measure: EditBuffer | undefined
  onCleanup(() => measure?.destroy())
  return (editor: TextareaRenderable, text: string, index = text.length) => {
    const prefix = text.slice(0, Math.max(0, index))
    if (!/[^\x20-\x7e\n]/.test(prefix)) { editor.cursorOffset = prefix.length; return }
    measure ??= EditBuffer.create(renderer.widthMethod)
    measure.setTabWidth(editor.editBuffer.getTabWidth())
    measure.setText(prefix)
    measure.setCursor(measure.getLineCount() - 1, 0)
    editor.cursorOffset = measure.getEOL().offset
  }
}

function BaseComposer(props: ComposerLayoutProps & { decorationRows?: () => number }) {
  const setCursor = useCursorSetter()
  const { store, controller, ui } = useApp(), band = () => store.state.structure.composer.style === "band"
  const borderInfo = () => { const s = store.state.structure.composer.border_info; return s.length ? borderInfoText(store.state, s, Math.max(0, Math.floor(props.width) - 4)) || undefined : undefined }
  let editor: TextareaRenderable | undefined, pendingPaste: Promise<void> | undefined, replaced: string | undefined, dismissed: string | undefined, vim = initialVimState(), chord: "ctrl+x" | undefined, beforeChord = "", beforeHint = "", lookupTimer: ReturnType<typeof setTimeout> | undefined, lookupTicket = 0, attachTimer: ReturnType<typeof setTimeout> | undefined, attachTicket = 0, hintTimer: ReturnType<typeof setTimeout> | undefined, editorPaneId: string | undefined
  const [value, setValue] = createSignal(""), [rows, setRows] = createSignal(1), [menu, setMenu] = createSignal<{ token: MentionToken; items: string[]; index: number } | undefined>()
  const [attachments, setAttachments] = createSignal<AttachmentPreview[]>([]), [pasteNotice, setPasteNotice] = createSignal<string | undefined>()
  const rowsAbove = createMemo((): ChipRow[] => chipRows(controller.chips.present(value()), attachments(), maxAttachmentRows), [], { equals: (a, b) => a.length === 0 && b.length === 0 })
  const rowsAboveCount = createMemo(() => rowsAbove().length)
  const menuHeight = createMemo(() => { const m = menu(); return m ? m.items.length + 3 : 0 })
  const history = ui.composerHistory ??= new InputHistory(), quitGuard = createQuitGuard()
  const overlayOpen = () => Boolean(store.state.activeView || store.state.extensionOverlay), readOnly = () => Boolean(store.state.selected?.parent), shell = () => isShellInput(value())
  createEffect(on(() => store.state.vim, () => { vim = initialVimState() }, { defer: true }))
  const composerHeight = () => (store.state.secretEntry ? 4 : band() ? rows() + 1 : rows() + 2) + menuHeight() + rowsAboveCount() + (pasteNotice() ? 1 : 0) + (props.decorationRows?.() ?? 0)
  const activePrompt = () => props.focused && !store.state.modeConfirm && !menu() ? currentPrompt(store.state) : undefined
  let promptShown: { id: string; step: number | undefined; at: number } | undefined
  createEffect(on(() => {
    const shown = store.state.focused && props.promptVisible() ? activePrompt() : undefined
    return [shown?.view.id, shown?.view.step?.index] as const
  }, ([id, step]) => {
    if (id !== promptShown?.id || step !== promptShown?.step) promptShown = id ? { id, step, at: Date.now() } : undefined
  }))
  onCleanup(controller.attachComposer({ text: () => editor?.plainText ?? "", setText: (t) => replace(t) }))
  onCleanup(() => { if (editor) ui.composerInput = { text: editor.plainText, cursor: cursorIndex(editor) }; for (const t of [lookupTimer, attachTimer, hintTimer]) if (t) clearTimeout(t) })
  const measure = (knownText?: string) => { if (!editor || editor.isDestroyed) return; const text = knownText ?? editor.plainText; const w = Math.max(1, Math.floor(props.width) - 4); const next = text.length < w && !text.includes("\n") ? 1 : Math.max(1, Math.min(composerMaxRows, text.split("\n").reduce((t, l) => t + Math.max(1, Math.ceil((Bun.stringWidth(l) + 1) / w)), 0))); if (next !== rows()) setRows(next) }
  createEffect(() => { props.width; queueMicrotask(() => measure()) })
  const closeMenu = () => { if (lookupTimer) { clearTimeout(lookupTimer); lookupTimer = undefined }; lookupTicket++; if (menu() !== undefined) setMenu(undefined) }
  const replace = (text: string, cursor = text.length) => { if (!editor) return; replaced = text; editor.setText(text); setCursor(editor, text, cursor); sync() }
  // A cleared prompt stays reachable with Up; clearing an unedited recalled entry keeps the draft stashed before browsing instead.
  const clearInput = () => { history.push(historyEntry(history.navigating ? history.leave() : editor?.plainText ?? "")); replace("") }
  const clearChord = () => { if (chord && store.state.status === chordHint) store.set("status", beforeChord); chord = undefined }
  function updateMention(knownText?: string, knownCursor?: number) {
    if (!editor || overlayOpen()) return closeMenu()
    const text = knownText ?? editor.plainText
    if (!text.includes("@")) { dismissed = undefined; return closeMenu() }
    const tok = mentionAt(text, knownCursor ?? cursorIndex(editor)); if (!tok) { dismissed = undefined; return closeMenu() }
    const k = `${tok.start}:${tok.query}`; if (dismissed === k) return closeMenu(); dismissed = undefined
    const open = menu(); if (open && open.token.query === tok.query && open.token.start === tok.start) { setMenu({ ...open, token: tok }); return }
    if (open) setMenu({ ...open, token: tok }); if (lookupTimer) clearTimeout(lookupTimer); const ticket = ++lookupTicket
    lookupTimer = setTimeout(() => { lookupTimer = undefined; void controller.findFiles(tok.query).then((items) => { if (ticket === lookupTicket) setMenu(items.length ? { token: tok, items, index: 0 } : undefined) }).catch((e: unknown) => { if (ticket === lookupTicket) store.set("status", `File lookup failed: ${String(e)}`) }) }, 120)
  }
  function sync() {
    if (!editor) return
    const text = editor.plainText, cursor = cursorIndex(editor)
    batch(() => {
      if (pasteNotice() && !pendingPaste && text !== value()) setPasteNotice(undefined)
      setValue(text); store.set("draft", text.length > 0); ui.composerInput = { text, cursor }; measure(text)
      if (text !== replaced) { replaced = undefined; history.reset() }
      updateMention(text, cursor)
      if (attachTimer) { clearTimeout(attachTimer); attachTimer = undefined }
      if (!text.includes("@") && !text.includes("/") && !text.includes("\\")) { attachTicket++; if (attachments().length) setAttachments([]); return }
      if (!imageMentionPaths(text).length && !spacedImageMentions(text).length) { attachTicket++; if (attachments().length) setAttachments([]); return }
      const ticket = ++attachTicket; attachTimer = setTimeout(() => { attachTimer = undefined; void controller.previewAttachments(text).then((items) => { if (ticket === attachTicket) setAttachments(items) }) }, 120)
    })
  }
  function submit() {
    if (!editor || overlayOpen()) return; if (pendingPaste) { void pendingPaste.then(submit); return }
    const text = editor.plainText, blocked = controller.promptSubmissionBlocked; if (!text.trim() || blocked === "switching") return
    if (blocked === "forking") { store.addTranscriptNotice(forkPendingStatus); store.followTranscript(); return }
    if (blocked) { store.set("status", notConnectedStatus); return }
    if (readOnly()) { store.set("status", readOnlyStatus); return }
    history.push(historyEntry(text)); closeMenu(); replace("")
    if (store.state.vim && vim.mode !== "insert") { vim = initialVimState(); store.setVimMode("insert") }
    void controller.submit(text, "message")
  }
  function applyVim(r: Extract<VimResult, { type: "handled" }>) { vim = r.state; if (editor) { if (r.edit) { if (r.edit.text !== editor.plainText) editor.replaceText(r.edit.text); setCursor(editor, r.edit.text, r.edit.cursor) } else if (r.cursor !== undefined) setCursor(editor, editor.plainText, r.cursor); if (r.command === "undo") editor.undo(); else if (r.command === "redo") editor.redo() }; store.setVimMode(vim.mode, vim.pending); if (r.command === "submit") submit() }
  const showQuitHint = () => { if (store.state.status !== quitHint) beforeHint = store.state.status; store.set("status", quitHint); if (hintTimer) clearTimeout(hintTimer); hintTimer = setTimeout(() => { hintTimer = undefined; if (store.state.status === quitHint) store.set("status", beforeHint) }, quitWindowMs) }
  function toggleProjectsFocus() {
    if (store.state.projectsFocus) { store.setProjectsFocus(false); store.set("status", "Projects sidebar unfocused · Alt+Arrow focuses panes"); return }
    if (!store.state.structure.sidebar.enabled) { controller.focusProjects(); store.set("status", "Projects sidebar shown, focused · /set sidebar off returns to the single column"); return }
    const p = paneLeaves(store.state.paneLayout.root).find((x) => x.kind === "projects"); if (!p) { store.set("status", "No Projects pane · /layout split left projects to add one"); return }
    if (!projectsSidebarVisible(store.state.projectsSidebar, store.state.columns)) store.set("projectsSidebar", "open")
    store.setPaneLayout({ ...store.state.paneLayout, active: p.id }); store.setProjectsFocus(true); store.set("status", "Projects sidebar shown, focused")
  }
  const insertAtCursor = (t: string) => { if (!editor || editor.isDestroyed || !t) return; const after = editor.plainText.charAt(cursorIndex(editor)); editor.insertText(/^\s/.test(after) && t.endsWith(" ") ? t.slice(0, -1) : t) }
  // Check before folding long pastes into chips. Neither the draft nor
  // the prompt history should ever acquire an invitation by accident.
  const refuseRelayPaste = () => { store.addTranscriptNotice(relayLinkRefusedStatus); store.followTranscript() }
  function pasteText(cleaned: string) {
    if (containsRelayLink(cleaned)) { refuseRelayPaste(); return }
    if (!editor) return; const paths = pastedPaths(cleaned)
    if (paths) { const work = controller.pastePaths(paths).then((r) => { insertAtCursor(r.insert); setPasteNotice(r.notices.length ? r.notices.join(" · ") : undefined) }).catch((e: unknown) => { if (editor && !editor.isDestroyed) editor.insertText(cleaned); setPasteNotice(`Paste failed: ${e instanceof Error ? e.message : String(e)}`) }).finally(() => { if (pendingPaste === work) pendingPaste = undefined }); pendingPaste = work; return }
    if (foldsPaste(cleaned, store.state.structure.composer.paste)) insertAtCursor(`${controller.chips.addPaste(cleaned).token} `); else editor.insertText(cleaned)
  }
  async function pasteClipboard(raw: boolean): Promise<boolean> {
    if (!editor) return false
    const work = (async () => { const r = await controller.clipboard(); if (r.kind === "none") { setPasteNotice(r.reason); return }; if (r.kind === "image" && !raw) { insertAtCursor(`${(await controller.clipboardImage(r.bytes)).token} `); return }; const text = r.kind === "text" ? r.text : ""; if (raw && containsRelayLink(text)) refuseRelayPaste(); else if (raw) editor?.insertText(text.replace(/\r\n?/g, "\n")); else if (sanitizePaste(text)) pasteText(sanitizePaste(text)) })().finally(() => { if (pendingPaste === work) pendingPaste = undefined })
    pendingPaste = work; await work; return true
  }
  const expandChip = (id: number) => { const c = controller.chips.get(id); if (!editor || !c || c.kind === "image" || c.text === undefined) return false; const t = editor.plainText, at = t.indexOf(c.token); if (at < 0) return false; const next = t.slice(0, at) + c.text + t.slice(at + c.token.length); editor.replaceText(next); setCursor(editor, next, at + c.text.length); return true }

  const onWorkspaceKey = (key: KeyEvent) => {
    const consume = () => { key.preventDefault(); key.stopPropagation() }, isCtrlC = key.ctrl && !key.meta && key.name === "c"
    if (!ui.command?.active() && isKeyDisabled(key)) { consume(); return }
    if (store.state.secretEntry) { consume(); if (isCtrlC) controller.closeSecretEntry(); else controller.secretKey(key); return }
    if (store.state.picker) { if (isCtrlC) controller.closePicker(); else { consume(); controller.pickerKey(key); return } }
    else if (overlayOpen()) { const ext = store.state.extensionOverlay; if (isCtrlC) { if (store.state.activeView) controller.closeView(); else if (ext) extensionManager.close(ext) } else { consume(); if (store.state.activeView) controller.viewKey(key); else if (ext) void (extensionManager.panes().some((p) => p.key === ext) ? extensionManager.paneKey(ext, key) : extensionManager.key(ext, key)); return } }
    const focusAct = resolveBinding(key)
    if (paneLeaves(store.state.paneLayout.root).length > 1 && focusAct?.startsWith("focusPane")) { consume(); void controller.submit(`/layout focus ${focusAct.slice(9).toLowerCase()}`, "command"); return }
    if (ui.command?.active()) { if (ui.command.key(key)) consume(); return }
    const cmdBind = resolveCommandBinding(key)
    if (cmdBind) { consume(); clearChord(); quitGuard.disarm(); if (cmdBind.scope === "workspace" || focusedPane(store.state)?.kind === "composer") void controller.submit(cmdBind.command, "command"); return }
    const pane = focusedPane(store.state), shortcut = resolveBinding(key, { composerEmpty: store.state.projectsFocus || pane?.kind !== "composer" || !(editor?.plainText ?? value()), chord })
    if (shortcut === "openCommands") { consume(); clearChord(); quitGuard.disarm(); ui.command?.open(); return }
    if (pane?.kind !== "composer" && shortcut === "chord") { consume(); chord = "ctrl+x"; if (store.state.status !== chordHint) beforeChord = store.state.status; store.set("status", chordHint); return }
    if (pane?.kind !== "composer") {
      consume(); chord = undefined
      const nonComp: Record<string, () => void> = { help: controller.openHelp, reviewPending: controller.reviewPending, refresh: controller.refreshAll, quit: () => quitGuard.press(true) === "quit" ? controller.quit("archive") : showQuitHint(), eof: controller.toBackground, toggleSidebar: store.toggleSidebar, toggleProjectsCapture: toggleProjectsFocus }
      if (shortcut && nonComp[shortcut]) nonComp[shortcut]!(); else if (pane) ui.paneInputs?.get(pane.id)?.onKey(key)
      return
    }
    ui.paneInputs?.get(pane.id)?.onKey(key)
  }
  const onEditorKey = (key: KeyEvent) => {
    const consume = () => { key.preventDefault(); key.stopPropagation() }
    if (store.state.modeConfirm && controller.modes.key(key)) { consume(); quitGuard.disarm(); return }
    clearChord(); const open = menu()
    if (isShiftTab(key) && open) { consume(); setMenu({ ...open, index: (open.index - 1 + open.items.length) % open.items.length }); return }
    if (open && !key.ctrl && !key.meta && !key.shift && (key.name === "tab" || key.name === "return" || key.name === "kpenter")) { consume(); const p = open.items[open.index]; if (editor && p !== undefined) { const n = insertMention(editor.plainText, open.token, p); closeMenu(); replace(n.text, n.cursor) }; return }
    if (store.state.vim && vim.mode === "insert" && !open && editor) { const r = vimKey(vim, { text: editor.plainText, cursor: cursorIndex(editor) }, key); if (r.type === "handled") { consume(); quitGuard.disarm(); applyVim(r); return } }
    const shown = activePrompt()
    if (shown) {
      const draft = editor?.plainText ?? value()
      const armed = promptShown?.id === shown.view.id && promptShown.step === shown.view.step?.index && Date.now() - promptShown.at >= promptArmMs
      const r = promptKey(shown.view, { index: store.promptIndex(shown.view.id), draft, armed }, key)
      if (r.type !== "none") {
        consume(); quitGuard.disarm()
        if (r.type === "move") store.set("promptSelection", { id: shown.view.id, index: r.index })
        else if (r.type === "subjects") controller.pagePromptMembers(shown.view.id, r.action)
        else if (r.type === "choose") {
          if (draft.trim()) { history.push(historyEntry(draft)); replace("") }
          controller.answer(shown.interaction, r.choice)
        }
        return
      }
    }
    if (store.state.vim && vim.mode === "normal" && editor) { const r = vimKey(vim, { text: editor.plainText, cursor: cursorIndex(editor) }, key); if (r.type === "handled") { consume(); quitGuard.disarm(); applyVim(r); return } }
    if (editor && !key.ctrl && !key.meta && !key.shift && (key.name === "backspace" || key.name === "delete")) { const t = editor.plainText, cursor = cursorIndex(editor), sp = key.name === "backspace" ? controller.chips.tokenEndingAt(t, cursor) : controller.chips.tokenStartingAt(t, cursor); if (sp) { consume(); const next = t.slice(0, sp.start) + t.slice(sp.end); editor.replaceText(next); setCursor(editor, next, sp.start); return } }
    const vertical = key.meta || key.shift ? undefined : !key.ctrl ? (key.name === "up" || key.name === "down" ? key.name : undefined) : key.name === "p" ? "up" : key.name === "n" ? "down" : undefined
    if (vertical) {
      if (open) { consume(); setMenu({ ...open, index: (open.index + (vertical === "up" ? -1 : 1) + open.items.length) % open.items.length }); return }
      // Like Claude Code: history only from the first/last wrapped row; Up recalls with the cursor at the end, Down at the start (the restored draft at its end).
      if (editor) { const row = editor.visualCursor.visualRow; if (vertical === "up" && row === 0) { const o = history.previous(editor.plainText); if (o !== undefined) { consume(); replace(o); return } }; if (vertical === "down" && row >= editor.virtualLineCount - 1 && history.navigating) { const n = history.next(); if (n !== undefined) { consume(); replace(n, history.navigating ? 0 : n.length); return } } }
    }
    const action = resolveBinding(key, { composerEmpty: !(editor?.plainText ?? value()) }); if (action !== "quit") quitGuard.disarm(); if (!action) return
    const transcript = store.state.view === "chat" ? (focusedPane(store.state)?.kind === "composer" ? ui.transcript : ui.panes?.get(store.state.paneLayout.active)) : undefined
    if (action !== "refresh") consume()
    const handlers: Record<string, () => void> = {
      interrupt: () => { const esc = escapeAction({ menuOpen: open !== undefined, running: turnActive(store.state), subagentsWorking: hasBusyDescendant(store.state), inputEmpty: !value(), childView: readOnly(), prompt: shown !== undefined }); if (esc === "closeMenu") { dismissed = open ? `${open.token.start}:${open.token.query}` : undefined; closeMenu() } else if (esc === "declinePrompt" && shown) controller.answer(shown.interaction, shown.view.kind === "question" ? { kind: "reject" } : { kind: "deny" }); else if (esc === "returnToParent") controller.returnToParent(); else if (esc === "cancelTurn") controller.cancelTurn(); else if (esc === "clearInput") clearInput() },
      quit: () => { const o = quitGuard.press(!value()); if (o === "quit") controller.quit("archive"); else { if (o === "clear") { closeMenu(); clearInput() }; showQuitHint() } },
      eof: controller.toBackground, cycleMode: controller.modes.cycle, reviewPending: controller.reviewPending, refresh: controller.refreshAll, toggleProjectsCapture: toggleProjectsFocus,
      toggleSidebar: () => { if (!store.state.structure.sidebar.enabled) void controller.submit("/sidebar on", "command"); else if (store.state.columns < layoutBreakpoints.sidebar) store.set("status", sidebarTooNarrowNotice); else store.toggleSidebar() },
      pasteClipboard: () => { if (!readOnly()) void pasteClipboard(false) }, help: controller.openHelp, externalEditor: controller.openEditor,
      toggleThinking: () => { store.setThinking(!store.state.thinking); store.set("status", `Reasoning ${store.state.thinking ? "expanded" : "collapsed"}`) },
      toggleTools: () => { const exp = !(store.state.tools ?? false); store.setTools(exp); store.set("status", `Tool calls ${exp ? "expanded" : "collapsed"}`) },
      pageUp: () => { if (!shown?.view.group || value().trim() || !ui.pageApprovalDetails?.(-1)) transcript?.page(-1) },
      pageDown: () => { if (!shown?.view.group || value().trim() || !ui.pageApprovalDetails?.(1)) transcript?.page(1) },
      scrollTop: () => transcript?.top(), scrollBottom: () => transcript?.bottom(),
      chord: () => { chord = "ctrl+x"; if (store.state.status !== chordHint) beforeChord = store.state.status; store.set("status", chordHint) },
    }
    handlers[action]?.()
  }
  const onWorkspacePaste = (ev: PasteEvent) => { ev.preventDefault(); ev.stopPropagation(); const text = new TextDecoder().decode(ev.bytes); if (store.state.secretEntry) { controller.secretPaste(text); return }; if (store.state.picker) return; if (overlayOpen()) { if (store.state.activeView) controller.viewPaste(text); return }; const cleaned = text.replace(/\x1b\[[0-9;]*[A-Za-z]/g, "").replace(/\r\n?/g, "\n"); if (ui.command?.active()) { if (containsRelayLink(cleaned)) refuseRelayPaste(); else ui.command.paste(cleaned); return }; const pane = focusedPane(store.state); if (pane) ui.paneInputs?.get(pane.id)?.onPaste?.(ev) }
  const onEditorPaste = (ev: PasteEvent) => { const cleaned = sanitizePaste(new TextDecoder().decode(ev.bytes)); if (editor) { if (!cleaned) void pasteClipboard(false); else pasteText(cleaned) } }

  ui.pasteClipboard = pasteClipboard; ui.expandChip = (i) => { const exp = controller.chips.present(editor?.plainText ?? "").filter((c) => c.kind !== "image"), c = i === undefined ? exp[0] : exp[i - 1]; return c ? expandChip(c.id) : false }
  const workspaceInput = { onKey: onWorkspaceKey, onPaste: onWorkspacePaste }, editorInput = { onKey: onEditorKey, onPaste: onEditorPaste }; ui.workspaceInput = workspaceInput
  props.registerHeight(composerHeight)
  ui.composerHeight = composerHeight; queueMicrotask(() => ui.invalidateLayout?.())
  createEffect(() => { if (editorPaneId && ui.paneInputs?.get(editorPaneId) === editorInput) ui.paneInputs.delete(editorPaneId); editorPaneId = paneLeaves(store.state.paneLayout.root).find((p) => p.kind === "composer")?.id; ui.paneInputs ??= new Map(); if (editorPaneId) ui.paneInputs.set(editorPaneId, editorInput) })
  onCleanup(() => { if (ui.pasteClipboard === pasteClipboard) ui.pasteClipboard = undefined; ui.expandChip = undefined; if (ui.workspaceInput === workspaceInput) ui.workspaceInput = undefined; if (ui.composerHeight === composerHeight) ui.composerHeight = undefined; if (editorPaneId && ui.paneInputs?.get(editorPaneId) === editorInput) ui.paneInputs.delete(editorPaneId) })

  const input = () => <textarea ref={(el: TextareaRenderable) => { editor = el; const saved = ui.composerInput; if (saved?.text) { replaced = saved.text; el.setText(saved.text); setCursor(el, saved.text, saved.cursor); setValue(saved.text); measure(saved.text) } }} width={band() ? undefined : "100%"} flexGrow={1} height={rows()} placeholder={readOnly() ? "Read-only subagent view · / opens commands · Esc returns" : "Message, !shell, or @file · / commands"} textColor={colors.fg} focusedTextColor={colors.fg} cursorColor={colors.focus} cursorStyle={store.state.vim ? { style: store.state.vimMode === "normal" ? "block" : "line", blinking: store.state.vimMode !== "normal" } : { style: "line", blinking: true }} wrapMode="word" keyBindings={[...composerKeyBindings]} focused={props.focused} onSubmit={submit} onContentChange={sync} onCursorChange={() => { if (!editor) return; const text = editor.plainText, cursor = cursorIndex(editor); ui.composerInput = { text, cursor }; updateMention(text, cursor) }} />
  return (
    <box width="100%" flexShrink={0} flexDirection="column">
      <Show when={menu()}>{(open) => <box width="100%" flexShrink={0} border borderColor={colors.border} titleColor={colors.heading} title="Files" backgroundColor={colors.panel} flexDirection="column" paddingX={1}><For each={open().items}>{(p, r) => <text height={1} wrapMode="none" fg={r() === open().index ? colors.focus : colors.fg}>{`${r() === open().index ? "▸" : " "} ${p}`}</text>}</For><text height={1} wrapMode="none" fg={colors.muted}>Up/Down select · Tab/Enter insert · Esc closes</text></box>}</Show>
      <Show when={rowsAbove().length > 0 || pasteNotice()}><box width="100%" flexShrink={0} flexDirection="column"><For each={rowsAbove()}>{(r) => <text height={1} wrapMode="none" {...useClick(() => { if (r.chip !== undefined) expandChip(r.chip) })}><span style={{ fg: r.error ? colors.warning : r.kind ? attachColors[r.kind] : colors.muted, bold: true }}>{r.tag}</span><span style={{ fg: r.error ? colors.warning : colors.muted }}>{r.detail ? ` ${r.detail}` : ""}</span></text>}</For><Show when={pasteNotice()}>{(n) => <text height={1} wrapMode="none" fg={colors.warning}>{n()}</text>}</Show></box></Show>
      <Show when={store.state.secretEntry}>{(e) => <box width="100%" height={4} flexShrink={0} border borderColor={colors.focus} titleColor={colors.heading} title={e().title} backgroundColor={colors.panel} paddingX={1} flexDirection="column"><text height={1} wrapMode="none" fg={colors.fg}>{secretMask(e().length)}</text><text height={1} wrapMode="none" fg={colors.muted}>{e().hint}</text></box>}</Show>
      <Show when={band() && !store.state.secretEntry}><Show when={statusLineShown(store.state, store.state.columns, "band")} fallback={<text height={1} wrapMode="none" fg={colors.border}>{bandRule(store.state, Math.max(1, Math.floor(props.width)))}</text>}><StatusLine width={props.width} /></Show></Show>
      <Show when={band()} fallback={<box width="100%" height={rows() + 2} flexShrink={0} border borderColor={props.focused ? colors.focus : colors.border} titleColor={shell() ? colors.heading : colors.muted} title={shell() ? "! shell" : borderInfo()} titleAlignment={shell() ? "left" : "right"} backgroundColor={colors.panel} paddingX={1} visible={!store.state.secretEntry}>{input()}</box>}><box width="100%" height={rows()} flexShrink={0} flexDirection="row" backgroundColor={colors.panel} visible={!store.state.secretEntry}><text width={3} height={1} flexShrink={0} wrapMode="none" fg={props.focused ? colors.focus : colors.border}>{shell() ? "╰! " : "╰─ "}</text>{input()}</box></Show>
    </box>
  )
}

export function Composer(props: ComposerLayoutProps) {
  const [aboveRows, setAboveRows] = createSignal(0), [belowRows, setBelowRows] = createSignal(0); let above: BoxRenderable | undefined, below: BoxRenderable | undefined
  const parts = () => { const a: HookTree[] = [], b: HookTree[] = []; for (const d of extensionManager.composer(props.width).decorators) { if (d.node.kind !== "column") continue; const at = d.node.children.findIndex((c) => c.kind === "slot"), piece = (ch: readonly RenderNode[]): HookTree => ({ ...d, node: { kind: "column", children: ch } }); if (at > 0) a.unshift(piece(d.node.children.slice(0, at))); if (at + 1 < d.node.children.length) b.push(piece(d.node.children.slice(at + 1))) }; return { above: a, below: b } }
  createEffect(() => { const p = parts(); if (!p.above.length) setAboveRows(0); if (!p.below.length) setBelowRows(0) })
  const part = (t: HookTree) => <RenderTree node={t.node} host={{ onAction: (a) => void extensionManager.action(t.extension, { kind: "renderer", id: t.renderer }, a) }} />
  return <box width="100%" flexDirection="column" flexShrink={0}><Show when={parts().above.length > 0}><box ref={(el: BoxRenderable) => above = el} width="100%" flexDirection="column" flexShrink={0} onSizeChange={() => setAboveRows(above?.height ?? 0)}><For each={parts().above}>{part}</For></box></Show><BaseComposer {...props} decorationRows={() => aboveRows() + belowRows()} /><Show when={parts().below.length > 0}><box ref={(el: BoxRenderable) => below = el} width="100%" flexDirection="column" flexShrink={0} onSizeChange={() => setBelowRows(below?.height ?? 0)}><For each={parts().below}>{part}</For></box></Show></box>
}
export function MessagePane(props: ComposerProps) {
  const { store } = useApp()
  const [composerHeight, setComposerHeight] = createSignal<() => number>()
  const updateBanner = () => store.state.remoteProgress ?? sessionUpdateBanner(store.state)
  const promptVisible = () => {
    // The dock is bottom-aligned above the composer and footer. Its last row is the hint.
    const measure = composerHeight()
    const footerRows = Number(Boolean(updateBanner())) + Number(statusLineShown(store.state, store.state.columns))
    return measure !== undefined && props.height - measure() - footerRows > 1
  }
  return <box width="100%" height="100%" flexDirection="column" justifyContent="flex-end"><Dock width={props.width} promptVisible={promptVisible} /><Composer {...props} promptVisible={promptVisible} registerHeight={(measure) => setComposerHeight(() => measure)} /><Show when={updateBanner()}>{(text) => <box width="100%" height={1} flexShrink={0} paddingX={1}><text height={1} wrapMode="none" fg={colors.warning}>{text()}</text></box>}</Show><Show when={statusLineShown(store.state, store.state.columns)}><StatusLine width={props.width} /></Show></box>
}

export const PaneFrame = (p: { kind: PaneKind; title: string; focused?: boolean; background?: ColorInput; children: JSX.Element }) => { const sel = () => paneDefinitions[p.kind].selectable; return <box width="100%" height="100%" flexGrow={1} flexShrink={1} flexBasis={0} border={sel() ? true : []} borderColor={p.focused && sel() ? colors.focus : colors.border} titleColor={colors.heading} title={sel() ? p.title : undefined} backgroundColor={p.background ?? (sel() ? colors.panel : colors.bg)} flexDirection="column" paddingX={1}><Show when={!sel()}><text height={1} flexShrink={0} wrapMode="none" fg={colors.heading}>{p.title}</text></Show>{p.children}</box> }
export function WorkingIndicator() { const { store } = useApp(), frame = useSpinner(), [now, setNow] = createSignal(Date.now()), timer = setInterval(() => setNow(Date.now()), 1000); onCleanup(() => clearInterval(timer)); return <Show when={workingLineText(store.state, now())}>{(line) => <text height={1} wrapMode="none"><span style={{ fg: colors.activity }}>{frame()}</span><span style={{ fg: colors.muted }}>{` ${line()}`}</span></text>}</Show> }

export function CommandPane() {
  const setCursor = useCursorSetter()
  const { store, controller, ui } = useApp(), size = useTerminalDimensions()
  const width = () => Math.max(20, Math.min(96, size().width - 4)), left = () => Math.max(0, Math.floor((size().width - width()) / 2))
  let editor: InputRenderable | undefined, originSidebar = ui.commandInput?.originSidebar ?? false, replaced: string | undefined
  const [active, setActive] = createSignal(ui.commandInput?.active ?? false), [menu, setMenu] = createSignal<{ items: CommandSuggestion[]; index: number; scope: string; text: string; chosen?: string } | undefined>()
  const visibleMenu = createMemo(() => { const s = menu(); if (!s) return undefined; const w = pickerWindow(s.items.length, s.index, Math.max(1, Math.min(commandSuggestionLimit, size().height - 6))); return { items: s.items.slice(w.start, w.end), index: s.index - w.start } }), history = ui.commandHistory ??= new InputHistory()
  const updateMenu = () => { if (!active() || !editor) return setMenu(undefined); const text = editor.plainText, items = suggestCommandInput(text, controller.commandEntries, controller.complete), prev = menu(), scope = text.slice(0, text.lastIndexOf(" ") + 1); const kept = prev?.chosen !== undefined && prev.text === text ? items.findIndex((i) => i.replacement === prev.chosen) : -1; setMenu(items.length ? { items, index: kept >= 0 ? kept : prev?.scope === scope ? Math.min(prev.index, items.length - 1) : 0, scope, text, ...(kept >= 0 ? { chosen: prev!.chosen } : {}) } : undefined) }
  // A pick is remembered by its command, so a catalog refresh that reorders the list cannot move it to another command.
  const pickAt = (s: NonNullable<ReturnType<typeof menu>>, i: number) => setMenu({ ...s, index: i, chosen: s.items[i]!.replacement })
  const replace = (t: string) => { if (!editor) return; replaced = t; editor.setText(t); setCursor(editor, t); ui.commandInput = { text: editor.plainText, active: active(), originSidebar }; updateMenu() }
  const close = () => { if (editor) { const s = historyEntry(editor.plainText); if (s !== editor.plainText) replace(s) }; setActive(false); ui.commandInput = { text: editor?.plainText ?? "", active: false, originSidebar }; setMenu(undefined) }
  const open = (t?: string) => { if (active()) { if (t !== undefined) replace(t); return }; originSidebar = store.state.projectsFocus; ui.commandInput = { text: editor?.plainText ?? "", active: true, originSidebar }; setActive(true); if (t !== undefined) replace(t); else if (!editor?.plainText.startsWith("/")) replace("/"); else updateMenu() }
  const submit = () => { if (!active() || !editor) return; const text = editor.plainText.trim(); if (text.length < 2 || !text.startsWith("/")) return; history.push(historyEntry(text)); close(); replace(""); void controller.submit(text, "command") }
  // Enter takes a highlighted command only when it was picked or completes what was typed; a fuzzy match would run or complete a different command.
  const acceptEntry = (run: boolean) => { const s = menu(), e = s?.items[s.index]; if (!e) return; if (run && e.kind === "command" && s.chosen !== e.replacement && !e.replacement.toLowerCase().startsWith(s.text.trim().toLowerCase())) return submit(); if (run && e.runOnEnter) { replace(e.replacement); submit() } else replace(`${e.replacement} `) }
  function key(ev: KeyEvent): boolean {
    if (!active()) return false; updateMenu()
    if ((ev.name === "escape" && !ev.ctrl && !ev.meta) || (ev.name === "c" && ev.ctrl && !ev.meta)) { close(); return true }
    if (ev.name === "backspace" && !ev.ctrl && !ev.meta && editor) { editor.deleteCharBackward(); if (!editor.plainText) close(); return true }
    const shown = menu()
    if (ev.shift && !ev.ctrl && !ev.meta && (ev.name === "up" || ev.name === "down") && editor) { const t = ev.name === "up" ? history.previous(editor.plainText) : history.next(); if (t !== undefined) replace(t); return true }
    if (isShiftTab(ev) && shown) { pickAt(shown, (shown.index - 1 + shown.items.length) % shown.items.length); return true }
    if (!ev.ctrl && !ev.meta && (ev.name === "up" || ev.name === "down")) { if (shown) pickAt(shown, (shown.index + (ev.name === "up" ? -1 : 1) + shown.items.length) % shown.items.length); else if (editor) { const t = ev.name === "up" ? history.previous(editor.plainText) : history.next(); if (t !== undefined) replace(t) }; return true }
    if (!ev.ctrl && !ev.meta && ev.name === "tab") { if (shown) acceptEntry(false); return true }
    if (!ev.ctrl && !ev.meta && !ev.shift && (ev.name === "return" || ev.name === "kpenter")) { if (/^\/keybind\s+show\s*$/.test(editor?.plainText ?? "")) submit(); else if (shown) acceptEntry(true); else submit(); return true }
    return false
  }
  const handle: CommandPaneHandle = { active, open, key, paste: (t) => editor?.insertText(t.replace(/\r?\n/g, " ")) }; ui.command = handle
  onCleanup(() => { if (editor) ui.commandInput = { text: editor.plainText, active: active(), originSidebar }; if (ui.command === handle) ui.command = undefined })
  return (
    <box position="absolute" top={2} left={left()} width={width()} zIndex={90} flexShrink={0} border borderColor={keyboardOwner(store.state, active()) === "commands" ? colors.focus : colors.border} titleColor={colors.heading} title="Commands" backgroundColor={colors.panel} flexDirection="column" paddingX={1} visible={active()}>
      <input ref={(el: InputRenderable) => { editor = el; if (ui.commandInput?.text) el.setText(ui.commandInput.text); setCursor(el, el.plainText); updateMenu() }} width="100%" placeholder="/command [arguments]" textColor={colors.fg} focusedTextColor={colors.fg} cursorColor={colors.focus} cursorStyle={{ style: "line", blinking: true }} focused={keyboardOwner(store.state, active()) === "commands"} onSubmit={submit} onContentChange={() => { if (!editor) return; if (editor.plainText !== replaced) history.reset(); replaced = undefined; ui.commandInput = { text: editor.plainText, active: active(), originSidebar }; updateMenu() }} />
      <Show when={visibleMenu()}>{(s) => <For each={s().items}>{(e, r) => <text height={1} wrapMode="none" fg={r() === s().index ? colors.focus : colors.fg}>{`${r() === s().index ? "▸" : " "} ${e.label}`}</text>}</For>}</Show>
      <text height={1} wrapMode="none" fg={colors.muted}>Up/Down select · Shift+Up/Down history · Tab chooses · Enter chooses/runs · Esc returns</text>
    </box>
  )
}

export function Picker() {
  const { store, controller, ui } = useApp(), size = useTerminalDimensions()
  const width = () => store.state.picker?.contextMenu ? Math.max(22, Math.min(38, size().width - 2)) : Math.max(20, Math.min(96, size().width - 4))
  const left = () => { const p = store.state.picker?.contextMenu; return p ? Math.max(0, Math.min(p.x, size().width - width())) : Math.max(0, Math.floor((size().width - width()) / 2)) }, top = () => { const p = store.state.picker?.contextMenu; return p ? Math.max(0, Math.min(p.y, size().height - 3)) : 2 }
  return (
    <Show when={store.state.picker}>{(open: () => ActivePicker) => {
      const rows = () => pickerRows(open()), vis = () => Math.max(3, Math.min(open().maxRows ?? pickerMaxRows, size().height - (open().detailPane ? 14 : 10) - (open().columns ? 1 : 0)))
      const hi = () => rows()[open().index], shown = () => { const w = pickerWindow(rows().length, open().index, vis()); return rows().slice(w.start, w.end).map((row, o) => ({ row, at: w.start + o })) }
      const lw = () => Math.min(28, Math.max(0, ...rows().map((r) => Bun.stringWidth(r.label)))), tw = () => Math.min(14, Math.max(0, ...rows().map((r) => r.tag ? Bun.stringWidth(r.tag) + 2 : 0))), sw = () => Math.min(26, Math.max(8, ...open().rows.map((r) => Bun.stringWidth(r.shortcut ?? "")))), scw = () => Math.min(14, Math.max(5, ...open().rows.map((r) => Bun.stringWidth(r.tag ?? "")))), aw = () => Math.max(8, width() - 12 - sw() - scw())
      const pad = (t: string, w: number) => t + " ".repeat(Math.max(0, w - Bun.stringWidth(t))), col = (t: string, w: number) => { if (Bun.stringWidth(t) <= w) return pad(t, w); let c = ""; for (const ch of t) { if (Bun.stringWidth(c + ch) > w - 1) break; c += ch }; return pad(`${c}…`, w) }
      return (
        <box position="absolute" top={top()} left={left()} width={width()} zIndex={100} border borderColor={keyboardOwner(store.state, ui.command?.active() ?? false) === "picker" ? colors.focus : colors.border} titleColor={colors.heading} title={open().contextMenu ? undefined : open().title} backgroundColor={colors.panel} flexDirection="column" paddingX={1}>
          <Show when={open().mode === "list" || !open().mode} fallback={<><Show when={open().mode === "rename"}><text height={1} wrapMode="none"><span style={{ fg: colors.muted }}>New title </span><span style={{ fg: colors.fg }}>{open().editValue ?? ""}</span><span style={{ fg: colors.focus }}>▏</span></text><text height={1} wrapMode="none" fg={colors.muted}>Enter renames · Esc cancels</text></Show><Show when={open().mode === "confirm"}><text height={1} wrapMode="none" fg={colors.fg}>{open().confirmText ?? ""}</text></Show></>}>
            <Show when={open().description}><text width="100%" wrapMode="word" fg={colors.fg}>{open().description}</text></Show>
            <Show when={!open().contextMenu && !open().description}><text height={1} wrapMode="none"><span style={{ fg: colors.muted }}>Filter </span><span style={{ fg: colors.fg }}>{open().query}</span><span style={{ fg: colors.focus }}>▏</span><span style={{ fg: colors.muted }}>{`  ${rows().length} of ${open().rows.length}`}</span></text><Show when={open().columns}><text height={1} wrapMode="none" fg={colors.muted}>{`    ${col(open().columns!.shortcut, sw())}  ${col(open().columns!.label, aw())}  ${col(open().columns!.tag, scw())}`}</text></Show></Show>
            <For each={shown()}>{(it) => { const h = () => it.at === open().index; return <text height={1} wrapMode="none" onMouseDown={(e) => { if (e.button === 0) controller.choosePickerRow(it.row) }}><span style={{ fg: h() ? colors.focus : colors.fg }}>{`${h() ? "▸" : " "} `}</span><span style={{ fg: colors.fg }}>{it.row.current ? "● " : "  "}</span><Show when={open().columns} fallback={<><span style={{ fg: h() ? colors.focus : colors.fg }}>{pad(it.row.label, lw())}</span><span style={{ fg: colors.muted }}>{tw() ? `  ${pad(it.row.tag ? `[${it.row.tag}]` : "", tw())}` : ""}</span><span style={{ fg: colors.muted }}>{it.row.detail ? `  ${it.row.detail}` : ""}</span></>}><span style={{ fg: h() ? colors.focus : colors.muted }}>{col(it.row.shortcut ?? "", sw())}</span><span style={{ fg: h() ? colors.focus : colors.fg }}>{`  ${col(it.row.label, aw())}`}</span><span style={{ fg: colors.muted }}>{`  ${col(it.row.tag ?? "", scw())}`}</span></Show></text> }}</For>
            <Show when={rows().length === 0}><text height={1} wrapMode="none" fg={colors.muted}>No match · Backspace widens the filter</text></Show>
            <Show when={open().detailPane && hi()?.detail}><text width="100%" wrapMode="word" fg={colors.fg} marginTop={1}><span style={{ fg: colors.focus }}>{`${hi()!.label}  `}</span>{hi()!.detail!}</text></Show>
            <text height={1} wrapMode="none" fg={colors.muted}>{open().hint ?? (open().actions?.length ? `${defaultPickerHint} · ${open().actions!.map((a) => a.label).join(" · ")}` : defaultPickerHint)}</text>
          </Show>
        </box>
      )
    }}</Show>
  )
}

export interface PaneRenderProps { node: PaneLeaf; width: number; height: number; focused: boolean; scrollRef(el: ScrollBoxRenderable): void }
export interface RegisteredPane extends PaneDefinition { render: Component<PaneRenderProps>; input?(ctx: { node: PaneLeaf; scroll: DiffScroller }): PaneInputHandle }

function LayoutPane(props: PaneRenderProps) {
  const { store, controller, ui } = useApp(), dims = useTerminalDimensions(), [state, setState] = createSignal(createLayoutEditor(store.state.paneLayout.root.id))
  let scroll: ScrollBoxRenderable | undefined, registeredId: string | undefined
  createEffect(() => setState((c) => reconcileLayoutEditor(store.state.paneLayout, c)))
  const rows = createMemo(() => layoutEditorRows(store.state.paneLayout, state())), treeVis = () => state().stage.type === "tree" || state().stage.type === "wrap"
  const idx = () => treeVis() ? rows().findIndex((r) => r.id === state().selected) : Math.min(state().index, rows().length - 1)
  const vis = createMemo(() => new Set(paneLeaves(visiblePaneRoot(store.state.paneLayout.root, store.state.columns, store.state.sidebar, store.state.projectsSidebar, extensionManager.visiblePaneOptions())).map((p) => p.id)))
  const hint = () => layoutEditorHint(state()), hintH = () => Math.min(Math.max(2, Math.ceil(Bun.stringWidth(hint()) / Math.max(1, props.width - 4))), Math.max(1, props.height - 8 - (layoutEditorPreview(state()) ? 1 : 0)))
  const apply = (o: LayoutEditorOutcome) => { setState(o.state); if (!o.layout) return; store.setPaneLayout({ ...o.layout, active: paneLeaves(o.layout.root).some((p) => p.id === props.node.id && p.kind === "layout") ? props.node.id : o.layout.active }); try { controller.savePreferences({ paneLayout: store.state.paneLayout }) } catch (e) { const msg = `Layout changed, not saved: ${e instanceof Error ? e.message : String(e)}`; setState((c) => ({ ...c, error: msg })); store.set("status", msg) } }
  const input: PaneInputHandle = { onKey: (ev) => apply(layoutEditorKey(store.state.paneLayout, state(), ev)), onPaste: (ev) => apply(layoutEditorPaste(state(), new TextDecoder().decode(ev.bytes))) }
  const unreg = () => { if (registeredId && ui.paneInputs?.get(registeredId) === input) ui.paneInputs.delete(registeredId) }
  createEffect(() => { unreg(); registeredId = props.node.id; ui.paneInputs ??= new Map(); ui.paneInputs.set(registeredId, input) }); onCleanup(unreg)
  createEffect(() => { const at = idx(), st = state().stage.type; void dims().height; void props.width; queueMicrotask(() => { if (!scroll || scroll.isDestroyed || st === "weight") return; if (at < scroll.scrollTop) scroll.scrollTop = at; else if (at >= scroll.scrollTop + scroll.viewport.height) scroll.scrollTop = Math.max(0, at - scroll.viewport.height + 1) }) })
  const mouse = (e: MouseEvent, fn: () => void) => { if (e.button !== 0) return; e.stopPropagation(); store.setPaneLayout({ ...store.state.paneLayout, active: props.node.id }); fn() }
  return (
    <PaneFrame kind="layout" focused={props.focused} title={`Layout tree · ${props.node.id}`}>
      <text height={1} flexShrink={0} wrapMode="none" fg={colors.fg}>{layoutEditorHeading(state())}</text>
      <Show when={layoutEditorPreview(state())}>{(p) => <text height={1} width="100%" wrapMode="none" flexShrink={0} fg={colors.muted}>{`─ ${p()}`}</text>}</Show>
      <Show when={state().stage.type !== "weight"} fallback={<box width="100%" flexGrow={1} flexDirection="column"><text height={1} wrapMode="none" fg={colors.focus}>{state().stage.type === "weight" ? `${(state().stage as { value: string }).value}▏` : ""}</text><text width="100%" wrapMode="word" fg={colors.muted}>Relative to siblings. Content uses the pane's needed height in a column.</text></box>}><scrollbox ref={(el: ScrollBoxRenderable) => { scroll = el; props.scrollRef(el) }} width="100%" flexGrow={1}><For each={rows()}>{(row, at) => <text height={1} flexShrink={0} wrapMode="none" onMouseDown={(e: MouseEvent) => mouse(e, () => apply(layoutEditorChoose(store.state.paneLayout, state(), row.id)))} fg={at() === idx() ? colors.focus : colors.fg}>{`${at() === idx() ? "▸" : " "}${treeVis() && state().marked === row.id ? "◆" : " "}${"  ".repeat(Math.min(row.depth ?? 0, Math.max(0, Math.floor((props.width - 24) / 2))))}${row.label}${treeVis() && row.id.startsWith("pane-") && !vis().has(row.id) ? " (hidden)" : ""}`}</text>}</For></scrollbox></Show>
      <text height={2} flexShrink={0} width="100%" wrapMode="word" fg={state().error ? colors.error : colors.muted}>{state().error ?? `${state().marked ? `◆ Marked ${state().marked} · ` : ""}${state().selected} · ${rows()[idx()]?.detail ?? ""}`}</text>
      <text height={hintH()} flexShrink={0} width="100%" wrapMode="word" fg={colors.muted}>{hint()}</text>
      <box height={1} flexShrink={0} flexDirection="row" gap={2}><text fg={colors.link} attributes={TextAttributes.UNDERLINE} onMouseDown={(e: MouseEvent) => mouse(e, () => apply(layoutEditorKey(store.state.paneLayout, state(), { name: state().stage.type === "wrap" ? "escape" : "return", sequence: "", ctrl: false, meta: false, shift: false })))}>{state().stage.type === "tree" ? "[Edit]" : state().stage.type === "wrap" ? "[Cancel]" : state().stage.type === "weight" ? "[Save]" : "[Choose]"}</text><Show when={state().stage.type !== "tree"}><text fg={colors.muted} onMouseDown={(e: MouseEvent) => mouse(e, () => setState(layoutEditorBack(state())))}>[Back]</text></Show></box>
    </PaneFrame>
  )
}
const statusText = (s: AppState, srv: string) => [`Server      ${shownServer(s, srv)}`, `Version     ${tuiVersion}/${s.serverVersion || "unknown"}`, `Connection  ${s.connected ? "connected" : "disconnected"}`, `Session     ${s.selected?.title || s.selected?.id || "none"}`, `Agent       ${s.selected?.agent || "none"}`, `Model       ${s.selected ? modelReference(s.selected) || "default" : "none"}`, `Mode        ${canonicalMode(effectiveMode(s))}`, `Directory   ${s.selected?.workdir || "none"}`].join("\n")
const StatusPane = (p: PaneRenderProps) => { const { store, server } = useApp(); return <PaneFrame kind="status" focused={p.focused} title={`${p.focused ? "▸ " : ""}status · ${p.node.id}`} background={colors.bg}><scrollbox ref={p.scrollRef} width="100%" flexGrow={1} paddingY={1}><Show when={extensionManager.replacement("status")?.key} keyed fallback={<text width="100%" wrapMode="word" fg={colors.fg}>{statusText(store.state, server)}</text>}>{(k) => <ExtensionPanel panelKey={k} width={p.width - 4} height={p.height - 2} paddingX={0} />}</Show></scrollbox></PaneFrame> }
function BundledPane(props: PaneRenderProps) {
  const panel = () => props.node.kind === "extension" ? props.node.panel : extensionManager.replacement(props.node.kind as BundledPaneKind)?.key, dyn = () => { const k = panel(); return k ? extensionManager.panes().find((i) => i.key === k) : undefined }
  const title = () => { const base = props.node.title ?? dyn()?.title ?? extensionManager.panels().find((i) => i.key === panel())?.title ?? paneDefinitions[props.node.kind].title; return props.node.pinned ? `${base} · pinned` : base }
  const cw = () => props.width - (paneDefinitions[props.node.kind].selectable ? 4 : 2), ch = () => props.height - (paneDefinitions[props.node.kind].selectable ? 2 : 1)
  return <PaneFrame kind={props.node.kind} focused={props.focused} title={title()}><Show when={panel()} keyed fallback={<text wrapMode="word" fg={colors.muted}>{extensionManager.placeholder(props.node.kind as BundledPaneKind) ?? "Loading…"}</text>}>{(k) => <Show when={dyn()} fallback={<ExtensionPanel panelKey={k} width={cw()} height={ch()} paddingX={0} scrollRef={props.scrollRef} />}><ExtensionPane paneKey={k} width={cw()} height={ch()} {...(props.node.instance ? { instance: props.node.instance } : {})} {...(props.node.params !== undefined ? { params: props.node.params as JsonValue } : {})} paddingX={0} scrollRef={props.scrollRef} /></Show>}</Show></PaneFrame>
}
const scrollInput = ({ scroll }: { scroll: DiffScroller }): PaneInputHandle => ({ onKey: (k) => { const a = resolveBinding(k); if (k.name === "up" && !k.ctrl && !k.meta) scroll.line(-1); else if (k.name === "down" && !k.ctrl && !k.meta) scroll.line(1); else if (a === "pageUp" || a === "pageDown") scroll.page(a === "pageUp" ? -1 : 1); else if (a === "scrollTop") scroll.top(); else if (a === "scrollBottom") scroll.bottom() } })
const bundledInput = (ctx: { node: PaneLeaf; scroll: DiffScroller }): PaneInputHandle => { const fb = scrollInput(ctx); return { onKey: (k) => { if (ctx.node.kind === "extension" && ctx.node.panel) { const pane = extensionManager.panes().find((e) => e.key === ctx.node.panel); if (pane?.keys) { void extensionManager.paneKey(pane.key, k, ctx.node.instance); return }; const panel = extensionManager.panels().find((e) => e.key === ctx.node.panel); if (panel?.keys) { void extensionManager.key(panel.key, k); return }; fb.onKey(k); return }; const panel = extensionManager.replacement(ctx.node.kind as BundledPaneKind); if (panel?.keys) void extensionManager.key(panel.key, k); else if (ctx.node.kind !== "projects") fb.onKey(k) } } }
const ConversationPane = () => { const { store } = useApp(); return <box width="100%" height="100%" flexGrow={1} flexBasis={0} backgroundColor={colors.bg}><Switch><Match when={store.state.view === "chat"}><Transcript /></Match><Match when={store.state.view !== "chat"}><PaneFrame kind="conversation" title={mainTitle(store.state.view)} background={colors.bg}><scrollbox width="100%" flexGrow={1}><text width="100%" wrapMode="word" fg={colors.fg}>{mainContent(store.state)}</text></scrollbox></PaneFrame></Match></Switch></box> }
const renderers: Record<PaneKind, Component<PaneRenderProps>> = { conversation: ConversationPane, composer: MessagePane, activity: () => <WorkingIndicator />, status: StatusPane, layout: LayoutPane, projects: BundledPane, sessions: BundledPane, todos: BundledPane, context: BundledPane, jobs: BundledPane, extension: BundledPane }
export const paneRegistry: Record<PaneKind, RegisteredPane> = Object.fromEntries(paneKinds.map((k) => [k, { ...paneDefinitions[k], render: renderers[k], input: !paneDefinitions[k].selectable || k === "composer" || k === "layout" ? undefined : bundledInput }])) as Record<PaneKind, RegisteredPane>

function PaneLeafView(props: { node: PaneLeaf; rect?: Rect }) {
  const { store, ui } = useApp(); let box: BoxRenderable | undefined, scroll: ScrollBoxRenderable | undefined, regIn: PaneInputHandle | undefined, regId: string | undefined
  const scroller = { line: (d: -1 | 1) => { scroll?.scrollBy(d) }, page: (d: -1 | 1) => { if (scroll) scroll.scrollBy(d * pageStep(scroll.viewport.height)) }, top: () => { if (scroll) scroll.scrollTop = 0 }, bottom: () => { if (scroll) scroll.scrollTop = scroll.scrollHeight } }
  const input = createMemo(() => paneRegistry[props.node.kind].input?.({ node: props.node, scroll: scroller })), bounds = (): Rect => props.rect && box ? { left: box.x, top: box.y, right: box.x + box.width, bottom: box.y + box.height } : { left: 0, top: 0, right: 0, bottom: 0 }
  const unreg = () => { if (!regId) return; if (ui.panes?.get(regId) === scroller) ui.panes.delete(regId); if (ui.paneBounds?.get(regId) === bounds) ui.paneBounds.delete(regId); if (regIn && ui.paneInputs?.get(regId) === regIn) ui.paneInputs.delete(regId) }
  createEffect(() => { unreg(); regId = props.node.id; ui.panes ??= new Map(); ui.paneInputs ??= new Map(); ui.paneBounds ??= new Map(); ui.paneBounds.set(regId, bounds); regIn = input(); if (regIn) { ui.panes.set(regId, scroller); ui.paneInputs.set(regId, regIn) } }); onCleanup(unreg)
  const visible = () => !!props.rect && props.rect.right > props.rect.left && props.rect.bottom > props.rect.top
  return <box ref={(el: BoxRenderable) => box = el} position="absolute" left={props.rect?.left ?? 0} top={props.rect?.top ?? 0} width={props.rect ? Math.max(0, props.rect.right - props.rect.left) : 1} height={props.rect ? Math.max(0, props.rect.bottom - props.rect.top) : 1} visible={visible()} overflow="hidden" onMouseDown={() => { if (isSelectablePane(props.node) && store.state.paneLayout.active !== props.node.id) store.setPaneLayout({ ...store.state.paneLayout, active: props.node.id }) }}><Show when={paneRegistry[props.node.kind].render} keyed>{(render) => render({ get node() { return props.node }, get width() { return props.rect ? props.rect.right - props.rect.left : 1 }, get height() { return props.rect ? props.rect.bottom - props.rect.top : 1 }, get focused() { return visible() && keyboardOwner(store.state, ui.command?.active() ?? false) === props.node.id }, scrollRef: (el) => scroll = el })}</Show></box>
}

interface Boundary { id: string; index: number; secondIndex: number; direction: LayoutDirection; first: Rect; second: Rect; container: Rect }
export function PaneWorkspace() {
  const { store, controller, ui } = useApp(), size = useTerminalDimensions(), renderer = useRenderer()
  useKeyboard((ev) => ui.workspaceInput?.onKey(ev)); usePaste((ev) => ui.workspaceInput?.onPaste(ev))
  let workspace: BoxRenderable | undefined, dragging: Boundary | undefined; const discovered = new Set<string>()
  createEffect(() => {
    if (!store.state.structure.sidebar.enabled) { discovered.clear(); return }
    for (const p of extensionManager.panels().filter((e) => e.placement === "sidebar" && !e.replaces)) {
      if (discovered.has(p.key)) continue; discovered.add(p.key); if (paneLeaves(store.state.paneLayout.root).some((x) => x.panel === p.key)) continue
      try { const active = store.state.paneLayout.active, added = wrapPane(store.state.paneLayout, "root", "row", "extension", false, p.key); store.setPaneLayout({ ...setPaneSize(added, added.active, { mode: "weight", value: 1 / 3 }), active }) } catch (e) { store.set("status", `Extension pane: ${e instanceof Error ? e.message : String(e)}`) }
    }
  })
  const [rev, setRev] = createSignal(0), invalidate = () => setRev((v) => v + 1); ui.invalidateLayout = invalidate; onCleanup(() => { if (ui.invalidateLayout === invalidate) ui.invalidateLayout = undefined })
  const [live, setLive] = createSignal<{ id: string; index: number; secondIndex: number; ratio: number }>(), displayed = createMemo(() => { const e = live(); return e ? setContainerBoundary(store.state.paneLayout, e.id, e.index, e.ratio, e.secondIndex) : store.state.paneLayout })
  const displayedRoot = createMemo(() => displayed().root), visibleRoot = createMemo(() => visiblePaneRoot(displayedRoot(), size().width, store.state.sidebar, store.state.projectsSidebar, extensionManager.visiblePaneOptions()))
  const composerPromptRows = createMemo(() => { const p = currentPrompt(store.state)?.view; return p ? 4 + p.body.length + p.options.length + (p.group ? 2 : 0) : 0 })
  const composerPendingRows = createMemo(() => { const n = pendingLines(store.state, size().width).length; return n ? Math.min(3, n) + 2 : 0 })
  const composerDockRows = createMemo(() => dockRowCount(store.state, size().width))
  const composerStatusRows = createMemo(() => statusLineShown(store.state, size().width) ? 1 : 0)
  const minimum = (node: PaneNode, dir: LayoutDirection): number => {
    if (node.type === "split") { const vals = node.children.map((c) => minimum(c.node, dir)), n = node.direction === dir ? vals.reduce((a, b) => a + b, 0) : Math.max(...vals); return dir === "row" && paneLeaves(node).every((p) => ["sessions", "todos", "context"].includes(p.kind)) ? Math.max(sidebarMinColumns, n) : n }
    if (dir === "row") return ["sessions", "todos", "context"].includes(node.kind) ? sidebarMinColumns : paneDefinitions[node.kind].minColumns
    if (node.kind === "activity") return store.state.compacting || (turnActive(store.state) && (Boolean(store.state.selected) || store.state.interactions.length > 0)) ? 1 : 0
    if (node.kind !== "composer") return paneDefinitions[node.kind].minRows
    void store.state.secretEntry
    return (ui.composerHeight?.() ?? 3) + composerPromptRows() + composerPendingRows() + (store.state.modeConfirm ? 1 : 0) + composerStatusRows() + composerDockRows()
  }
  const rects = createMemo(() => { rev(); return layoutRects(visibleRoot(), { left: 0, top: 0, right: size().width, bottom: size().height }, minimum) })
  createEffect(() => { const elig = paneLeaves(visibleRoot()).filter((p) => { const b = rects().get(p.id); return isSelectablePane(p) && Boolean(b && b.right > b.left && b.bottom > b.top) }); if (elig.length && !elig.some((p) => p.id === store.state.paneLayout.active)) store.setPaneLayout({ ...store.state.paneLayout, active: elig.find((p) => p.kind === "composer")?.id ?? elig[0]!.id }) })
  const nodes = createMemo(() => new Map(paneLeaves(store.state.paneLayout.root).map((p) => [p.id, p]))), ids = createMemo(() => [...nodes().keys()])
  const down = (ev: MouseEvent) => {
    dragging = undefined; if (ev.button !== 0) return
    const boundaries: Boundary[] = paneNodes(visibleRoot()).flatMap((node) => {
      if (node.type === "pane") return []; const saved = paneNodes(displayedRoot()).find((i) => i.id === node.id); if (!saved || saved.type === "pane") return []
      const drawn = node.children.flatMap((c) => { const r = rects().get(c.node.id); return r && r.right > r.left && r.bottom > r.top ? [{ node: c.node, rect: r }] : [] })
      return drawn.slice(0, -1).flatMap((c, pos) => { const next = drawn[pos + 1]!, container = rects().get(node.id), index = saved.children.findIndex((i) => paneNodes(i.node).some((d) => d.id === c.node.id)), secondIndex = saved.children.findIndex((i) => paneNodes(i.node).some((d) => d.id === next.node.id)); return container && index >= 0 && secondIndex > index ? [{ id: node.id, index, secondIndex, direction: node.direction, first: c.rect, second: next.rect, container }] : [] })
    })
    for (const e of boundaries) { const row = e.direction === "row", b = row ? e.second.left : e.second.top, coord = row ? ev.x : ev.y, cross = row ? ev.y : ev.x; if ((coord !== b && coord !== b - 1) || cross < (row ? e.container.top : e.container.left) || cross >= (row ? e.container.bottom : e.container.right)) continue; const area = (e.container.right - e.container.left) * (e.container.bottom - e.container.top); if (!dragging || area < (dragging.container.right - dragging.container.left) * (dragging.container.bottom - dragging.container.top)) dragging = e }
    if (dragging && workspace) { renderer.clearSelection(); (renderer as unknown as { setCapturedRenderable(t: BoxRenderable): void }).setCapturedRenderable(workspace) }
  }
  const move = (ev: MouseEvent) => { if (!dragging) return; const row = dragging.direction === "row", start = row ? dragging.first.left : dragging.first.top, end = row ? dragging.second.right : dragging.second.bottom; if (end > start) setLive({ id: dragging.id, index: dragging.index, secondIndex: dragging.secondIndex, ratio: (row ? ev.x - start : ev.y - start) / (end - start) }) }
  const release = () => { const edit = live(); dragging = undefined; setLive(undefined); if (!edit) return; const next = setContainerBoundary(store.state.paneLayout, edit.id, edit.index, edit.ratio, edit.secondIndex); store.setPaneLayout(next); try { controller.savePreferences({ paneLayout: next }) } catch (e) { store.set("status", `Layout changed, not saved: ${e instanceof Error ? e.message : String(e)}`) } }
  return <box ref={(el: BoxRenderable) => workspace = el} width="100%" height="100%" overflow="hidden" onMouseDown={down} onMouseDrag={move} onMouseDragEnd={release}><For each={ids()}>{(id) => <PaneLeafView node={nodes().get(id)!} rect={rects().get(id)} />}</For></box>
}
