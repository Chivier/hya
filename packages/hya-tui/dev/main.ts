import { randomUUID } from "node:crypto"
import { existsSync, mkdtempSync, rmSync, watch, type FSWatcher } from "node:fs"
import { tmpdir } from "node:os"
import { join, resolve } from "node:path"
import { reloadFileEnv, supervisorEnv } from "../src/reload"
import { discoverTuiBundles, FakeBackend, tuiCatalogEntry, type FakeBackendSeed } from "../test/support/mockBackend"

const root = resolve(import.meta.dir, ".."), defaultBundles = resolve(root, "../../bundle")
const sessionStreamRe = /^\/v2\/sessions\/([^/]+)\/events\/stream$/

export function withSession(args: readonly string[], session: string | undefined): string[] {
  const out: string[] = []
  for (let i = 0; i < args.length; i++) {
    if (args[i] === "--session") { i++; continue }
    if (args[i] === "--continue" || args[i] === "--resume") {
      if (args[i] === "--resume" && args[i + 1] && !args[i + 1]!.startsWith("--")) i++
      continue
    }
    out.push(args[i]!)
  }
  return session ? [...out, "--session", session] : out
}

export function createDevHandler(backend: Pick<FakeBackend, "fetcher">): (req: Request) => Promise<Response> {
  let activeSession: string | undefined
  return async (req: Request): Promise<Response> => {
    const url = new URL(req.url), path = url.pathname
    if (req.method === "GET" && path === "/__dev/session") return Response.json({ session: activeSession })
    const body = req.method === "GET" || req.method === "HEAD" ? undefined : await req.text()
    const res = await backend.fetcher(req.url, { method: req.method, headers: req.headers, body, signal: req.signal })
    if (res.ok) {
      // The foreground session's stream requests includeDescendants=true; child transcript panes do not.
      const streamMatch = sessionStreamRe.exec(path)
      if (streamMatch && url.searchParams.get("includeDescendants") === "true") activeSession = decodeURIComponent(streamMatch[1]!)
      else if (req.method === "POST" && path === "/v2/tui-hydrate") {
        try { const h = (await res.clone().json()) as { initialSession?: { id?: string } }; if (h.initialSession?.id) activeSession = h.initialSession.id } catch {}
      } else if (req.method === "DELETE") {
        const delMatch = /^\/v2\/sessions\/([^/]+)$/.exec(path)
        if (delMatch && activeSession === decodeURIComponent(delMatch[1]!)) activeSession = undefined
      }
    }
    return res
  }
}

