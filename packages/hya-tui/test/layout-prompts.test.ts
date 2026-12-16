import { afterEach, describe, expect, test } from "bun:test"
import { mkdtempSync, rmSync } from "node:fs"
import { tmpdir } from "node:os"
import { join } from "node:path"
import { createModeSwitcher, createProjectTrust, createResumer, createRevertController, createStructureController, createTurnRunner } from "../src/app/controller"
import { HyaClient, type Interaction, type SessionInfo } from "../src/client"
import type { KeyLike } from "../src/keys"
import { bubblePane, chatPaneLayout, closeExtensionPane, closePane, createLayoutEditor, defaultPaneLayout, focusExtensionPane, insertPane, layoutEditorBack, layoutEditorChoose, layoutEditorKey, layoutEditorRows, layoutRects, movePane, movePaneFocus, openExtensionPane, paneLeaves, parsePaneLayout, pinExtensionPane, resizePane, rotatePaneFocus, setPaneKind, sidebarVisible, splitPane, toggledSidebar, visiblePaneLayout, wrapPane } from "../src/state/panes"
import { activeProject, askFrameRoute, builtinModes, canonicalMode, confirmKey, createAppStore, createPicker, forkRows, globalAskRoute, mergeInteractions, messageView, modeCycle, modeDisplay, nextMode, pathInside, pickerKey, pickerMatches, promptKey, promptQueue, promptView, requestMode, respondBody, resumeRows, revertSummary, sessionPlacement, sessionsInScope } from "../src/state/store"
import { FakeBackend } from "./support/mockBackend"

const dirs: string[] = []
afterEach(() => { for (const d of dirs.splice(0)) rmSync(d, { recursive: true, force: true }) })
const tempDir = () => { const d = mkdtempSync(join(tmpdir(), "hya-tui-lp-")); dirs.push(d); return d }
const k = (name: string, opts: Partial<KeyLike> = {}): KeyLike => ({ name, ctrl: false, meta: false, shift: false, sequence: name.length === 1 ? name : "", ...opts })

describe("PaneTree layout and LayoutEditor", () => {
  test("split, insert, wrap, move, bubble, resize, setPaneKind, close, and parsePaneLayout", () => {
    const base = chatPaneLayout()
    const s1 = splitPane(base, "vertical", "todos")
    expect(paneLeaves(s1.root).map((p) => p.kind)).toContain("todos")
    const todoId = paneLeaves(s1.root).find((p) => p.kind === "todos")!.id
    const s2 = setPaneKind({ ...s1, active: todoId }, "context")
    expect(paneLeaves(s2.root).some((p) => p.kind === "context")).toBe(true)
    const s3 = resizePane({ ...s2, active: todoId }, 0.1)
    expect(s3.root).toBeDefined()
    const s4 = insertPane(s3, s3.root.id, 0, "sessions")
    expect(paneLeaves(s4.root).length).toBeGreaterThan(paneLeaves(s3.root).length)
    const s5 = wrapPane(s4, todoId, "column", "status")
    const s6 = bubblePane(s5, todoId, "previous")
    const s7 = movePane(s6, todoId, s6.root.id, 0)
    expect(paneLeaves(s7.root).length).toBe(paneLeaves(s5.root).length)
    const closed = closePane(s7, todoId)
    expect(paneLeaves(closed.root).some((p) => p.id === todoId)).toBe(false)
    expect(parsePaneLayout(closed)).toBeDefined()
  })

  test("focus navigation, rects, sidebar toggle, and extension panes", () => {
    const layout = defaultPaneLayout()
    const rects = layoutRects(layout.root, { left: 0, top: 0, right: 160, bottom: 40 })
    expect(rects.size).toBeGreaterThan(1)
    expect(sidebarVisible("auto", 160)).toBe(true)
    expect(sidebarVisible("auto", 80)).toBe(false)
    expect(toggledSidebar("auto", 160)).toBe("closed")
    expect(visiblePaneLayout(layout, 160, "auto", "auto").root).toBeDefined()
    const rot = rotatePaneFocus(layout, 1)
    expect(rot.active).toBeDefined()
    const moved = movePaneFocus(layout, "right")
    expect(moved.active).toBeDefined()

    const { layout: withExt, id: extId } = openExtensionPane(chatPaneLayout(), { panel: "hya/x#board", title: "Board" })
    expect(paneLeaves(withExt.root).some((p) => p.kind === "extension")).toBe(true)
    expect(pinExtensionPane(withExt, { panel: "hya/x#board", pinned: true }).root).toBeDefined()
    expect(focusExtensionPane(withExt, { panel: "hya/x#board" }).active).toBe(extId)
    expect(paneLeaves(closeExtensionPane(withExt, { panel: "hya/x#board" }).root).some((p) => p.id === extId)).toBe(false)
  })

  test("LayoutEditor state machine navigates rows, chooses, and backs out", () => {
    const layout = defaultPaneLayout()
    let ed = createLayoutEditor(layout.root.id)
    expect(layoutEditorRows(layout, ed).length).toBeGreaterThan(0)
    const down = layoutEditorKey(layout, ed, k("down"))
    ed = down.state
    const chose = layoutEditorChoose(layout, ed, ed.selected)
    expect(chose.state).toBeDefined()
    expect(layoutEditorBack(chose.state)).toBeDefined()
  })
})

