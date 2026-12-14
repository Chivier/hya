// `/connect-remote` and `/disconnect-remote` over real `hya relay proxy`,
// `hya server run --relay`, and `hya bridge`: concealed paste, turns, remote
// `@path` image attachments, offline 503 reporting, and clean disconnect.
import { execFileSync, spawn, type ChildProcess } from "node:child_process"
import { mkdir, mkdtemp, realpath, rm, writeFile } from "node:fs/promises"
import { tmpdir } from "node:os"
import { join } from "node:path"
import { fileURLToPath } from "node:url"
import type { Tui } from "./harness"
import { basicTuiComponents, installBundleFixture, workspaceFilesFixture } from "./backend"
import { api, expect, expectStatus, hyaBin, launchTest, pollIntervals, selfLaunch, statusSessionId } from "./hya"

type Remote = { url: string; link: string; relay: string; root: string; stopServe: () => Promise<void> }

function spawnUntil(args: string[], pattern: RegExp, env: Record<string, string>, children: ChildProcess[]): Promise<RegExpExecArray> {
  const { HYA_MODEL: _model, ...inherited } = process.env
  const child = spawn(hyaBin, args, { env: { ...inherited, ...env }, stdio: ["ignore", "pipe", "pipe"] })
  children.push(child)
  return new Promise((resolve, reject) => {
    let output = ""
    const onData = (chunk: Buffer) => { output += chunk.toString(); const m = pattern.exec(output); if (m) resolve(m) }
    child.stdout!.on("data", onData); child.stderr!.on("data", onData)
    child.once("error", reject)
    child.once("exit", (code) => reject(new Error(`hya ${args[0]} exited (${code})`)))
  })
}