if (import.meta.main) {
  if (process.argv[2] === "--supervise") {
    const args = process.argv.slice(3), entry = join(root, "src/main.ts")
    const serverIdx = args.indexOf("--server"), serverUrl = serverIdx >= 0 ? args[serverIdx + 1] : undefined
    const env = { ...process.env, HYA_TUI_SOURCE: "1", [reloadFileEnv]: join(tmpdir(), `hya-tui-dev-${process.pid}-${randomUUID()}.json`), [supervisorEnv]: String(process.pid) }
    let child: Bun.Subprocess | undefined, stopping = false, restarting = false, timer: Timer | undefined, chain: Promise<void> = Promise.resolve()
    const watchers: FSWatcher[] = []
    const closeWatchers = () => { if (timer) clearTimeout(timer); for (const w of watchers) try { w.close() } catch {} }
    const openSession = async (): Promise<string | undefined> => {
      if (!serverUrl) return undefined
      try { const res = await fetch(`${serverUrl}/__dev/session`); if (res.ok) return ((await res.json()) as { session?: string }).session } catch {}
      return undefined
    }
    const startChild = (session?: string) => {
      const proc = Bun.spawn([process.execPath, entry, ...withSession(args, session)], { env, stdin: "inherit", stdout: "inherit", stderr: "inherit" })
      child = proc
      void proc.exited.then((code) => {
        if (child !== proc || restarting) return
        if (stopping || code === 0) { closeWatchers(); process.exit(code) }
        process.stdout.write(`\r\nhya-tui-dev: TUI exited with code ${code}; waiting for next source change (Ctrl+C quits).\r\n`)
      })
    }
    const restartChild = () => {
      chain = chain.then(async () => {
        if (stopping) return
        restarting = true
        const session = await openSession()
        const prev = child
        if (prev && prev.exitCode === null && prev.signalCode === null) { prev.kill("SIGTERM"); await prev.exited }
        if (!stopping) { process.stdout.write("\x1b[2J\x1b[H"); startChild(session) }
        restarting = false
      })
    }
    for (const dir of [join(root, "src"), resolve(root, "../hya-tui-sdk/src")]) {
      if (existsSync(dir)) watchers.push(watch(dir, { recursive: true }, () => { if (stopping) return; if (timer) clearTimeout(timer); timer = setTimeout(restartChild, 150) }))
    }
    for (const sig of ["SIGINT", "SIGTERM", "SIGHUP"] as const) {
      process.on(sig, () => {
        stopping = true; closeWatchers()
        if (!child || child.exitCode !== null || child.signalCode !== null) process.exit(130)
        child.kill(sig)
      })
    }
    startChild()
  } else {
    const usage = "Usage: bun run dev [--terminal] [--port 7680] [--tui-port PORT] [--bundles DIR] [--bundle DIR]... [--dir DIR] [--seed FILE]\n"
    let port = 7680, tuiPort: number | undefined, bundlesRoot: string | undefined, seedFile: string | undefined, dir = process.cwd(), terminal = false
    const bundleDirs: string[] = []
    for (let i = 2; i < process.argv.length; i++) {
      const f = process.argv[i]
      if (f === "-h" || f === "--help") { process.stdout.write(usage); process.exit(0) }
      if (f === "--terminal") { terminal = true; continue }
      const v = process.argv[++i]; if (!v) { process.stderr.write(`${f} needs a value\n${usage}`); process.exit(2) }
      if (f === "--port" && /^\d+$/.test(v)) port = Number(v)
      else if (f === "--tui-port" && /^\d+$/.test(v)) tuiPort = Number(v)
      else if (f === "--bundles") bundlesRoot = resolve(v)
      else if (f === "--bundle") bundleDirs.push(resolve(v))
      else if (f === "--dir") dir = resolve(v)
      else if (f === "--seed") seedFile = resolve(v)
      else { process.stderr.write(`unknown option ${f}\n${usage}`); process.exit(2) }
    }
    tuiPort ??= port + 1
    const bRoot = bundlesRoot ?? (existsSync(defaultBundles) ? defaultBundles : undefined)
    const bundles = bundleDirs.length ? bundleDirs.flatMap((d) => discoverTuiBundles(d)) : bRoot ? discoverTuiBundles(bRoot) : []
    // A seed module's default export (sessions, transcripts, turn handlers) replaces the empty workspace.
    const seed: FakeBackendSeed = seedFile ? (await import(seedFile)).default : {}
    const backend = new FakeBackend({ directory: dir, autoReply: (text) => `(mock reply) ${text}`, ...seed, tuiExtensions: bundles.map((b) => tuiCatalogEntry(b.dir)) })
    const server = Bun.serve({ port, hostname: "127.0.0.1", idleTimeout: 0, fetch: createDevHandler(backend) })
    const home = mkdtempSync(join(tmpdir(), "hya-tui-dev-")), env = { ...process.env, HYA_HOME: home, HYA_TUI_SOURCE: "1" }
    const superCmd = [process.execPath, import.meta.path, "--supervise", "--server", server.url.toString().replace(/\/$/, ""), "--dir", dir]
    process.stdout.write(`hya TUI dev: mock backend ${server.url}${terminal ? "" : ` · open http://127.0.0.1:${tuiPort}/`}\n`)
    const host = terminal
      ? Bun.spawn(superCmd, { env, stdin: "inherit", stdout: "inherit", stderr: "inherit" })
      : Bun.spawn([process.execPath, resolve(root, "../hya-tui-web/src/main.ts"), "--port", String(tuiPort), "--cwd", dir, "--", ...superCmd], { env, stdout: "inherit", stderr: "inherit" })
    let stopping = false
    const stop = async (code: number) => {
      if (stopping) return
      stopping = true
      host.kill("SIGTERM")
      await host.exited
      server.stop(true)
      rmSync(home, { recursive: true, force: true })
      process.exit(code)
    }
    for (const sig of ["SIGINT", "SIGTERM", "SIGHUP"] as const) process.on(sig, () => void stop(0))
    void host.exited.then((code) => { if (!stopping) void stop(terminal ? code : 1) })
  }
}
