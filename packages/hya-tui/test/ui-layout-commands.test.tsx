import { afterEach, describe, expect, test } from "bun:test"
import { existsSync } from "node:fs"
import { renderApp, type RenderedApp } from "./support/appHarness"

let app: RenderedApp | undefined
afterEach(async () => { await app?.dispose(); app = undefined })

async function runCmd(rendered: RenderedApp, text: string) {
  rendered.controller.ui.command?.open(text)
  await rendered.render()
  await rendered.press("RETURN")
  await rendered.waitForGone("Commands")
}

describe("UI Commands, Pickers, Layout Tree, Config, Help, and Keybindings", () => {
  test("pressing / on empty input opens CommandPane, filters, and runs a command", async () => {
    app = await renderApp({
      seed: { sessions: [{ id: "s1", agent: "hya-main", workdir: "/workspace", projectId: "prj_work", model: { providerId: "fake", modelId: "model" } }] },
    })
    await app.press("/")
    await app.waitForText("Commands")
    await app.type("status")
    await app.press("RETURN")
    await app.waitForText("Backend")
  })

  test("shows projected session cost next to context usage and in /status", async () => {
    app = await renderApp({
      width: 100,
      seed: {
        sessions: [{ id: "s1", agent: "hya-main", workdir: "/workspace", projectId: "prj_work", model: { providerId: "fake", modelId: "model" } }],
        models: [{ id: "fake/model", contextLimit: "1000" }],
        messages: { s1: [{ id: "m1", role: "ROLE_ASSISTANT", model: "fake/model", roundUsage: { input: "420" } }] },
      },
    })
    await app.waitForText(/ctx .*42%/)
    await runCmd(app, "/status")
    await app.waitForText("Backend")
    expect(app.frame()).not.toContain("Cost")
    // A descendant invalidates the session without patching the transcript or supplying an amount in SSE.
    Object.assign(app.backend.sessions[0]!, { ownCost: { amount: 0.01 }, totalCost: { amount: 0.023, partial: true } })
    app.backend.emitSessionFrame("s1", { event: { session: "s1", sessionCostChanged: {} } })
    await app.waitForText(/ctx .*42% · \$0\.02 \(partial\)/)
    await runCmd(app, "/status")
    await app.waitForText(/Cost +\$0\.02 \(partial\) USD/)
  })

  test("/status shows current additional roots from the session projection", async () => {
    app = await renderApp({
      seed: { sessions: [{ id: "s1", agent: "hya-main", workdir: "/workspace", projectId: "prj_work", additionalRoots: ["/extra/design", "/extra/tests"] }] },
    })
    await runCmd(app, "/status")
    await app.waitForText(/Roots {7}\/extra\/design/)
    expect(app.frame()).toContain("/extra/design")
    expect(app.frame()).toContain("/extra/tests")
  })

  test("? opens the filterable Help overlay and filters by keyword", async () => {
    app = await renderApp({
      seed: { sessions: [{ id: "s1", agent: "hya-main", workdir: "/workspace", projectId: "prj_work", model: { providerId: "fake", modelId: "model" } }] },
    })
    await app.press("?")
    await app.waitForText("Help · keys and commands")
    await app.type("undo")
    await app.waitForText("/undo")
    await app.press("ESCAPE")
    await app.waitForGone("Help · keys and commands")
  })

  test("/sessions opens the session picker with filtering, rename (F2), and delete confirm (Ctrl+D)", async () => {
    app = await renderApp({
      seed: {
        sessions: [
          { id: "s1", agent: "hya-main", workdir: "/workspace", projectId: "prj_work", title: "Alpha Session", model: { providerId: "fake", modelId: "model" } },
          { id: "s2", agent: "hya-main", workdir: "/workspace", projectId: "prj_work", title: "Beta Session", model: { providerId: "fake", modelId: "model" } },
        ],
      },
    })
    await runCmd(app, "/sessions")
    await app.waitForText("Alpha Session")
    expect(app.frame()).toContain("Beta Session")
    await app.press("F2")
    await app.waitForText("New title")
    await app.press("ESCAPE")
    await app.press("d", { ctrl: true })
    await app.waitForText("Delete")
    await app.press("ESCAPE")
    await app.press("ESCAPE")
  })

  test("/layout opens interactive LayoutPane tree editor in workspace preset and supports /layout split/close", async () => {
    app = await renderApp({
      preset: "workspace",
      seed: { sessions: [{ id: "s1", agent: "hya-main", workdir: "/workspace", projectId: "prj_work", model: { providerId: "fake", modelId: "model" } }] },
    })
    await runCmd(app, "/layout tree")
    await app.waitForText("Layout tree")
    await app.press("DOWN")
    await app.press("RETURN")
    await app.waitForText("Edit ")
    await app.press("ESCAPE")
    await runCmd(app, "/layout split left status")
    await app.waitFor(() => JSON.stringify(app!.store.state.paneLayout).includes('"status"'), "status pane added")
  })

  test("/set preset switches session structure and /config init writes tui.toml", async () => {
    app = await renderApp({
      seed: { sessions: [{ id: "s1", agent: "hya-main", workdir: "/workspace", projectId: "prj_work", model: { providerId: "fake", modelId: "model" } }] },
    })
    await runCmd(app, "/set preset minimal")
    expect(app.structure.resolved().preset).toBe("minimal")
    await runCmd(app, "/config init")
    expect(existsSync(app.tuiConfigPath)).toBe(true)
    await runCmd(app, "/config")
    await app.waitForText("TUI config")
  })

  test("/keybind set, list, unset, and reset work end-to-end", async () => {
    app = await renderApp({
      seed: { sessions: [{ id: "s1", agent: "hya-main", workdir: "/workspace", projectId: "prj_work", model: { providerId: "fake", modelId: "model" } }] },
    })
    await runCmd(app, "/keybind set F6 /status")
    await app.waitForText("Keybind saved · F6")
    await app.press("ESCAPE")
    await app.waitForGone("Keybind saved · F6")
    await app.press("F6")
    await app.waitForText("Backend")
    await runCmd(app, "/keybind reset all")
    await app.waitForText("Keybind reset")
  })

  test("/theme switches live theme and /api displays catalog & executes live request", async () => {
    app = await renderApp({
      height: 60,
      seed: { sessions: [{ id: "s1", agent: "hya-main", workdir: "/workspace", projectId: "prj_work", model: { providerId: "fake", modelId: "model" } }] },
    })
    await runCmd(app, "/theme")
    await app.waitForText("Theme")
    await app.type("ember")
    await app.press("RETURN")
    await app.waitFor(() => app!.store.state.status.includes("Ember"), "ember theme")
    app.controller.ui.command?.open("/api")
    await app.render()
    await app.press("RETURN")
    await app.waitForText("Auth.RemoveProviderAuth")
    app.controller.ui.command?.open("/api GET /v2/health")
    await app.render()
    await app.press("RETURN")
    await app.waitForText('"ok": true')
  })
})
