// Bare `hya` (docs/cli.md "Bare `hya`", ADR-0020, ADR-0023): daemon reuse, WebUI
// on `--web-port`, `hya attach`, busy-port fallback, and missing asset/Bun errors.
import { execFileSync } from "node:child_process"
import { mkdir, readFile } from "node:fs/promises"
import { createServer, type Server } from "node:net"
import { join, resolve } from "node:path"
import { fileURLToPath } from "node:url"
import { Tui, terminalDriver } from "./harness"
import { createSession, daemon, daemonStatus, expect, expectStatus, hyaBin, launchTest as test, pollIntervals, tuiInstances, type Workspace } from "./hya"

const repoRoot = fileURLToPath(new URL("../../..", import.meta.url))
// The binary finds the packages through its compile-time checkout path. CI restores a
// prebuilt binary that another runner compiled in another directory, so always name them.
const checkoutPackageEnv: Record<string, string> = { HYA_TUI_DIR: resolve(repoRoot, "packages/hya-tui"), HYA_TUI_WEB_DIR: resolve(repoRoot, "packages/hya-tui-web") }

async function prompt(term: Tui, text: string): Promise<void> {
  await term.type(text); await term.waitForText(text); await term.press("Enter")
}

function listen(): Promise<{ server: Server; port: number }> {
  return new Promise((res, rej) => {
    const server = createServer()
    server.once("error", rej)
    server.listen(0, "127.0.0.1", () => {
      const addr = server.address()
      if (typeof addr === "object" && addr) res({ server, port: addr.port })
    })
  })
}

async function freePort(): Promise<number> {
  const { server, port } = await listen()
  await new Promise((r) => server.close(r))
  return port
}

function bareHya(workspace: Workspace, port: number, env: Record<string, string> = {}): [string[], { cwd: string; env: Record<string, string> }] {
  const { HYA_TUI_DIR: _tui, HYA_TUI_WEB_DIR: _web, ...inherited } = { ...workspace.env, ...env }
  return [[hyaBin, "--web-port", String(port)], { cwd: workspace.dir, env: { ...inherited, ...checkoutPackageEnv, ...env } }]
}

async function backendUrl(term: Tui): Promise<string> {
  await prompt(term, "/status")
  await term.waitForText(/Server\s+http:\/\/127\.0\.0\.1:\d+/)
  return /Server\s+(http:\/\/127\.0\.0\.1:\d+)/.exec(await term.text())![1]!
}

async function reachable(url: string): Promise<boolean> {
  try { await fetch(url, { signal: AbortSignal.timeout(2_000) }); return true } catch { return false }
}

function pids(needle: string, except?: string): number[] {
  return execFileSync("ps", ["-axo", "pid=,command="], { maxBuffer: 64 * 1024 * 1024 }).toString().split("\n")
    .filter((line) => line.includes(needle) && !(except && line.includes(except)))
    .map((line) => Number(line.trim().split(/\s+/)[0]))
}

const browserOnly = terminalDriver === "pty" ? test.skip : test

test("guided login edits the custom endpoint with arrow keys", async ({ tui, workspace }) => {
  const term = await tui([hyaBin, "--bare", "--pure", "auth", "login"], { cwd: workspace.dir, env: workspace.env })
  await term.waitForText("Custom API")
  await prompt(term, "Custom API")
  await term.waitForText("Protocol:")
  await prompt(term, "openai")
  await term.waitForText("Base URL")
  await term.type("https://example.org/1")
  await term.press("ArrowLeft")
  await term.type("v")
  await term.waitForText("https://example.org/v1")
  await term.press("Enter")
  await term.waitForText("API key (masked)")
  await term.type("test-key")
  await term.press("Enter")
  await expect.poll(() => term.exitStatus(), { intervals: pollIntervals }).toBe(0)
  const models = await readFile(join(workspace.env.XDG_CONFIG_HOME!, "hya", "models.toml"), "utf8")
  expect(models).toContain('base_url = "https://example.org/v1"')
})

