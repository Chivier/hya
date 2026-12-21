import { afterEach, describe, expect, test } from "bun:test"
import { apiOperationNames, closestCommand, CommandRegistry, completeCommand, createCommandRegistry, filterCommands, helpPickerRows, helpRows, mergeCommandEntries, nativeCommandSpecs, operations, requiresArgument, SecretEntry, suggestCommandInput, unknownCommandMessage, type AppActions, type CompletionContext } from "../src/commands"
import { activeInheritedBindingRows, bindingSettings, customKeybindings, findBindingSetting, inheritedBindingRows, isKeyDisabled, isKeyOverridden, isShiftTab, keyBindings, parseShortcut, resolveBinding, resolveCommandBinding, sameShortcut, setCustomKeybindings, validateCustomKeybindings, type KeyLike } from "../src/keys"
import { HyaClient, type SessionInfo } from "../src/client"
import { createAppStore, promptKey, promptView, reloadAllTargets, reloadSummary, reloadTargets } from "../src/state/store"

afterEach(() => setCustomKeybindings({}))

const key = (name: string, opts: Partial<KeyLike> = {}): KeyLike => ({
  name, ctrl: false, meta: false, shift: false, sequence: name.length === 1 ? name : "", ...opts,
})

describe("Keybindings catalog and custom overrides", () => {
  test("Enter holds a question draft until the prompt is armed", () => {
    const view = promptView({ id: "q1", type: "INTERACTION_TYPE_QUESTION", title: "Which color?", options: ["Blue"] }, { selected: undefined, sessions: [], messages: [] }, 0, 1)
    const draft = { index: 0, draft: "show logs" }
    expect(promptKey(view, { ...draft, armed: false }, key("return"))).toEqual({ type: "blocked" })
    expect(promptKey(view, { ...draft, armed: true }, key("return"))).toEqual({ type: "choose", choice: { kind: "answer", answer: "show logs" } })
  })

  test("parseShortcut normalizes aliases, modifiers, and rejects invalid shortcuts", () => {
    expect(parseShortcut("ctrl+x").label).toBe("Ctrl+X")
    expect(parseShortcut("control+option+pgup").label).toBe("Ctrl+Alt+PgUp")
    expect(parseShortcut("cmd+enter").label).toBe("Super+Enter")
    expect(parseShortcut("esc").label).toBe("Esc")
    expect(sameShortcut("Ctrl+M", "Enter")).toBe(true)
    expect(sameShortcut("Ctrl+I", "Tab")).toBe(true)
    expect(() => parseShortcut("ctrl+ctrl+a")).toThrow()
    expect(() => parseShortcut("bogus+a")).toThrow()
    expect(() => parseShortcut("notakey")).toThrow()
  })

  test("resolveBinding resolves workspace, chord, empty-composer, and Shift+Tab actions", () => {
    expect(isShiftTab(key("tab", { shift: true }))).toBe(true)
    expect(isShiftTab(key("x", { sequence: "\x1b[Z" }))).toBe(true)
    expect(resolveBinding(key("tab", { shift: true }))).toBe("cycleMode")
    expect(resolveBinding(key("x", { ctrl: true }))).toBe("chord")
    expect(resolveBinding(key("/", { sequence: "/" }), { chord: "ctrl+x" })).toBe("openCommands")
    expect(resolveBinding(key("/", { sequence: "/" }), { composerEmpty: true })).toBe("openCommands")
    expect(resolveBinding(key("/", { sequence: "/" }), { composerEmpty: false })).toBeUndefined()
    expect(resolveBinding(key("?", { sequence: "?" }), { composerEmpty: true })).toBe("help")
    expect(resolveBinding(key("d", { ctrl: true }), { composerEmpty: true })).toBe("eof")
    expect(resolveBinding(key("d", { ctrl: true }), { composerEmpty: false })).toBeUndefined()
    expect(resolveBinding(key("left", { meta: true }))).toBe("focusPaneLeft")
    expect(resolveBinding(key("right", { option: true }))).toBe("focusPaneRight")
    expect(resolveBinding(key("escape"))).toBe("interrupt")
    expect(resolveBinding(key("c", { ctrl: true }))).toBe("quit")
    expect(resolveBinding(key("v", { ctrl: true }))).toBe("pasteClipboard")
    expect(keyBindings.length).toBeGreaterThanOrEqual(15)
  })

  test("custom keybindings validate, override, unset, and reject conflicting keys", () => {
    const valid = validateCustomKeybindings({
      "ctrl+k": { command: "/help", scope: "workspace" },
      "alt+left": null,
    })
    expect(valid).toEqual({ "Ctrl+K": { command: "/help", scope: "workspace" }, "Alt+Left": null })
    setCustomKeybindings(valid)
    expect(customKeybindings()).toEqual(valid)
    expect(resolveCommandBinding(key("k", { ctrl: true }))).toEqual({ command: "/help", scope: "workspace" })
    expect(isKeyDisabled(key("left", { meta: true }))).toBe(true)
    expect(resolveBinding(key("left", { meta: true }))).toBeUndefined()
    expect(isKeyOverridden("Alt+Left")).toBe(true)
    expect(() => validateCustomKeybindings({ "Ctrl+M": { command: "/a", scope: "workspace" }, Enter: { command: "/b", scope: "workspace" } })).toThrow()
    expect(() => validateCustomKeybindings({ "Ctrl+K": { command: "no-slash", scope: "workspace" } })).toThrow()
    expect(() => validateCustomKeybindings({ "Ctrl+K": { command: "/ok", scope: "bad" } })).toThrow()
  })

  test("bindingSettings and inheritedBindingRows expose all 27 key actions", () => {
    const settings = bindingSettings()
    expect(settings).toHaveLength(27)
    expect(findBindingSetting("cycleMode")?.command).toBe("/permissions")
    expect(findBindingSetting("/undo")?.id).toBe("undo")
    const inherited = inheritedBindingRows()
    expect(inherited.length).toBeGreaterThan(20)
    setCustomKeybindings({ "Ctrl+U": null, F2: null, Enter: null })
    const active = activeInheritedBindingRows()
    expect(active.some((row) => row.shortcut === "Ctrl+U" || row.shortcut === "F2")).toBe(false)
    expect(active.filter((row) => row.shortcut === "Enter").every((row) => row.id.startsWith("context:Command:"))).toBe(true)
    expect(active.some((row) => row.shortcut === "Enter")).toBe(true)
  })
})

