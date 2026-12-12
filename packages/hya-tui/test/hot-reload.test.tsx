import { afterAll, afterEach, describe, expect, test } from "bun:test"
import { mkdirSync, mkdtempSync, rmSync, utimesSync, writeFileSync } from "node:fs"
import { tmpdir } from "node:os"
import { join } from "node:path"
import { reloadNoticeFor } from "../src/app/run"
import { HyaClient } from "../src/client"
import { completeCommand, parseUpdateCommand } from "../src/commands"
import { GrpcHyaClient, resolveGrpcOperation, type GrpcWire } from "../src/grpc_client"
import { useCompiledBundle } from "../src/main"
import { parseReloadRequest, reloadArguments, requestReload, supervise, takeReloadState } from "../src/reload"
import { formatUpdateProgress } from "../src/state/store"
import { builtinTuiCatalogEntry, renderApp, type RenderedApp } from "./support/appHarness"
import { jsonResponse, tuiCatalogEntry } from "./support/mockBackend"

const temp = mkdtempSync(join(tmpdir(), "hya-hot-reload-test-"))
let app: RenderedApp | undefined

afterEach(async () => {
  await app?.dispose()
  app = undefined
})
afterAll(() => rmSync(temp, { recursive: true, force: true }))

function probeBundle(name: string, label: string): string {
  const dir = join(temp, name)
  mkdirSync(join(dir, "tui"), { recursive: true })
  writeFileSync(
    join(dir, "bundle.yaml"),
    "identity:\n  id: acme/probe\nassets:\n  - { id: tui-main, path: tui/main.ts }\ntui:\n  api_version: 2\n  entry: tui/main.ts\n  sdk: \"2.1.0\"\n  permissions: [tui.status_item]\n",
  )
  writeFileSync(
    join(dir, "tui/main.ts"),
    `import { defineTuiExtension } from "@hya/tui-sdk"\nexport default defineTuiExtension({ activate(api) { api.registerStatusItem({ id: "probe", label: "Probe", priority: 1, render: () => ${JSON.stringify(label)} }) } })\n`,
  )
  return dir
}

