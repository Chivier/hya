import { afterEach, describe, expect, spyOn, test } from "bun:test"
import { mkdtempSync, rmSync } from "node:fs"
import { tmpdir } from "node:os"
import { join } from "node:path"
import { HttpError } from "../src/client"
import { renderApp, type RenderedApp } from "./support/appHarness"

let app: RenderedApp | undefined
const cleanup: string[] = []
afterEach(async () => { await app?.dispose(); app = undefined; for (const d of cleanup.splice(0)) rmSync(d, { recursive: true, force: true }) })

async function runCmd(rendered: RenderedApp, text: string) {
  rendered.controller.ui.command?.open(text)
  await rendered.render()
  await rendered.press("RETURN")
  await rendered.waitForGone("Commands")
}

describe("UI Composer, StatusLine, Dock, Vim, Chips, and Input", () => {
  test("renders statusline preset with model/mode and dock preset with band style + todos", async () => {
    app = await renderApp({
      preset: "dock",
      seed: {
        sessions: [{ id: "s1", agent: "hya-main", workdir: "/workspace", projectId: "prj_work", model: { providerId: "fake", modelId: "model" } }],
        todos: { s1: [{ id: "t1", content: "Ship 5x refactor", status: "TODO_STATUS_IN_PROGRESS" }] },
      },
    })
    const frame = app.frame()
    expect(frame).toContain("Ship 5x refactor")
    expect(frame).toContain("model")
  })

  test("wide history, mentions, command text and paste chips use string boundaries", async () => {
    app = await renderApp({ seed: { sessions: [{ id: "s1", agent: "hya-main", workdir: "/workspace", projectId: "prj_work" }] } })
    const input = () => app!.controller.ui.composerInput!
    await app.paste("你好世界")
    await app.press("ESCAPE")
    await app.press("ARROW_UP")
    await app.type("x")
    expect(input()).toEqual({ text: "你好世界x", cursor: 5 })
    await app.press("ESCAPE")

    spyOn(app.client, "findFiles").mockResolvedValue(["src/中文.ts"])
    await app.paste("你好你好 @sr more")
    for (let i = 0; i < 5; i++) await app.press("ARROW_LEFT")
    await app.waitForText("src/中文.ts")
    await app.press("TAB")
    await app.type("x")
    expect(input().text).toBe("你好你好 @src/中文.tsx more")
    await app.press("ESCAPE")

    await app.paste("中文 ")
    const large = Array.from({ length: 14 }, (_, i) => `第${i}行`).join("\n")
    await app.paste(large)
    await app.waitForText("[paste #1")
    await app.press("BACKSPACE")
    await app.press("BACKSPACE")
    expect(input().text).toBe("中文 ")
    await app.paste(large)
    expect(app.controller.ui.expandChip?.()).toBe(true)
    await app.type("x")
    expect(input().text).toBe("中文 " + large + "x ")

    app.controller.ui.command?.open("/rename 中文")
    await app.render()
    await app.type("x")
    expect(app.controller.ui.commandInput?.text).toBe("/rename 中文x")
  })

  test("vim deletes the character under the cursor after a wide prefix", async () => {
    app = await renderApp({ seed: { sessions: [{ id: "s1", agent: "hya-main", workdir: "/workspace", projectId: "prj_work" }] } })
    await runCmd(app, "/vim on")
    await app.paste("你好abc")
    await app.press("ESCAPE")
    await app.press("h")
    await app.press("h")
    await app.press("x")
    expect(app.controller.ui.composerInput).toEqual({ text: "你好bc", cursor: 2 })
  })

  test("large bracketed paste folds into a paste chip and /paste expand restores it", async () => {
    app = await renderApp({
      seed: { sessions: [{ id: "s1", agent: "hya-main", workdir: "/workspace", projectId: "prj_work", model: { providerId: "fake", modelId: "model" } }] },
    })
    const big = Array.from({ length: 14 }, (_, i) => `line-${i + 1}`).join("\n")
    await app.paste(big)
    await app.waitForText("[paste #1")
    await runCmd(app, "/paste expand")
    await app.waitForText("line-14")
  })

  test("vim mode toggles via /vim, switches insert/normal on Esc, and edits draft", async () => {
    app = await renderApp({
      seed: { sessions: [{ id: "s1", agent: "hya-main", workdir: "/workspace", projectId: "prj_work", model: { providerId: "fake", modelId: "model" } }] },
    })
    await runCmd(app, "/vim on")
    await app.type("hello world")
    await app.press("ESCAPE")
    await app.waitFor(() => app!.store.state.vimMode === "normal", "vim normal")
    await app.press("0")
    await app.press("d")
    await app.press("w")
    await app.render()
    expect(app.frame()).toContain("world")
    expect(app.frame()).not.toContain("hello world")
    await app.press("i")
    await app.waitFor(() => app!.store.state.vimMode === "insert", "vim insert")
  })

  test("!shell input submits a shell turn to the backend", async () => {
    app = await renderApp({
      seed: {
        sessions: [{ id: "s1", agent: "hya-main", workdir: "/workspace", projectId: "prj_work", model: { providerId: "fake", modelId: "model" } }],
      },
    })
    await app.submit("!echo from-shell")
    await app.waitForText("from-shell")
  })

  test("Ctrl+C clears non-empty input, then double-press triggers archive quit", async () => {
    app = await renderApp({
      seed: { sessions: [{ id: "s1", agent: "hya-main", workdir: "/workspace", projectId: "prj_work", model: { providerId: "fake", modelId: "model" } }] },
    })
    await app.type("draft text")
    expect(app.frame()).toContain("draft text")
    await app.press("c", { ctrl: true })
    await app.render()
    expect(app.frame()).not.toContain("draft text")
    expect(app.quitCalls).toEqual([])
    await app.press("c", { ctrl: true })
    expect(app.quitCalls).toEqual(["archive"])
  })

  test("Ctrl+X / opens the command pane without losing the message draft", async () => {
    app = await renderApp({
      seed: { sessions: [{ id: "s1", agent: "hya-main", workdir: "/workspace", projectId: "prj_work", model: { providerId: "fake", modelId: "model" } }] },
    })
    await app.type("keep my draft")
    await app.press("x", { ctrl: true })
    await app.press("/")
    await app.waitForText("Commands")
    await app.press("ESCAPE")
    await app.waitForGone("Commands")
    expect(app.frame()).toContain("keep my draft")
  })

  test("refuses to send a bare relay link in chat and opens masked secret entry on /connect-remote", async () => {
    app = await renderApp({
      bridge: async () => { throw new Error("bridge not needed") },
      seed: { sessions: [{ id: "s1", agent: "hya-main", workdir: "/workspace", projectId: "prj_work", model: { providerId: "fake", modelId: "model" } }] },
    })
    const offer = "hya-pair://v2/#NeverStoreThis"
    await app.paste("message\n".repeat(15) + offer)
    await app.waitForText("Not sent · the input holds a relay link")
    expect(app.frame()).not.toContain("NeverStoreThis")
    expect(app.controller.ui.composerInput?.text ?? "").toBe("")
    await app.press("x", { ctrl: true })
    await app.press("/")
    await app.waitForText("Commands")
    await app.paste(offer)
    expect(app.frame()).not.toContain("NeverStoreThis")
    expect(app.controller.ui.commandInput?.text).not.toContain("NeverStoreThis")
    await app.press("ESCAPE")
    await app.submit("hya://relay.example/room#topsecret")
    await app.waitFor(() => app!.store.state.status.includes("relay link"), "relay link refused")
    await runCmd(app, "/connect-remote")
    await app.waitForText("Relay link")
    await app.paste(offer)
    expect(app.frame()).not.toContain("NeverStoreThis")
    expect(app.frame()).toContain("•")
    await app.press("ESCAPE")
    await app.waitForGone("Relay link")
  })

  test("Ctrl+D on empty input calls background quit; in webTab shows tab notice instead", async () => {
    app = await renderApp({
      webTab: true,
      seed: { sessions: [{ id: "s1", agent: "hya-main", workdir: "/workspace", projectId: "prj_work", model: { providerId: "fake", modelId: "model" } }] },
    })
    await app.press("d", { ctrl: true })
    await app.waitFor(() => app!.store.state.status.includes("Close the tab"), "webTab notice")
    expect(app.quitCalls).toEqual([])
  })

  test("command pane Enter runs a prefix match or a picked entry, never an unpicked fuzzy match or a refresh-shifted pick", async () => {
    app = await renderApp({ seed: { sessions: [{ id: "s1", agent: "hya-main", workdir: "/workspace", projectId: "prj_work", model: { providerId: "fake", modelId: "model" } }] } })
    for (const fuzzy of ["/rsm", "/rnm"]) {
      await runCmd(app, fuzzy)
      await app.waitForText(`Unknown command ${fuzzy}`)
      expect(app.frame()).not.toContain("Enter resumes")
    }
    await runCmd(app, "/thinki")
    await app.waitFor(() => app!.store.state.thinking, "/thinki runs /thinking")
    app.controller.ui.command?.open("/rsm")
    await app.render()
    await app.press("ARROW_DOWN")
    app.store.set("backendCommands", [...app.store.state.backendCommands, { name: "rasmus", description: "added by a refresh", source: "command" }])
    await app.press("RETURN")
    await app.waitForText("Enter resumes")
    expect(app.backend.calls.some((c) => c.path.includes("rasmus"))).toBe(false)
  })

  test("Enter applies a selected effort once and Tab completes only one argument", async () => {
    app = await renderApp({ seed: { sessions: [{ id: "s1", agent: "hya-main", workdir: "/workspace", projectId: "prj_work", model: { providerId: "fake", modelId: "model" } }] } })
    const command = app.controller.ui.command!
    command.open("/effort m")
    await app.render()
    await app.press("ARROW_DOWN")
    await app.press("RETURN")
    expect(command.active()).toBe(false)
    await app.waitFor(() => app!.store.state.selected?.effectiveEffort === "medium", "selected effort")
    command.open("/think hi")
    await app.render()
    await app.press("TAB")
    expect(command.active()).toBe(true)
    await app.press("RETURN")
    await app.waitFor(() => app!.store.state.selected?.effectiveEffort === "high", "completed effort")
    expect(app.backend.calls.filter((c) => c.method === "PUT" && c.path.includes("model-effort-preferences"))).toHaveLength(2)
  })

  test("Up/Down and Ctrl+P/N recall prompt history across wrapped rows and restarts", async () => {
    const seed = { autoReply: "ok", sessions: [{ id: "s1", agent: "hya-main", workdir: "/workspace", projectId: "prj_work", model: { providerId: "fake", modelId: "model" } }] }
    const configDir = mkdtempSync(join(tmpdir(), "hya-tui-history-")); cleanup.push(configDir)
    app = await renderApp({ seed, width: 60, configDir })
    const input = () => app!.controller.ui.composerInput ?? { text: "", cursor: 0 }
    const idle = () => app!.waitFor(() => !app!.store.state.running, "turn finished")
    await app.submit("first prompt"); await idle()
    await app.submit("second prompt"); await idle()
    await app.type("draft")
    await app.press("ARROW_UP"); expect(input()).toEqual({ text: "second prompt", cursor: 13 })
    await app.press("p", { ctrl: true }); expect(input().text).toBe("first prompt")
    await app.press("ARROW_DOWN"); expect(input()).toEqual({ text: "second prompt", cursor: 0 })
    await app.press("n", { ctrl: true }); expect(input()).toEqual({ text: "draft", cursor: 5 })
    await app.press("ESCAPE"); expect(input().text).toBe("")
    await app.press("ARROW_UP"); expect(input().text).toBe("draft")
    await app.press("ESCAPE"); await app.press("ARROW_UP"); expect(input().text).toBe("draft")
    await app.press("ESCAPE")
    const long = "a long prompt that wraps onto a second row of the narrow composer input"
    await app.type(long); await app.press("ARROW_UP"); expect(input().text).toBe(long)
    await app.press("ARROW_UP"); expect(input().text).toBe("draft")
    await app.dispose()
    app = await renderApp({ seed, configDir }); await app.waitForText("No messages yet")
    await app.press("ARROW_UP"); expect(input().text).toBe("draft")
    await app.press("ARROW_UP"); expect(input().text).toBe("second prompt")
  })
})