describe("Permission modes, prompts, pickers, projects, and revert/fork", () => {
  test("permission modes canonicalize, cycle, and require bypass confirmation", () => {
    const cycle = modeCycle(builtinModes)
    expect(cycle.length).toBeGreaterThanOrEqual(3)
    expect(canonicalMode("manual")).toBe("default")
    expect(canonicalMode("yolo")).toBe("bypass")
    expect(nextMode(cycle[0]!, cycle)).toBe(cycle[1])
    expect(modeDisplay("bypass", builtinModes).tone).toBe("error")
    const req = requestMode("bypass", "default", false)
    expect(req.type).toBe("confirm")
    if (req.type === "confirm") {
      expect(confirmKey(k("return"), req.confirm, cycle)).toEqual({ type: "confirm" })
      expect(confirmKey(k("escape"), req.confirm, cycle)).toEqual({ type: "cancel" })
    }
  })

  test("prompt queue, keyboard handling, and event routing", () => {
    const s1: SessionInfo = { id: "s1", agent: "a", workdir: "/w" }
    const perm: Interaction = {
      id: "i1",
      session: "s1",
      type: "INTERACTION_TYPE_PERMISSION",
      title: "Allow bash?",
      detail: "ls -la",
    }
    const ctx = { selected: s1, sessions: [s1], messages: [] }
    expect(promptQueue([perm], ctx)).toHaveLength(1)
    expect(mergeInteractions([perm], new Map(), new Set())).toHaveLength(1)
    const view = promptView(perm, ctx, 0, 1)
    expect(view.options.length).toBeGreaterThanOrEqual(2)
    expect(promptKey(view, { index: 0, draft: "", armed: true }, k("1")).type).toBe("choose")
    expect(respondBody({ kind: "allowOnce" })).toEqual({ permission: { allowed: true, persist: false } })
    expect(askFrameRoute({ session: "s1", permissionRequested: { interaction: perm } }, "s1")).toBe("own")
    expect(globalAskRoute({ session: "s2", permissionRequested: { interaction: perm } }, ctx)).toBe("other")
  })

  test("a prompt that just appeared ignores digits and Enter typed for the empty composer", () => {
    const s1: SessionInfo = { id: "s1", agent: "a", workdir: "/w" }
    const perm: Interaction = { id: "i1", session: "s1", type: "INTERACTION_TYPE_PERMISSION", title: "Allow bash?", payload: { action: "bash", resource: "echo hi", always: ["echo *"] } }
    const view = promptView(perm, { selected: s1, sessions: [s1], messages: [] }, 0, 1)
    const kind = (r: ReturnType<typeof promptKey>) => r.type === "choose" ? r.choice.kind : r.type
    expect([kind(promptKey(view, { index: 0, draft: "", armed: false }, k("2"))), kind(promptKey(view, { index: 0, draft: "", armed: false }, k("return")))]).toEqual(["none", "none"])
    expect(kind(promptKey(view, { index: 0, draft: "", armed: false }, k("escape")))).toBe("deny")
    expect([kind(promptKey(view, { index: 0, draft: "", armed: true }, k("2"))), kind(promptKey(view, { index: 0, draft: "", armed: true }, k("return")))]).toEqual(["allowAlways", "allowOnce"])
  })

  test("picker queries and rename fields edit one grapheme at a time", () => {
    let picker = createPicker({ title: "Name", rows: [{ id: "1", label: "Alpha👩🏽‍💻" }],
      actions: [{ id: "rename", key: "f2", label: "Rename", prompt: "value" }] })
    const press = (key: KeyLike) => {
      const result = pickerKey(picker, key)
      if (result.type === "update") picker = result.state
    }
    for (const sequence of ["😀", "👩🏽‍💻", "é"]) {
      press(k(sequence, { sequence }))
      expect(picker.query).toBe(sequence)
      press(k("backspace"))
      expect(picker.query).toBe("")
    }
    press(k("escape-sequence", { sequence: "\x1b[A" }))
    press(k("two", { sequence: "ab" }))
    expect(picker.query).toBe("")
    press(k("f2"))
    press(k("backspace"))
    expect(picker.editValue).toBe("Alpha")
    press(k("😀", { sequence: "😀" }))
    expect(picker.editValue).toBe("Alpha😀")
  })

  test("picker filtering, navigation, rename, and confirm actions", () => {
    const p = createPicker({
      title: "Sessions",
      rows: [
        { id: "s1", label: "Alpha", current: true },
        { id: "s2", label: "Beta" },
      ],
      actions: [
        { id: "rename", key: "f2", label: "Rename", prompt: "value" },
        { id: "delete", key: "d", ctrl: true, label: "Delete", prompt: "confirm", confirmText: "Delete {label}?" },
      ],
    })
    expect(pickerMatches(p.rows, "bet").map((r) => r.id)).toEqual(["s2"])
    const moved = pickerKey(p, k("down"))
    expect(moved.type).toBe("update")
    const sel = pickerKey(moved.type === "update" ? moved.state : p, k("return"))
    expect(sel).toEqual({ type: "select", row: { id: "s2", label: "Beta" } })
    const ren = pickerKey(p, k("f2"))
    expect(ren.type === "update" && ren.state.mode === "rename").toBe(true)
    const del = pickerKey(p, k("d", { ctrl: true }))
    expect(del.type === "update" && del.state.mode === "confirm").toBe(true)
  })

  test("project scope, session placement, revert summary, fork rows, and resume rows", () => {
    expect(pathInside("/work/sub", "/work")).toBe(true)
    expect(pathInside("/other", "/work")).toBe(false)
    const projects = [{ id: "p1", name: "work", roots: ["/work"] }]
    expect(activeProject({ projects, activeProjectId: "p1" })?.id).toBe("p1")
    expect(sessionPlacement({ project: projects[0], directory: "/work", remote: false })).toEqual({ projectId: "p1", workdir: "/work" })
    const sessions: SessionInfo[] = [
      { id: "s1", agent: "a", workdir: "/work", projectId: "p1", title: "One" },
      { id: "s2", agent: "a", workdir: "/other", projectId: "p2", title: "Two" },
    ]
    expect(sessionsInScope(sessions, "p1", false).map((s) => s.id)).toEqual(["s1"])
    expect(resumeRows(sessions, "p1", undefined).length).toBe(1)
    expect(revertSummary([{ path: "/work/a.ts", action: "restored" }], { undone: true, workdir: "/work" })).toContain("1 file restored")
    const views = [messageView({ id: "m1", role: "ROLE_USER", parts: [{ id: "p1", text: { text: "first" } }] }, { agent: "a", model: "m" })]
    expect(forkRows(views).length).toBeGreaterThan(1)
  })
})