describe("Hot-reload TUI & hya.v2 protocol", () => {
  test("reloadArguments, supervise(--config=/dev/null + reason), reloadNoticeFor, and useCompiledBundle", async () => {
    expect(reloadArguments(["--dir", "/w", "--server", "http://127.0.0.1:1234", "--db", "/d.db"], { session: "s2", dropServer: true })).toEqual(["--dir", "/w", "--db", "/d.db", "--session", "s2"])
    expect(reloadArguments(["--dir", "/w", "--server-ready-file", "/tmp/r.json"], { session: "s2", dropServer: true })).toEqual(["--dir", "/w", "--session", "s2"])

    expect(reloadNoticeFor("reload")).toBe("TUI reloaded")
    expect(reloadNoticeFor("update")).toBe("TUI reloaded (updated)")
    expect(reloadNoticeFor("restart")).toBe("TUI reloaded (hya server restart)")
    expect(reloadNoticeFor(undefined)).toBe("TUI reloaded (hya server restart)")

    const f = join(temp, "reload-reason.json")
    requestReload(f, { argv: ["--session", "s2"], draft: { text: "hi", cursor: 2 }, reason: "update" })
    expect(parseReloadRequest(JSON.stringify({ argv: ["--session", "s2"], draft: { text: "hi", cursor: 2 }, reason: "update" }))).toEqual({
      argv: ["--session", "s2"],
      draft: { text: "hi", cursor: 2 },
      reason: "update",
    })
    expect(takeReloadState({ HYA_TUI_RELOAD: JSON.stringify({ draft: { text: "a", cursor: 1 }, reason: "reload" }) })).toEqual({
      draft: { text: "a", cursor: 1 },
      reason: "reload",
    })

    const cmds: string[][] = []
    let runs = 0
    const code = await supervise({
      bun: "bun", entry: "src/main.ts", argv: ["--dir", "/w", "--web-tab"], env: {}, file: f,
      onSignal: () => {},
      spawn: (cmd, childEnv) => {
        cmds.push(cmd)
        runs++
        if (runs === 1) {
          requestReload(childEnv.HYA_TUI_RELOAD_FILE!, { argv: ["--dir", "/w", "--web-tab", "--session", "s2"], reason: "update" })
          return { exited: Promise.resolve(75), kill: () => {} }
        }
        expect(JSON.parse(childEnv.HYA_TUI_RELOAD!)).toEqual({ reason: "update" })
        return { exited: Promise.resolve(0), kill: () => {} }
      },
    })
    expect(code).toBe(0)
    expect(cmds[0]).toEqual(["bun", "--config=/dev/null", "src/main.ts", "--dir", "/w", "--web-tab"])
    expect(cmds[1]).toEqual(["bun", "--config=/dev/null", "src/main.ts", "--dir", "/w", "--web-tab", "--session", "s2"])

    // useCompiledBundle detects edits in arbitrary src/ subdirectories
    const pkg = join(temp, "fake-tui")
    mkdirSync(join(pkg, "dist"), { recursive: true })
    mkdirSync(join(pkg, "test"), { recursive: true })
    mkdirSync(join(pkg, "src/extensions"), { recursive: true })
    const compiled = join(pkg, "dist/app.js")
    const nested = join(pkg, "src/extensions/manager.ts")
    writeFileSync(compiled, "// compiled")
    writeFileSync(nested, "// old")
    const t0 = new Date(Date.now() - 10_000), t1 = new Date(Date.now() - 5_000), t2 = new Date(Date.now())
    utimesSync(nested, t0, t0)
    utimesSync(compiled, t1, t1)
    expect(useCompiledBundle(compiled, pkg, {})).toBe(true)
    utimesSync(nested, t2, t2)
    expect(useCompiledBundle(compiled, pkg, {})).toBe(false)
  })

  test("GrpcHyaClient recreates wire on endpoint switch or forceReconnect", () => {
    const created: string[] = [], closed: string[] = []
    const factory = (ep: string): GrpcWire => {
      created.push(ep)
      return { unary: async () => ({}), stream: async () => {}, close: () => { closed.push(ep) } }
    }
    const client = new GrpcHyaClient("127.0.0.1:50051", "/w", factory)
    expect(created).toEqual(["127.0.0.1:50051"])
    client.setBaseUrl("grpc://127.0.0.1:50051")
    expect(created).toEqual(["127.0.0.1:50051"])
    client.setBaseUrl("grpc://127.0.0.1:50051", undefined, { forceReconnect: true })
    expect(closed).toEqual(["127.0.0.1:50051"])
    expect(created).toEqual(["127.0.0.1:50051", "127.0.0.1:50051"])
    client.setBaseUrl("grpc://127.0.0.1:50052")
    expect(closed).toEqual(["127.0.0.1:50051", "127.0.0.1:50051"])
    expect(created).toEqual(["127.0.0.1:50051", "127.0.0.1:50051", "127.0.0.1:50052"])
    client.close()
  })

  test("HyaClient drain target routes pinned session calls and drain interactions to drainUrl while /v2/sessions hits mainUrl", async () => {
    const seen: string[] = []
    const client = new HyaClient("http://127.0.0.1:4096", "/w", async (input) => {
      seen.push(input)
      return jsonResponse({ ok: true, session: { id: "s_new", agent: "a", workdir: "/w" }, applied: true })
    })
    client.setDrainTarget("s_old", "http://127.0.0.1:49999")
    await client.cancelTurn("s_old", "current")
    await client.getSession("s_old")
    await client.respondInteraction("ask_1", { permission: { allowed: true, persist: false } }, { drain: true })
    await client.createSession("a", "", { workdir: "/w" })
    expect(seen[0]).toStartWith("http://127.0.0.1:49999/v2/sessions/s_old/turns/current/cancel")
    expect(seen[1]).toBe("http://127.0.0.1:49999/v2/sessions/s_old")
    expect(seen[2]).toBe("http://127.0.0.1:49999/v2/interactions/ask_1/respond")
    expect(seen[3]).toBe("http://127.0.0.1:4096/v2/sessions")
    client.clearDrainTarget()
    await client.getSession("s_old")
    expect(seen[4]).toBe("http://127.0.0.1:4096/v2/sessions/s_old")
  })

  test("CatalogUpdated isolates pinned session extensions and shows 1-row banner until /reload", async () => {
    const context = builtinTuiCatalogEntry("basic-tui-components")
    const v1 = tuiCatalogEntry(probeBundle("probe-v1", "ext gen1"))
    const v2 = tuiCatalogEntry(probeBundle("probe-v2", "ext gen2"))
    let reloaded = false
    app = await renderApp({
      preset: "workspace",
      loadExtensions: true,
      seed: {
        generation: "1",
        instanceId: "inst-1",
        sessions: [{
          id: "hysec_1", agent: "hya-main", workdir: "/workspace", projectId: "prj_work",
          kind: "SESSION_KIND_PROJECT", runtimeGeneration: "1", latestGeneration: "1",
        }],
        tuiExtensions: [context, v1],
        onRequest: (method, path) => {
          if (method === "GET" && path.startsWith("/v2/tui-extensions")) {
            return jsonResponse({ extensions: reloaded ? [context, v2] : [context, v1], generation: reloaded ? "2" : "1" })
          }
          return undefined
        },
      },
      startup: { continue: false, session: "hysec_1" },
    })
    await app.waitForText("ext gen1")

    // Simulate live bundle upgrade while hysec_1 stays pinned to gen 1
    const s = app.backend.sessions.find((r) => r.id === "hysec_1")!
    s.latestGeneration = "2"
    s.reloadPending = true
    s.bundlesOutdated = true
    app.backend.tuiExtensions = [context, v2]
    app.backend.emitGlobal({ catalogUpdated: { generation: "2", bundlesChanged: true } })

    await app.waitForText("newer bundles installed · /reload to use them")
    await Bun.sleep(200)
    // Pinned session must NOT have leaked gen2 extension!
    expect(app.frame()).toContain("ext gen1")
    expect(app.frame()).not.toContain("ext gen2")

    // Check /status displays generation & instance info
    await app.submit("/status")
    await app.waitForText("session gen 1 · latest 2 · reload pending")
    expect(app.frame()).toContain("inst-1")

    // Explicit /reload rebinds session to gen 2 and hot-reloads extension in-process
    reloaded = true
    await app.submit("/reload")
    await app.waitForText("ext gen2")
    await app.waitForGone("newer bundles installed")
    expect(app.store.state.selected?.runtimeGeneration).toBe("2")
  })

  test("/reload refuses while busy unless --force, triggers reloadTui on tuiBuildId change, and supports /reload server", async () => {
    const reloadTuiCalls: Array<{ reason?: string; server?: string }> = []
    app = await renderApp({
      preset: "statusline",
      reloadTui: (opts) => reloadTuiCalls.push(opts ?? {}),
      seed: {
        generation: "1",
        instanceId: "inst-1",
        tuiBuildId: "build-old",
        sessions: [{
          id: "hysec_1", agent: "hya-main", workdir: "/workspace", projectId: "prj_work",
          kind: "SESSION_KIND_PROJECT", busy: true, runtimeGeneration: "1", latestGeneration: "2", reloadPending: true,
        }],
      },
      startup: { continue: false, session: "hysec_1" },
    })
    await app.waitForText("update available · /reload or interrupt+restart to apply")

    // Busy session refuses bare /reload
    await app.submit("/reload")
    await app.waitForText("a turn is running")
    expect(app.backend.calls.some((c) => c.path === "/v2/sessions/hysec_1/reload")).toBe(false)

    // /reload --force sends forceCancel: true
    await app.submit("/reload --force")
    await app.waitFor(() => app!.backend.calls.some((c) => c.path === "/v2/sessions/hysec_1/reload" && (c.body as { forceCancel?: boolean })?.forceCancel === true), "reload --force call")
    expect(reloadTuiCalls.length).toBe(0)

    // /reload server --binary hits POST /v2/server:reload
    await app.submit("/reload server --binary")
    await app.waitFor(() => app!.backend.calls.some((c) => c.path === "/v2/server:reload" && (c.body as { binary?: boolean })?.binary === true), "server reload call")

    // When ServerGenerationAvailable advertises a new tuiBuildId, /reload calls reloadTui({ reason: "update" })
    app.backend.emitGlobal({
      serverGenerationAvailable: {
        instanceId: "inst-2",
        version: "0.64.0",
        url: "http://127.0.0.1:9999",
        tuiBuildId: "build-new",
        currentProcessDraining: true,
      },
    })
    await app.waitForText("hya 0.64.0 ready · /reload to switch")
    await app.submit("/reload")
    expect(reloadTuiCalls).toEqual([{ reason: "update", server: "http://127.0.0.1:9999" }])
  })

  test("Tier 2 drain pins active session controls to drainUrl, switches on /new, and holds queued prompts until handoff on Esc", async () => {
    const newServerUrls: string[] = []
    app = await renderApp({
      preset: "statusline",
      seed: {
        generation: "1",
        instanceId: "inst-old",
        sessions: [{
          id: "hysec_1", agent: "hya-main", workdir: "/workspace", projectId: "prj_work",
          kind: "SESSION_KIND_PROJECT", busy: true, runtimeGeneration: "1", latestGeneration: "1",
        }],
        onTurn: (sid, body) => {
          newServerUrls.push(`${app!.client.baseUrl}|${sid}|${JSON.stringify(body)}`)
          return { id: "turn_2", state: "TURN_STATE_RUNNING" }
        },
      },
      startup: { continue: false, session: "hysec_1" },
    })

    // Emit Tier 2 draining notice while session is busy
    app.backend.emitSession("hysec_1", {
      seq: "0",
      serverGenerationAvailable: {
        instanceId: "inst-new",
        version: "0.64.0",
        url: "http://127.0.0.1:9999",
        drainUrl: "http://127.0.0.1:19999",
        currentProcessDraining: true,
      },
    })
    await app.waitForText("hya 0.64.0 ready · /reload or interrupt+restart to switch")
    expect(app.client.drainUrl).toBe("http://127.0.0.1:19999")

    // Queue a prompt while running, then cancel -> queued prompt MUST wait for handoff!
    app.store.set("running", true)
    app.store.set("turnId", "turn_1")
    app.store.enqueue("after handoff", "hysec_1")
    await app.controller.cancelTurn()
    app.backend.emitSession("hysec_1", { messageFinished: { message: "turn_1", finish: "FINISH_REASON_CANCELLED" } })
    await Bun.sleep(50)
    expect(newServerUrls.length).toBe(0)

    // Old server releases idle session with silent handoff
    app.backend.emitSession("hysec_1", { seq: "0", serverStopping: { reason: "handoff" } })
    await app.waitFor(() => newServerUrls.length === 1, "queued prompt sent after handoff")
    expect(app.client.drainUrl).toBeUndefined()
    expect(app.store.state.serverDraining).toBe(false)
    expect(newServerUrls[0]).toContain("after handoff")

    // /new switches directly to pendingServerUpdate.url before creating the session
    app.backend.emitGlobal({
      serverGenerationAvailable: {
        instanceId: "inst-3",
        version: "0.65.0",
        url: "http://127.0.0.1:9998",
        drainUrl: "http://127.0.0.1:19998",
        currentProcessDraining: true,
      },
    })
    await app.waitForText("hya 0.65.0 ready")
    await app.submit("/new")
    await app.waitFor(() => app!.client.baseUrl === "http://127.0.0.1:9998", "switched to new server URL on /new")
    expect(app.store.state.serverDraining).toBe(false)
  })

  test("serverStopping with reason 'upgrade' triggers silent handoff, clears drainTarget, and releases holdDrainForHandoff", async () => {
    const submitted: string[] = []
    app = await renderApp({
      preset: "statusline",
      seed: {
        generation: "1",
        instanceId: "inst-old",
        sessions: [{
          id: "hysec_1", agent: "hya-main", workdir: "/workspace", projectId: "prj_work",
          kind: "SESSION_KIND_PROJECT", busy: true, runtimeGeneration: "1", latestGeneration: "1",
        }],
        onTurn: (sid, body) => {
          submitted.push(`${app!.client.baseUrl}|${sid}|${JSON.stringify(body)}`)
          return { id: "turn_next", state: "TURN_STATE_RUNNING" }
        },
      },
      startup: { continue: false, session: "hysec_1" },
    })

    app.backend.emitSession("hysec_1", {
      seq: "0",
      serverGenerationAvailable: {
        instanceId: "inst-new",
        version: "0.64.0",
        url: "http://127.0.0.1:9999",
        drainUrl: "http://127.0.0.1:19999",
        currentProcessDraining: true,
      },
    })
    await app.waitForText("hya 0.64.0 ready · /reload or interrupt+restart to switch")
    expect(app.client.drainUrl).toBe("http://127.0.0.1:19999")

    app.store.set("running", true)
    app.store.set("turnId", "turn_1")
    app.store.enqueue("after upgrade exit", "hysec_1")
    await app.controller.cancelTurn()
    app.backend.emitSession("hysec_1", { messageFinished: { message: "turn_1", finish: "FINISH_REASON_CANCELLED" } })
    await Bun.sleep(50)
    expect(submitted.length).toBe(0)

    // Predecessor exits after last pinned session finishes and emits reason: "upgrade"
    app.backend.emitSession("hysec_1", { seq: "0", serverStopping: { reason: "upgrade" } })
    await app.waitFor(() => submitted.length === 1, "queued prompt sent after upgrade handoff")
    expect(app.client.drainUrl).toBeUndefined()
    expect(app.store.state.serverDraining).toBe(false)
    expect(app.store.state.pendingServerUpdate).toBeUndefined()
    expect(submitted[0]).toContain("after upgrade exit")
  })

  test("parseUpdateCommand, completion, formatUpdateProgress, and gRPC route mapping for /v2/system/update/*", () => {
    expect(parseUpdateCommand([])).toEqual({ action: "check" })
    expect(parseUpdateCommand(["check", "--version", "0.65.0", "--bundles=all"])).toEqual({
      action: "check", version: "0.65.0", bundlesMode: "all",
    })
    expect(parseUpdateCommand(["apply", "--version=0.65.0", "--bundles", "compat", "--force"])).toEqual({
      action: "apply", version: "0.65.0", bundlesMode: "compat", force: true,
    })
    expect(parseUpdateCommand(["apply", "--no-bundles"])).toEqual({
      action: "apply", bundlesMode: "none",
    })
    expect(parseUpdateCommand(["rollback", "--force"])).toEqual({
      action: "rollback", force: true,
    })
    for (const bad of [["bogus"], ["check", "--force"], ["apply", "--bundles=invalid"], ["apply", "--version"], ["rollback", "--version", "0.64.0"]]) {
      expect(() => parseUpdateCommand(bad)).toThrow()
    }

    const ctx = { backendCommands: [], models: [], sessions: [], interactions: [], agents: [], apiOperations: [] }
    expect(completeCommand("/update ", ctx)).toContain("/update apply")
    expect(completeCommand("/update ", ctx)).toContain("/update rollback")
    expect(completeCommand("/update apply --bundles ", ctx)).toEqual([
      "/update apply --bundles all",
      "/update apply --bundles compat",
      "/update apply --bundles none",
      "/update apply --bundles profile",
    ])

    expect(formatUpdateProgress({ phase: "downloading", percent: 45, version: "0.65.0", detail: "fetching archive" })).toBe(
      "Updating hya (0.65.0) · downloading 45% · fetching archive",
    )
    expect(formatUpdateProgress({ phase: "done", percent: 100, version: "0.65.0", done: true })).toBe(
      "Update complete (0.65.0)",
    )
    expect(formatUpdateProgress({ phase: "failed", version: "0.65.0", done: true, error: "checksum mismatch" })).toBe(
      "Update failed (0.65.0): checksum mismatch",
    )

    expect(resolveGrpcOperation("GET", "/v2/system/update/check?version=0.65.0&bundlesMode=profile", undefined, "/w")).toEqual({
      service: "Process", method: "CheckUpdate", streaming: false,
      request: { directory: "/w", version: "0.65.0", bundlesMode: "profile" },
    })
    expect(resolveGrpcOperation("POST", "/v2/system/update:apply", { version: "0.65.0", bundlesMode: "all", force: true }, "/w")).toEqual({
      service: "Process", method: "ApplyUpdate", streaming: false,
      request: { directory: "/w", version: "0.65.0", bundlesMode: "all", force: true },
    })
    expect(resolveGrpcOperation("POST", "/v2/system/update:rollback", { force: true }, "/w")).toEqual({
      service: "Process", method: "RollbackUpdate", streaming: false,
      request: { directory: "/w", force: true },
    })
  })

  test("/update check, apply, rollback, live UpdateProgress banner, and tuiWebBuildId reload propagation", async () => {
    const reloadTuiCalls: Array<{ reason?: string; server?: string }> = []
    app = await renderApp({
      preset: "statusline",
      reloadTui: (opts) => reloadTuiCalls.push(opts ?? {}),
      seed: {
        version: "0.64.0",
        generation: "1",
        instanceId: "inst-1",
        tuiBuildId: "tui-v1",
        tuiWebBuildId: "web-v1",
        sessions: [{
          id: "hysec_1", agent: "hya-main", workdir: "/workspace", projectId: "prj_work",
          kind: "SESSION_KIND_PROJECT", runtimeGeneration: "1", latestGeneration: "1",
        }],
        onRequest: (method, path) => {
          if (method === "GET" && path.startsWith("/v2/system/update/check")) {
            return jsonResponse({
              currentVersion: "0.64.0",
              targetVersion: "0.65.0",
              updateAvailable: true,
              onlineHandoff: true,
              bundlesUpdateNeeded: true,
              bundlesToUpdate: ["hya/basic-tui-components"],
              rollbackAvailable: true,
              previousVersion: "0.63.1",
              summary: "Hot-reloadable release",
            })
          }
          return undefined
        },
      },
      startup: { continue: false, session: "hysec_1" },
    })
    expect(app.store.state.tuiWebBuildId).toBe("web-v1")

    // /update defaults to check
    await app.submit("/update")
    await app.waitForText("Update available: hya 0.64.0 → 0.65.0")
    expect(app.frame()).toContain("Zero-downtime hot-reload: yes")
    expect(app.frame()).toContain("hya/basic-tui-components")
    expect(app.frame()).toContain("Rollback available: 0.63.1")

    // /update apply passes version, bundlesMode, and force
    await app.submit("/update apply --version 0.65.0 --bundles=all --force")
    await app.waitFor(
      () => app!.backend.calls.some((c) => c.path === "/v2/system/update:apply" && (c.body as { version?: string; bundlesMode?: string; force?: boolean })?.version === "0.65.0" && (c.body as { bundlesMode?: string })?.bundlesMode === "all" && (c.body as { force?: boolean })?.force === true),
      "apply update call",
    )

    // Live UpdateProgress frames render in the 1-row update banner
    app.backend.emitGlobal({
      updateProgress: { phase: "downloading", percent: 55, version: "0.65.0", detail: "hya-0.65.0.tar.xz" },
    })
    await app.waitForText("Updating hya (0.65.0) · downloading 55% · hya-0.65.0.tar.xz")

    // Terminal UpdateProgress clears the in-progress banner
    app.backend.emitGlobal({
      updateProgress: { phase: "done", percent: 100, version: "0.65.0", detail: "ready", done: true },
    })
    await app.waitForGone("Updating hya (0.65.0)")
    expect(app.store.state.updateProgress).toBeUndefined()

    // /update rollback calls POST /v2/system/update:rollback
    await app.submit("/update rollback")
    await app.waitFor(() => app!.backend.calls.some((c) => c.path === "/v2/system/update:rollback"), "rollback call")
    app.backend.emitGlobal({ updateProgress: { phase: "done", percent: 100, done: true } })
    await app.waitFor(() => app!.store.state.updateProgress === undefined, "rollback progress cleared")

    // ServerGenerationAvailable with changed tuiWebBuildId alone triggers reloadTui({ reason: "update" })
    app.backend.emitGlobal({
      serverGenerationAvailable: {
        instanceId: "inst-2",
        version: "0.65.0",
        url: "http://127.0.0.1:9999",
        tuiBuildId: "tui-v1",
        tuiWebBuildId: "web-v2",
        currentProcessDraining: true,
      },
    })
    await app.waitForText("hya 0.65.0 ready · /reload to switch")
    expect(app.store.state.pendingServerUpdate?.tuiWebBuildId).toBe("web-v2")
    await app.submit("/reload")
    expect(reloadTuiCalls).toEqual([{ reason: "update", server: "http://127.0.0.1:9999" }])
  })

  test("delayed POST /v2/system/update:apply and :rollback responses do not overwrite earlier SSE UpdateProgress frames", async () => {
    let applyDone!: () => void
    const applyGate = new Promise<void>((r) => (applyDone = r))
    let rollbackDone!: () => void
    const rollbackGate = new Promise<void>((r) => (rollbackDone = r))

    app = await renderApp({
      preset: "statusline",
      seed: {
        version: "0.64.0",
        generation: "1",
        instanceId: "inst-1",
        sessions: [{
          id: "hysec_1", agent: "hya-main", workdir: "/workspace", projectId: "prj_work",
          kind: "SESSION_KIND_PROJECT", runtimeGeneration: "1", latestGeneration: "1",
        }],
        onRequest: async (method, path, _body, backend) => {
          if (method === "POST" && path === "/v2/system/update:apply") {
            backend.emitGlobal({
              updateProgress: { phase: "error", done: true, error: "offline" },
            })
            await applyGate
            return jsonResponse({ started: true, targetVersion: "0.65.0", message: "Update started → hya 0.65.0" })
          }
          if (method === "POST" && path === "/v2/system/update:rollback") {
            backend.emitGlobal({
              updateProgress: { phase: "done", percent: 100, version: "0.63.1", detail: "rolled back", done: true },
            })
            await rollbackGate
            return jsonResponse({ started: true, targetVersion: "0.63.1", message: "Rollback started → hya 0.63.1" })
          }
          return undefined
        },
      },
      startup: { continue: false, session: "hysec_1" },
    })

    // Finding #4 PoC: terminal SSE error arrives before HTTP POST /v2/system/update:apply resolves.
    const applyPromise = app.submit("/update apply --version 0.65.0")
    await app.waitFor(() => app!.store.state.status === "Update failed: offline", "terminal SSE error applied before POST resolves")
    expect(app.store.state.updateProgress).toBeUndefined()
    applyDone()
    await applyPromise
    await Bun.sleep(40)
    expect(app.store.state.status).toBe("Update failed: offline")
    expect(app.store.state.updateProgress).toBeUndefined()
    expect(app.frame()).not.toContain("Updating hya (0.65.0) · starting")

    // Same ordering guarantee for /update rollback.
    const rollbackPromise = app.submit("/update rollback")
    await app.waitFor(() => app!.store.state.status === "Update complete (0.63.1) · rolled back", "terminal SSE rollback done applied before POST resolves")
    expect(app.store.state.updateProgress).toBeUndefined()
    rollbackDone()
    await rollbackPromise
    await Bun.sleep(40)
    expect(app.store.state.status).toBe("Update complete (0.63.1) · rolled back")
    expect(app.store.state.updateProgress).toBeUndefined()
    expect(app.frame()).not.toContain("rolling_back")
  })

  test("global SSE reconnect and resync reconcile stale updateProgress when terminal frame was missed", async () => {
    let inProgress = false
    app = await renderApp({
      preset: "statusline",
      seed: {
        version: "0.64.0",
        generation: "1",
        instanceId: "inst-1",
        sessions: [{
          id: "hysec_1", agent: "hya-main", workdir: "/workspace", projectId: "prj_work",
          kind: "SESSION_KIND_PROJECT", runtimeGeneration: "1", latestGeneration: "1",
        }],
        onRequest: (method, path) => {
          if (method === "GET" && path.startsWith("/v2/system/update/check")) {
            return jsonResponse({
              currentVersion: "0.64.0",
              targetVersion: "0.65.0",
              updateAvailable: true,
              onlineHandoff: true,
              bundlesUpdateNeeded: false,
              bundlesToUpdate: [],
              rollbackAvailable: false,
              inProgress,
            })
          }
          return undefined
        },
      },
      startup: { continue: false, session: "hysec_1" },
    })

    // 1. Start update and receive non-terminal downloading frame.
    await app.submit("/update apply --version 0.65.0")
    app.backend.emitGlobal({
      updateProgress: { phase: "downloading", percent: 55, version: "0.65.0", detail: "hya-0.65.0.tar.xz" },
    })
    await app.waitForText("Updating hya (0.65.0) · downloading 55% · hya-0.65.0.tar.xz")

    // 2. While update IS still in progress, reconnecting preserves the live banner.
    inProgress = true
    app.backend.closeAllStreams()
    await app.waitFor(() => (app!.backend as unknown as { globalStreams: Set<unknown> }).globalStreams.size > 0, "global SSE reconnected while inProgress")
    await Bun.sleep(40)
    expect(app.store.state.updateProgress?.phase).toBe("downloading")

    // 3. Finding #5 PoC: terminal done frame drops inside a stream disconnect gap; reconnect
    // reconciles against server state (inProgress=false) and clears the stale progress banner.
    inProgress = false
    app.backend.closeAllStreams()
    app.backend.emitGlobal({ updateProgress: { phase: "done", percent: 100, done: true } })
    expect((app.backend as unknown as { globalStreams: Set<unknown> }).globalStreams.size).toBe(0)
    await app.waitFor(() => (app!.backend as unknown as { globalStreams: Set<unknown> }).globalStreams.size > 0, "global SSE reconnected after completion")
    await app.waitFor(() => app!.store.state.updateProgress === undefined, "stale updateProgress cleared on reconnect")
    await app.waitForGone("Updating hya (0.65.0)")
  })

  test("transient 503 reconnect check preserves live progress with bounded retries, /update check restores inProgress, and delayed idle check cannot erase a new rollback", async () => {
    let inProgress = true
    let mode: "ok" | "error" | "delay" = "ok"
    let checkHit = false
    let errorHits = 0
    let releaseDelay!: () => void
    const delayGate = new Promise<void>((r) => (releaseDelay = r))

    app = await renderApp({
      preset: "statusline",
      seed: {
        version: "0.64.0",
        generation: "1",
        instanceId: "inst-1",
        sessions: [{
          id: "hysec_1", agent: "hya-main", workdir: "/workspace", projectId: "prj_work",
          kind: "SESSION_KIND_PROJECT", runtimeGeneration: "1", latestGeneration: "1",
        }],
        onRequest: async (method, path) => {
          if (method === "GET" && path.startsWith("/v2/system/update/check")) {
            if (mode === "error") {
              checkHit = true
              errorHits++
              return new Response("offline", { status: 503 })
            }
            if (mode === "delay") {
              checkHit = true
              await delayGate
              return jsonResponse({ currentVersion: "0.64.0", targetVersion: "0.65.0", inProgress: false })
            }
            return jsonResponse({
              currentVersion: "0.64.0",
              targetVersion: "0.65.0",
              updateAvailable: true,
              onlineHandoff: true,
              bundlesUpdateNeeded: false,
              bundlesToUpdate: [],
              rollbackAvailable: true,
              inProgress,
            })
          }
          return undefined
        },
      },
      startup: { continue: false, session: "hysec_1" },
    })

    // 1. Round 2 Finding #6 & Round 3 Finding #4: persistent 503 on reconnect check does NOT drop
    // live progress and caps retries at 3 attempts per reconnect episode.
    await app.submit("/update apply --version 0.65.0")
    app.backend.emitGlobal({
      updateProgress: { phase: "downloading", percent: 55, version: "0.65.0", detail: "hya-0.65.0.tar.xz" },
    })
    await app.waitForText("Updating hya (0.65.0) · downloading 55% · hya-0.65.0.tar.xz")

    mode = "error"
    checkHit = false
    errorHits = 0
    app.backend.closeAllStreams()
    await app.waitFor(() => errorHits === 3, "bounded 3 reconnect check attempts", 8_000)
    await Bun.sleep(2_300)
    expect(errorHits).toBe(3)
    expect(app.store.state.updateProgress?.phase).toBe("downloading")
    expect(app.store.state.updateProgress?.percent).toBe(55)

    // And if updateProgress was absent, `/update check` with inProgress:true restores a live banner.
    app.store.set("updateProgress", undefined)
    mode = "ok"
    inProgress = true
    await app.submit("/update check")
    await app.waitForText("Update in progress (0.64.0 → 0.65.0)")
    expect(app.store.state.updateProgress?.phase).toBe("in_progress")

    // 2. Round 2 Finding #5: a delayed reconnect check returning inProgress:false must NOT
    // erase a newly acknowledged `/update rollback` (because rollback bumped updateProgressSeq).
    app.backend.emitGlobal({ updateProgress: { phase: "downloading", percent: 70, version: "0.65.0" } })
    await app.waitFor(() => app!.store.state.updateProgress?.percent === 70, "70% frame applied")

    mode = "delay"
    checkHit = false
    inProgress = false
    app.backend.closeAllStreams()
    app.backend.emitGlobal({ updateProgress: { phase: "done", percent: 100, done: true } })
    await app.waitFor(() => checkHit, "delayed reconnect check started")

    const seqBefore = app.store.state.updateProgressSeq
    await app.submit("/update rollback")
    await app.waitFor(() => app!.store.state.updateProgress?.phase === "rolling_back", "rollback started")
    expect(app.store.state.updateProgressSeq).toBeGreaterThan(seqBefore)

    releaseDelay()
    await Bun.sleep(50)
    expect(app.store.state.updateProgress?.phase).toBe("rolling_back")
  }, 15_000)
})