const test = launchTest.extend<{ remote: Remote }>({
  remote: async ({}, use) => {
    const root = await mkdtemp(join(tmpdir(), "hya-tui-remote-"))
    const env: Record<string, string> = {}
    for (const name of ["home", "config", "data", "state", "cache", "work"]) await mkdir((env[name] = join(root, name)), { recursive: true })
    const remoteCfgDir = join(env.config!, "hya")
    const realWork = await realpath(env.work!)
    await mkdir(remoteCfgDir, { recursive: true })
    await writeFile(join(remoteCfgDir, "permissions.toml"), `schema_version = 1\n\n[projects.${JSON.stringify(realWork)}]\ntrust = "all"\n`)
    const isolated = {
      HOME: env.home!, XDG_CONFIG_HOME: env.config!, XDG_DATA_HOME: env.data!, XDG_STATE_HOME: env.state!, XDG_CACHE_HOME: env.cache!,
      HYA_DISABLE_LOCAL_DISCOVERY: "1", HYA_DISABLE_MODELS_FETCH: "1",
    }
    const children: ChildProcess[] = []
    try {
      await installBundleFixture(root, "basic-tui-components", basicTuiComponents(), isolated)
      await installBundleFixture(root, "workspace-files", workspaceFilesFixture, isolated)
      const proxy = await spawnUntil(["relay", "proxy", "--bind", "127.0.0.1:0"], /hya proxy listening on (http:\/\/\S+)/, isolated, children)
      const relay = proxy[1]!
      const served = await spawnUntil(["server", "run", "--bind", "127.0.0.1:0", "--db", join(root, "remote.db"), "--relay", relay, "--relay-ephemeral"], /hya relay link: (\S+)/, isolated, children)
      const serve = children[children.length - 1]!
      const stopServe = async (): Promise<void> => {
        if (serve.exitCode !== null) return
        const exited = new Promise((r) => serve.once("exit", r))
        serve.kill("SIGTERM"); await exited
      }
      const url = /hya server listening on (\S+)/.exec(served.input)?.[1]
      if (!url) throw new Error("remote backend did not announce its listener")
      await use({ url, link: served[1]!, relay: relay.replace(/^http:\/\//, ""), root: env.work!, stopServe })
    } finally {
      for (const child of children.reverse()) {
        if (child.exitCode !== null) continue
        const exited = new Promise((r) => child.once("exit", r))
        child.kill("SIGTERM")
        const timer = setTimeout(() => child.kill("SIGKILL"), 3_000)
        await exited; clearTimeout(timer)
      }
      await rm(root, { recursive: true, force: true })
    }
  },
})

async function prompt(term: Tui, text: string): Promise<void> { await term.type(text); await term.waitForText(text); await term.press("Enter") }
const secretOf = (link: string): string => link.slice(link.indexOf("#") + 1)

test("/connect-remote connects through proxy + bridge without leaking secrets, resolves remote @path images, reports offline 503, and disconnects cleanly", async ({ tui, workspace, remote }) => {
  test.setTimeout(60_000)
  const signature = Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a])
  await mkdir(join(remote.root, "shots"), { recursive: true })
  await writeFile(join(remote.root, "shots", "remote-ui.png"), Buffer.concat([signature, Buffer.alloc(3 * 1024, 1)]))
  await writeFile(join(workspace.dir, "local-only.png"), Buffer.concat([signature, Buffer.alloc(64, 1)]))

  const term = await tui(...selfLaunch(workspace))
  await term.waitForText("Message, !shell, or @file · / commands", 30_000)
  await statusSessionId(term)

  await prompt(term, "/connect-remote")
  await term.waitForText("Relay link")
  await term.paste(remote.link)
  await term.waitForText(`${"•".repeat(32)}…  ${remote.link.length} characters`)
  expect(await term.find(secretOf(remote.link))).toBeNull()
  await term.press("Enter")
  // An enable saved for the local backend does not carry over: a remote backend's extension stays blocked until enabled while connected to it.
  await term.waitForText("blocked: from a remote backend", 30_000)
  await prompt(term, "/extensions enable hya/basic-tui-components")
  await prompt(term, "/project")
  await term.waitForText("No projects yet · n creates one", 30_000)
  expect(await term.find(secretOf(remote.link))).toBeNull()

  await term.press("n"); await term.waitForText("New project name")
  await term.type("remote-project"); await term.press("Enter")
  await term.waitForText("Root 1 (primary)")
  await term.type(remote.root); await term.press("Enter")
  await term.waitForText("Root 2 (Enter empty to finish)"); await term.press("Enter")
  await term.waitForText(/Created remote-project/); await term.press("Enter")
  await expect.poll(() => term.find("Created remote-project"), { intervals: pollIntervals }).toBeNull()

  // project.switch closes the overlay before its new session opens and resets the view.
  await statusSessionId(term)
  await expectStatus(term, "Server", new RegExp(`^remote: ${remote.relay.replaceAll(".", "\\.")}/`))
  await prompt(term, "hello over the relay")
  await term.waitForText("No live provider is available", 20_000)

  const session = await statusSessionId(term)
  const readMessages = async () => (await api<{ messages: unknown[] }>({ url: remote.url, dir: remote.root }, "GET", `/v2/sessions/${session}/messages`)).messages
  await term.type("@shots/remote-ui.png what is this")
  await term.waitForText("[image] remote-ui.png · 3 KB", 10_000)
  await term.press("Enter")
  await term.waitForText(/attachment . remote-ui\.png/, 20_000)

  await term.type("@local-only.png ")
  await term.waitForText("[image] local-only.png · file not found", 10_000)
  await term.press("Enter"); await term.press("Control+c")
  await prompt(term, "after refused")
  await expect.poll(async () => JSON.stringify(await readMessages()), { intervals: pollIntervals }).toContain("after refused")
  expect(JSON.stringify(await readMessages())).not.toContain("local-only.png")

  await remote.stopServe()
  await prompt(term, "/project")
  await term.waitForText("Refresh failed: unavailable: remote backend is offline", 20_000)
  await term.press("Escape")
  await expect.poll(() => term.find("Refresh failed: unavailable: remote backend is offline"), { intervals: pollIntervals }).toBeNull()

  await prompt(term, "/disconnect-remote")
  await expectStatus(term, "Server", /^http:\/\/127\.0\.0\.1:\d+$/)
  await statusSessionId(term)
  expect(await term.find("remote-project")).toBeNull()
  expect(await term.find(secretOf(remote.link))).toBeNull()
})

test("paired visitor attaches, follows a turn and continues in a private fork", async ({ tui, workspace, remote }) => {
  test.setTimeout(60_000)
  const host = { url: remote.url, dir: remote.root }
  await api(host, "PUT", "/v2/remote/settings", { enabled: true, relayProvider: "server", endpoint: `http://${remote.relay}` })
  const project = await api<{ id: string }>(host, "POST", "/v2/projects", { name: "Team", roots: [remote.root] })
  const create = (title: string) => api<{ session: { id: string } }>(host, "POST", "/v2/sessions", { title, projectId: project.id })
  const { session } = await create("Shared thread")
  await create("Private sibling")
  const { offer } = await api<{ offer: string }>(host, "POST", "/v2/remote/pairings", { role: "REMOTE_ROLE_VISITOR", scope: { sessionId: session.id } })
  execFileSync(hyaBin, ["remote", "join", "-", "--name", "workstation", "--json"], {
    cwd: workspace.dir, env: { ...process.env, ...workspace.env }, input: offer + "\n", stdio: "pipe", timeout: 20_000,
  })
  const term = await tui([hyaBin, "remote", "attach", "workstation", "--web-port", "0"], {
    cwd: workspace.dir,
    env: {
      ...workspace.env,
      HYA_TUI_DIR: fileURLToPath(new URL("../../hya-tui", import.meta.url)),
      HYA_TUI_WEB_DIR: fileURLToPath(new URL("..", import.meta.url)),
    },
  })
  await term.waitForText("Message, !shell, or @file · / commands", 30_000)
  await prompt(term, "Visitor message")
  await term.waitForText("No live provider is available", 15_000)
  expect(await term.find("extension catalog unavailable")).toBeNull()
  expect(await term.find("Private sibling")).toBeNull()
  await prompt(term, "/fork")
  await term.waitForText("Fork at the latest message")
  await term.press("Enter")
  await term.waitForText("Forked at the latest message", 10_000)
  await prompt(term, "Only in the new fork")
  const { sessions } = await api<{ sessions: { id: string; title: string }[] }>(host, "GET", "/v2/sessions")
  const fork = sessions.find((s) => s.title === "Shared thread (fork)")
  expect(fork).toBeDefined()
  const messages = async (id: string) => JSON.stringify(await api(host, "GET", `/v2/sessions/${id}/messages`))
  await expect.poll(() => messages(fork!.id), { intervals: pollIntervals }).toContain("Only in the new fork")
  expect(await messages(session.id)).toContain("Visitor message")
  expect(await messages(session.id)).not.toContain("Only in the new fork")
})

test("/connect-remote pairs a visitor with confirmation and reopens the saved target", async ({ tui, workspace, remote }) => {
  test.setTimeout(75_000)
  const host = { url: remote.url, dir: remote.root }
  await api(host, "PUT", "/v2/remote/settings", { enabled: true, relayProvider: "server", endpoint: `http://${remote.relay}` })
  const project = await api<{ id: string }>(host, "POST", "/v2/projects", { name: "Team", roots: [remote.root] })
  const create = (title: string) => api<{ session: { id: string } }>(host, "POST", "/v2/sessions", { title, projectId: project.id })
  const { session } = await create("Shared thread")
  await create("Private sibling")
  const { id, offer } = await api<{ id: string; offer: string }>(host, "POST", "/v2/remote/pairings", {
    role: "REMOTE_ROLE_VISITOR", scope: { sessionId: session.id }, requireConfirmation: true,
  })
  const term = await tui(...selfLaunch(workspace))
  await term.waitForText("Message, !shell, or @file · / commands", 30_000)
  const local = await statusSessionId(term)
  await prompt(term, "/connect-remote --name shared")
  await term.waitForText("Relay link")
  await term.paste(offer)
  await term.waitForText(`${"•".repeat(32)}…  ${offer.length} characters`)
  expect(await term.find(secretOf(offer))).toBeNull()
  await term.press("Enter")
  const url = `/v2/remote/pairings/${id}`
  const pairing = () => api<{ state: string; requestId: string; confirmationCode: string }>(host, "GET", url)
  await expect.poll(async () => (await pairing()).state, { intervals: pollIntervals, timeout: 15_000 }).toBe("pending")
  const initial = await pairing()
  await term.waitForText(`Pairing code: ${initial.confirmationCode}`)
  await prompt(term, "/disconnect-remote")
  await term.waitForText("Remote connection cancelled")
  await expect.poll(async () => (await pairing()).state, { intervals: pollIntervals, timeout: 15_000 }).toBe("issued")
  expect(await statusSessionId(term)).toBe(local)
  await prompt(term, "/connect-remote --name shared")
  await term.waitForText("Relay link")
  await term.paste(offer)
  await term.waitForText(`${"•".repeat(32)}…  ${offer.length} characters`)
  await term.press("Enter")
  await expect.poll(async () => (await pairing()).state, { intervals: pollIntervals, timeout: 15_000 }).toBe("pending")
  const { confirmationCode, requestId } = await pairing()
  expect(requestId).not.toBe(initial.requestId)
  expect(confirmationCode).toMatch(/^\d{6}$/)
  await term.waitForText(`Pairing code: ${confirmationCode}`)
  // The old backend is still usable until approval. Its picker must not follow
  // us to the new grant, even if opened while the handshake is in progress.
  await prompt(term, "/sessions")
  await term.waitForText("Sessions · archived included")
  await api(host, "POST", `${url}/approve`, { requestId })
  await term.waitForText("Connected to @shared", 15_000)
  expect(await term.find("Sessions · archived included")).toBeNull()
  await prompt(term, "/sessions")
  await term.waitForText("Sessions · archived included")
  await term.waitForText("Shared thread")
  expect(await term.find("Private sibling")).toBeNull()
  await term.press("Escape")
  await expect.poll(() => term.find("Sessions · archived included"), { intervals: pollIntervals }).toBeNull()
  expect(await term.find("Pairing code:")).toBeNull()
  expect(await term.find("Private sibling")).toBeNull()
  await prompt(term, "!printf restricted")
  await term.waitForText("Bash access denied", 10_000)
  await prompt(term, "From an already running TUI")
  const messages = async () => JSON.stringify(await api(host, "GET", `/v2/sessions/${session.id}/messages`))
  await expect.poll(messages, { intervals: pollIntervals }).toContain("From an already running TUI")
  await prompt(term, "/disconnect-remote")
  await term.waitForText("Back on the local backend", 15_000)
  expect(await term.find("Connecting to the relay")).toBeNull()
  expect(await term.find("From an already running TUI")).toBeNull()
  expect(await statusSessionId(term)).not.toBe(session.id)
  await prompt(term, "/connect-remote @shared")
  await term.waitForText("From an already running TUI", 15_000)
  await term.waitForText("Connected to @shared")
  expect(await term.find("Private sibling")).toBeNull()
  expect(await term.find(secretOf(offer))).toBeNull()
  await prompt(term, "Reconnected without a new invitation")
  await expect.poll(messages, { intervals: pollIntervals }).toContain("Reconnected without a new invitation")
})