describe("Sub-controllers: TurnRunner, ModeSwitcher, Revert, Resumer, Trust, Structure", () => {
  test("createTurnRunner sends messages, runs shell, and cancels", async () => {
    const backend = new FakeBackend({ autoReply: "ok", sessions: [{ id: "s1", agent: "hya-main", workdir: "/workspace", projectId: "prj_work" }] })
    const store = createAppStore()
    const client = new HyaClient("http://127.0.0.1:9999", backend.directory, backend.fetcher)
    const sessions = await client.listSessions()
    store.set("sessions", sessions)
    store.set("selected", sessions[0])
    const runner = createTurnRunner({ client, store, sleep: async () => {}, backoffMs: [1] })
    await runner.submit("hello")
    expect(store.state.status).toBeTruthy()
    await runner.submit("echo hi", { shell: true })
    expect(store.state.status).toBeTruthy()
    await runner.cancel()
  })

  test("createModeSwitcher, createRevertController, createResumer, createProjectTrust, and createStructureController", async () => {
    const backend = new FakeBackend({ sessions: [{ id: "s1", agent: "hya-main", workdir: "/workspace", projectId: "prj_work" }] })
    const store = createAppStore()
    const client = new HyaClient("http://127.0.0.1:9999", backend.directory, backend.fetcher)
    const sessions = await client.listSessions()
    const s0 = sessions[0]!
    store.set("sessions", sessions)
    store.set("selected", s0)
    store.set("permissionModes", [...builtinModes])

    const ms = createModeSwitcher({ client, store })
    await ms.request("auto")
    expect(store.state.status).toBeTruthy()

    const rev = createRevertController({ client, store, composer: () => ({ text: () => "", setText: () => {} }), openSession: async () => true, refresh: async () => {}, openPicker: () => {} })
    await rev.fork()
    expect(store.state.status).toBeTruthy()

    const resumer = createResumer({ client, store, openSession: async () => true, openPicker: () => {}, refresh: async () => {} })
    await resumer.resume(s0.id)
    expect(store.state.status).toBeTruthy()

    const trust = createProjectTrust({ client, openPicker: () => {}, status: () => {}, quit: () => {}, refresh: async () => {}, onScopeChanged: async () => {} })
    expect(trust).toBeDefined()

    const dir = tempDir()
    const sc = createStructureController({ store, path: join(dir, "tui.toml"), preferencesPath: join(dir, "tui.json") })
    sc.setPreset("workspace")
    expect(sc.resolved().preset).toBe("workspace")
    sc.setEnabled("statusline", false)
    expect(store.state.structure.statusline.enabled).toBe(false)
    sc.init()
    expect(sc.reload().preset).toBeTruthy()
  })
})