describe("Command registry, catalog, completion, and help", () => {
  test("createCommandRegistry registers all native slash commands and reload targets", () => {
    const reg = createCommandRegistry()
    const names = new Set(reg.names())
    expect(names.size).toBeGreaterThanOrEqual(55)
    for (const expected of [
      "/help", "/new", "/clear", "/sessions", "/resume", "/open", "/rename", "/model", "/models",
      "/agent", "/effort", "/permissions", "/key", "/diff", "/mcp", "/bundles", "/rules", "/skills",
      "/project", "/projects", "/pending", "/cancel", "/undo", "/redo", "/fork", "/compact", "/theme", "/vim",
      "/thinking", "/tools", "/sidebar", "/layout", "/config", "/set", "/keybind", "/extensions", "/api",
      "/reload", "/reconnect", "/connect-remote", "/disconnect-remote", "/paste", "/resources", "/editor",
      "/exit", "/quit", "/to-background",
    ]) {
      expect(names.has(expected)).toBe(true)
    }
    for (const target of reloadTargets) expect(names.has(`/reload-${target}`)).toBe(true)
    expect(nativeCommandSpecs().length).toBe(reg.list().length)
  })

  test("CommandRegistry parses arguments, quotes, and identifies closest command", () => {
    const reg = createCommandRegistry()
    const inv = reg.parse("/rename alpha extra")
    expect(inv.name).toBe("/rename")
    expect(inv.args).toEqual(["alpha", "extra"])
    expect(inv.argumentsText).toBe("alpha extra")
    expect(closestCommand("/hel", reg.names())).toBe("/help")
    expect(unknownCommandMessage("hel", reg.names(), [])).toContain("/help")
    expect(requiresArgument(reg.get("/open")?.argumentHint)).toBe(true)
    expect(requiresArgument(reg.get("/help")?.argumentHint)).toBe(false)
  })

  test("filterCommands, mergeCommandEntries, and suggestCommandInput rank matches cleanly", () => {
    const reg = createCommandRegistry()
    const merged = mergeCommandEntries(reg.list(), [{ name: "custom-cmd", description: "From backend", source: "command" }])
    expect(merged.some((e) => e.name === "/custom-cmd" && e.source === "command")).toBe(true)
    const filtered = filterCommands(merged, "sess")
    expect(filtered.some((e) => e.name === "/sessions")).toBe(true)
    const suggestions = suggestCommandInput("/op", () => merged, () => [])
    expect(suggestions.some((s) => s.replacement === "/open")).toBe(true)
  })

  test("completeCommand completes command names, models, sessions, layout, set, keybind, and /api", () => {
    const reg = createCommandRegistry()
    const ctx: CompletionContext = {
      panes: [{ id: "p1", kind: "conversation" }, { id: "p2", kind: "todos" }],
      layoutContainers: [{ id: "c1", children: ["p1", "p2"], removable: false }],
      backendCommands: ["deploy"],
      models: ["anthropic/claude-sonnet-4", "openai/gpt-5"],
      sessions: [{ id: "hysec_1", title: "Alpha" }],
      interactions: ["i1"],
      agents: ["build", "plan"],
      apiOperations: apiOperationNames,
      permissionModes: ["ask", "auto"],
      presets: ["statusline", "workspace", "minimal", "dock"],
      webTab: false,
    }
    const vals = (input: string) => completeCommand(input, ctx, reg).map((c) => typeof c === "string" ? c : c.replacement)
    expect(vals("/depl")).toContain("/deploy")
    expect(vals("/model an")[0]).toBe("/model anthropic/claude-sonnet-4")
    expect(vals("/open hys")[0]).toBe("/open hysec_1")
    expect(vals("/set preset w")[0]).toBe("/set preset workspace")
    expect(vals("/layout sp")[0]).toBe("/layout split")
    expect(vals("/keybind s")).toContain("/keybind set")
    expect(vals("/api GET /v2/he").some((v) => v.includes("/v2/health"))).toBe(true)
    expect(operations()).toContain("/v2/health")
  })

  test("SecretEntry buffers secret text and handles backspace/clear", () => {
    const s = new SecretEntry()
    expect(s.length).toBe(0)
    s.append("hya://r/1#secret")
    expect(s.length).toBe(16)
    s.backspace()
    expect(s.length).toBe(15)
    expect(s.take().length).toBe(15)
    s.append("link👩🏽‍💻")
    s.backspace()
    expect(s.take()).toBe("link")
    s.append("x".repeat(4095) + "😀")
    expect(s.take()).toBe("x".repeat(4095))
    expect(s.length).toBe(0)
  })

  test("helpRows, helpPickerRows, and reloadSummary format cleanly", () => {
    const reg = createCommandRegistry()
    const merged = mergeCommandEntries(reg.list(), [])
    const rows = helpRows(merged)
    expect(rows.some((r) => r.group === "Commands")).toBe(true)
    expect(rows.some((r) => r.group === "Vim")).toBe(true)
    const picker = helpPickerRows(merged)
    expect(picker.length).toBeGreaterThan(10)
    expect(reloadSummary(reloadAllTargets.map((t) => ({ target: t, ok: true, text: t })))).toContain("Reloaded")
    expect(reloadSummary([{ target: "theme", ok: true, text: "theme" }, { target: "mcp", ok: false, text: "mcp: down" }])).toContain("Failed: mcp: down")
  })

  test("CommandRegistry.run executes handlers and delegates unknown commands to fallback", async () => {
    const calls: string[] = []
    const reg = new CommandRegistry(async (_ctx, inv) => { calls.push(`fb:${inv.name}:${inv.argumentsText}`) })
    reg.register({ name: "/ping", description: "Ping", run: async (_ctx, inv) => { calls.push(`ping:${inv.args.join(",")}`) } })
    const fakeCtx = {} as never
    await reg.dispatch("/ping a b", fakeCtx)
    await reg.dispatch("/unknown x", fakeCtx)
    expect(calls).toEqual(["ping:a,b", "fb:/unknown:x"])
  })
})