test.describe("bare hya", () => {
  test("handles attach to existing/unreachable servers, busy --web-port fallback, and missing TUI assets or Bun errors", async ({ tui, workspace }, testInfo) => {
    test.setTimeout(60_000)
    const started = await daemon(workspace, ["start", "--json"])
    expect(started.code).toBe(0)
    const { url, pid } = JSON.parse(started.stdout.trim()) as { url: string; pid: number }
    const { HYA_TUI_DIR: _tui, HYA_TUI_WEB_DIR: _web, ...baseEnv } = workspace.env
    const env = { ...baseEnv, ...checkoutPackageEnv }

    const attached = await tui([hyaBin, "attach", url, "--web-port", String(await freePort())], { cwd: workspace.dir, env })
    await attached.waitForText("Message, !shell, or @file · / commands", 60_000)
    await expectStatus(attached, "Server", url)
    await expectStatus(attached, "Backend", new RegExp(`daemon · pid ${pid} · via --backend/--server`))
    await attached.attach(testInfo, "explicit-status")
    await prompt(attached, "/exit")
    expect(await attached.waitForExit(20_000)).toBe(0)
    expect(await reachable(url)).toBe(true)

    const dead = `http://127.0.0.1:${await freePort()}`
    const refused = await tui([hyaBin, "attach", dead, "--web-port", String(await freePort())], { cwd: workspace.dir, env })
    await refused.waitForText(`no hya server answers at ${dead}`)
    expect(await refused.waitForExit()).toBe(1)

    const { server, port } = await listen()
    try {
      const term = await tui(...bareHya(workspace, port))
      await term.waitForText("Message, !shell, or @file · / commands", 60_000)
      await expectStatus(term, "WebUI", new RegExp(`unavailable: port ${port} is in use`))
      await prompt(term, "still works")
      await term.waitForText("No live provider is available", 20_000)
      await expectStatus(term, "WebUI", new RegExp(`unavailable: port ${port} is in use`))
      await prompt(term, "/exit")
      expect(await term.waitForExit(20_000)).toBe(0)
    } finally { server.close() }

    const empty = join(workspace.root, "empty")
    await mkdir(empty, { recursive: true })
    const assets = await tui(...bareHya(workspace, await freePort(), { HYA_TUI_DIR: empty }))
    await assets.waitForText(`HYA_TUI_DIR=${empty} has no src/main.ts`)
    expect(await assets.waitForExit()).toBe(1)

    const bun = await tui(...bareHya(workspace, await freePort(), { BUN: join(empty, "bun") }))
    await bun.waitForText(`Bun not found at ${join(empty, "bun")}`)
    expect(await bun.waitForExit()).toBe(1)
  })

  browserOnly("starts the terminal TUI and a WebUI on --port that share one backend and each other's sessions", { tag: "@browser-only" }, async ({ tui, workspace, page }, testInfo) => {
    const port = await freePort()
    const term = await tui(...bareHya(workspace, port))
    await term.waitForText("Message, !shell, or @file · / commands", 60_000)
    await prompt(term, "/status")
    await term.waitForText(`WebUI       http://127.0.0.1:${port}`)
    await prompt(term, "hello from the terminal")
    await term.waitForText("No live provider is available", 20_000)
    const backend = await backendUrl(term)
    let terminalSession = ""
    await expect.poll(async () => {
      const body = await (await fetch(`${backend}/v2/sessions`)).json() as { sessions?: { id: string; title?: string }[] }
      terminalSession = body.sessions?.find((row) => row.title === "hello from the terminal")?.id ?? ""
      return terminalSession
    }, { timeout: 30_000, intervals: pollIntervals }).not.toBe("")

    const webPage = await page.context().newPage()
    await webPage.goto(`http://127.0.0.1:${port}/`)
    await expect.poll(() => webPage.evaluate(() => window.hyaTerm?.connected ?? false), { intervals: pollIntervals }).toBe(true)
    const web = new Tui(webPage, `http://127.0.0.1:${port}/`)
    await web.waitForText("Message, !shell, or @file · / commands", 30_000)
    await prompt(web, `/resume ${terminalSession}`)
    await web.waitForText("hello from the terminal", 30_000)
    await prompt(web, "/status")
    await web.waitForText(backend.replace(/\/$/, ""))
    await prompt(web, "/sessions")
    await web.waitForText("New session")
    await web.waitForText("hello from the terminal")
    await web.attach(testInfo, "webui")
    await web.press("Escape")
    await expect.poll(async () => (await web.text()).includes("Esc closes"), { intervals: pollIntervals }).toBe(false)

    await createSession(web, { previousId: terminalSession })
    await prompt(web, "hello from the web tab")
    await web.waitForText("No live provider is available", 20_000)
    await prompt(web, "/status")
    await web.waitForText(/Session\s+hello from the web tab/, 20_000)
    await prompt(term, "/sessions")
    await term.waitForText("Esc closes")
    await term.waitForText("hello from the web tab")
    await term.attach(testInfo, "terminal-sessions")
    await term.press("Escape")
    await expect.poll(async () => (await term.text()).includes("Esc closes"), { intervals: pollIntervals }).toBe(false)

    await term.resize(690, 640)
    await prompt(term, "/status")
    await term.waitForText(`WebUI       http://127.0.0.1:${port}`)
    await term.attach(testInfo, "terminal-narrow")
  })

  browserOnly("/exit stops the WebUI host and its tabs' TUIs, leaves the daemon running, and exits 0", { tag: "@browser-only" }, async ({ tui, workspace, page }) => {
    const port = await freePort()
    const term = await tui(...bareHya(workspace, port))
    await term.waitForText("Message, !shell, or @file · / commands", 60_000)
    const backend = await backendUrl(term)
    const webPage = await page.context().newPage()
    await webPage.goto(`http://127.0.0.1:${port}/`)
    const web = new Tui(webPage, `http://127.0.0.1:${port}/`)
    await web.waitForText("Message, !shell, or @file · / commands", 30_000)

    const host = pids(`--port ${port} --cwd`)
    const tuis = pids(`--server ${backend}`, "--cwd")
    expect(host.length).toBe(1)
    expect(tuiInstances(tuis).length).toBe(2)
    expect(await reachable(backend)).toBe(true)

    await prompt(term, "/exit")
    expect(await term.waitForExit(20_000)).toBe(0)
    await expect.poll(() => pids(`--port ${port} --cwd`).length, { timeout: 15_000, intervals: pollIntervals }).toBe(0)
    await expect.poll(() => pids(`--server ${backend}`).length, { timeout: 15_000, intervals: pollIntervals }).toBe(0)
    expect([...host, ...tuis].filter((pid) => { try { process.kill(pid, 0); return true } catch { return false } })).toEqual([])
    await expect.poll(() => reachable(`http://127.0.0.1:${port}/`), { timeout: 15_000, intervals: pollIntervals }).toBe(false)
    await web.waitForText("process exited")
    expect(await reachable(backend)).toBe(true)
    expect((await daemonStatus(workspace))?.url).toBe(backend)
    const log = await readFile(join(workspace.env.XDG_STATE_HOME!, "hya", "hya.log"), "utf8")
    expect(log).toMatch(new RegExp(`hya: started the backend daemon pid \\d+ at ${backend}`))
    expect(log).toContain(`[webui] hya-tui-web listening on http://127.0.0.1:${port}/`)
    expect(log).toContain("hya: frontends stopped (Ok(0))")
    const daemonLog = await readFile(join(workspace.env.XDG_STATE_HOME!, "hya", "sessions.db.server.log"), "utf8")
    expect(daemonLog).toContain(`hya server listening on ${backend}`)
  })

  for (const [signal, code] of [["SIGTERM", 143], ["SIGHUP", 129]] as const) {
    browserOnly(`${signal} to hya stops the TUI, the WebUI host, and its tabs' TUIs; the daemon keeps running`, { tag: "@browser-only" }, async ({ tui, workspace, page }) => {
      const port = await freePort()
      const term = await tui(...bareHya(workspace, port))
      await term.waitForText("Message, !shell, or @file · / commands", 60_000)
      const backend = await backendUrl(term)
      const webPage = await page.context().newPage()
      await webPage.goto(`http://127.0.0.1:${port}/`)
      await new Tui(webPage, `http://127.0.0.1:${port}/`).waitForText("Message, !shell, or @file · / commands", 30_000)
      const hya = pids(`${hyaBin} --port ${port}`, "--cwd")
      const tuis = pids(`--server ${backend}`, "--cwd")
      const children = [...pids(`--port ${port} --cwd`), ...tuis]
      expect(hya.length).toBe(1)
      expect(pids(`--port ${port} --cwd`).length + tuiInstances(tuis).length).toBe(3)
      if (signal === "SIGTERM") {
        process.kill(hya[0]!, signal)
        expect(await term.waitForExit(20_000)).toBe(code)
      } else {
        await page.goto("about:blank")
      }
      const alive = () => [...hya, ...children].filter((pid) => { try { process.kill(pid, 0); return true } catch { return false } })
      await expect.poll(alive, { timeout: 20_000, intervals: pollIntervals }).toEqual([])
      await expect.poll(() => reachable(`http://127.0.0.1:${port}/`), { timeout: 15_000, intervals: pollIntervals }).toBe(false)
      expect(await reachable(backend)).toBe(true)
    })
  }

  browserOnly("after `hya server stop` the terminal TUI and the WebUI tab stay stopped; /reconnect in one starts the next, the other attaches", { tag: "@browser-only" }, async ({ tui, workspace, page }, testInfo) => {
    const port = await freePort()
    const term = await tui(...bareHya(workspace, port))
    await term.waitForText("Message, !shell, or @file · / commands", 60_000)
    const before = (await daemonStatus(workspace))!.pid
    const webPage = await page.context().newPage()
    await webPage.goto(`http://127.0.0.1:${port}/`)
    const web = new Tui(webPage, `http://127.0.0.1:${port}/`)
    await web.waitForText("Message, !shell, or @file · / commands", 30_000)

    expect((await daemon(workspace, ["stop"])).code).toBe(0)
    await expect.poll(() => daemonStatus(workspace), { timeout: 30_000, intervals: pollIntervals }).toBeUndefined()
    await web.attach(testInfo, "web-stopped")

    await prompt(term, "/reconnect")
    let after = before
    await expect.poll(async () => { after = (await daemonStatus(workspace))?.pid ?? before; return after }, { timeout: 30_000, intervals: pollIntervals }).not.toBe(before)
    expect(after).not.toBe(before)
    await prompt(web, "/status")
    await web.waitForText(new RegExp(`Backend\\s+daemon · pid ${after}`), 30_000)
    await prompt(term, "still works after the move")
    await term.waitForText("No live provider is available", 20_000)
    await term.attach(testInfo, "terminal-after")

    const late = await page.context().newPage()
    await late.goto(`http://127.0.0.1:${port}/`)
    const lateTui = new Tui(late, `http://127.0.0.1:${port}/`)
    await lateTui.waitForText("Message, !shell, or @file · / commands", 30_000)
    await prompt(lateTui, "/status")
    await lateTui.waitForText(new RegExp(`Backend\\s+daemon · pid ${after}`))
  })
})