describe("Backend switch failures", () => {
  const switchingApp = () => renderApp({
    env: { ...process.env, HYA_TUI_RECONNECT_GAP_MS: "10" },
    probe: async () => false,
    reconnect: async () => ({ url: "http://127.0.0.1:9998", pid: 9998, started: true }),
    seed: { sessions: [{ id: "s1", agent: "hya-main", workdir: "/workspace", projectId: "prj_work" }] },
  })

  test("a project deleted on the replacement backend does not fail the switch", async () => {
    app = await switchingApp()
    await app.waitFor(() => app!.store.state.connected, "initial session stream")
    spyOn(app.client, "getProject").mockImplementation(async (id) => { throw new HttpError(404, "GET", `/v2/projects/${id}`, "project not found") })
    app.backend.closeAllStreams()
    await app.waitFor(() => app!.store.state.serverUrl === "http://127.0.0.1:9998" && app!.store.state.connected && !app!.controller.promptSubmissionBlocked, "switch to the replacement backend")
  })

  test("a failed switch names /reconnect, and so does a prompt sent while it blocks the composer", async () => {
    app = await switchingApp()
    await app.waitFor(() => app!.store.state.connected, "initial session stream")
    const getProject = app.client.getProject.bind(app.client), lookup = spyOn(app.client, "getProject")
    lookup.mockImplementation(async (id) => { throw new HttpError(503, "GET", `/v2/projects/${id}`, "replacement backend warming up") })
    app.backend.closeAllStreams()
    await app.waitFor(() => app!.store.state.status.endsWith("· /reconnect to try again"), "failed switch status")
    await app.submit("hello")
    await app.waitFor(() => app!.store.state.status.startsWith("Not sent") && app!.store.state.status.endsWith("/reconnect to try again"), "blocked submit status")
    lookup.mockImplementation(getProject)
    await app.controller.reconnect()
    await app.waitFor(() => app!.store.state.connected && !app!.controller.promptSubmissionBlocked, "manual reconnect")
  })
})