test("/model warns when the picked effort stays in the selector but none is sent", async () => {
  const store = createAppStore()
  const session: SessionInfo = { id: "a", agent: "hya-main", workdir: "/workspace", lastSeq: "1" }
  store.openSession(session)
  const client = new HyaClient("http://127.0.0.1:9999", "", async (_url, request) => Response.json(
    request?.method === "PATCH" ? { ...session, model: { providerId: "fake", modelId: "top", variant: "low" }, lastSeq: "2" } : {},
  ))
  await createCommandRegistry().dispatch("/model fake/top#low", { store, client, actions: { refresh: async () => {} } as AppActions })
  expect(store.state.status).toBe('⚠ Thinking effort "low" is not supported by fake/top; omitted thinking effort')
})

describe("Session commands answered after a switch", () => {
  const a: SessionInfo = { id: "a", agent: "hya-main", workdir: "/workspace", title: "Original", lastSeq: "1" }
  for (const command of ["/rename Renamed", "/model fake/model"]) {
    test(`${command} keeps session B open when A's response arrives after the switch`, async () => {
      const store = createAppStore()
      store.openSession(a)
      const patchStarted = Promise.withResolvers<void>(), patchResponse = Promise.withResolvers<SessionInfo>()
      const client = new HyaClient("http://127.0.0.1:9999", "", async (_url, request) => {
        if (request?.method === "PATCH") { patchStarted.resolve(); return Response.json(await patchResponse.promise) }
        return Response.json({})
      })
      const dispatched = createCommandRegistry().dispatch(command, { store, client, actions: { refresh: async () => {} } as AppActions })
      await Promise.race([patchStarted.promise, dispatched])
      store.openSession({ ...a, id: "b" })
      patchResponse.resolve({ ...a, title: "Renamed", lastSeq: "2" })
      await dispatched
      expect(store.state.selected?.id).toBe("b")
    })
  }
})
