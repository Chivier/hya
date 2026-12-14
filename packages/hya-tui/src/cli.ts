import { existsSync, readFileSync, realpathSync } from "node:fs"
import { basename, dirname, join, resolve } from "node:path"
import { bridgeTokenHeaders, serverTokenEnv, type SessionInfo } from "./client"
import { hyaProfileStateDir } from "./paths"

export const stripTerminalControls = (s: string) => s.replace(/\x1b\[[0-?]*[ -/]*[@-~]/g, "").replace(/\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)/g, "").replace(/\x1b[@-Z\\-_]/g, "").replace(/[\x00-\x1f\x7f]/g, " ")

export type WebInfo = { url?: string; error?: string }
export type Options = { server?: string; grpc?: string; directory: string; hya?: string; db?: string; continue: boolean; session?: string; resume?: { id?: string }; webTab?: boolean; web?: WebInfo; webStatusFile?: string; serverReadyFile?: string; remote?: boolean; serverLabel?: string }
export const usage = "Usage: bun packages/hya-tui/src/main.ts [options]\nOptions:\n  --server URL | --grpc HOST:PORT  Backend HTTP URL or direct gRPC listener (mutually exclusive)\n  --dir PATH        Workspace directory (default: cwd)\n  --hya PATH        hya binary (--hya, then HYA_BIN, then hya on PATH)\n  --db PATH         SQLite database for daemon discovery/start (default: the active profile's sessions.db)\n  -c, --continue    Open newest top-level session of --dir Project\n  -s, --session ID  Open session ID\n  --resume [ID]     Unarchive and open ID, or pick from active Project sessions\n  --remote          Start without a Project for --dir\n  --server-label T  Show T instead of server URL\n  --web-tab         Running inside a WebUI tab\n  --web-url URL | --web-error TEXT  WebUI address or startup failure\n  --web-status-file PATH | --server-ready-file PATH  Concurrent launcher handoff files\n  -h, --help        Show this help\nEnvironment: HYA_HOME, HYA_CONFIG, HYA_STATE_PROFILE, HYA_PROFILE, HYA_TUI_STATE (tui-state.json), HYA_TUI_TOML (tui.toml v2)\n"

const httpUrl = (raw: string, flag: string) => { const u = new URL(raw); if (u.protocol !== "http:" && u.protocol !== "https:") throw new Error(`${flag} needs an HTTP URL`); return u.toString() }
const valFlags: Record<string, string> = { "--server": "server", "--grpc": "grpc", "--dir": "dir", "--hya": "hya", "--db": "db", "--session": "session", "-s": "session", "--web-url": "webUrl", "--web-error": "webError", "--web-status-file": "webStatusFile", "--server-ready-file": "serverReadyFile", "--server-label": "serverLabel" }
export function parseArguments(argv: string[], cwd = process.cwd()): Options | null {
  const vals: Record<string, string> = {}; let cont = false, remote = false, webTab = false, reopen: { id?: string } | undefined
  for (let i = 0; i < argv.length; i++) {
    const a = argv[i]!, next = argv[i + 1]
    if (a === "--help" || a === "-h") return null
    if (a === "--continue" || a === "-c") { cont = true; continue }; if (a === "--remote") { remote = true; continue }; if (a === "--web-tab") { webTab = true; continue }
    if (a === "--resume") { reopen = next !== undefined && !next.startsWith("-") ? { id: argv[++i]! } : {}; continue }
    const key = valFlags[a]; if (!key || next === undefined) throw new Error(`Unknown or incomplete option: ${a}`); vals[key] = argv[++i]!
  }
  if (cont && vals.session) throw new Error("--continue and --session cannot be combined")
  if (reopen && (cont || vals.session)) throw new Error("--resume cannot be combined with --continue or --session")
  if (vals.grpc !== undefined && (vals.server !== undefined || vals.db !== undefined || vals.serverReadyFile !== undefined)) throw new Error("--grpc cannot be combined with --server or --db")
  if (vals.webUrl !== undefined && vals.webError !== undefined) throw new Error("--web-url and --web-error cannot be combined")
  const opts: Options = { directory: vals.dir ? resolve(cwd, vals.dir) : resolve(cwd), continue: cont }
  if (vals.grpc !== undefined) { const u = new URL(`http://${vals.grpc.replace(/^grpc:\/\//, "")}`); if (!u.hostname || !u.port || u.pathname !== "/" || u.search || u.hash || u.username || u.password) throw new Error("--grpc needs a host:port without a path or credentials"); opts.grpc = u.host }
  if (vals.server !== undefined) opts.server = httpUrl(vals.server, "--server")
  if (remote) opts.remote = true; if (vals.serverLabel?.trim()) opts.serverLabel = vals.serverLabel.trim()
  if (vals.hya !== undefined) opts.hya = vals.hya; if (vals.db !== undefined) opts.db = vals.db
  if (vals.session !== undefined) opts.session = vals.session; if (reopen) opts.resume = reopen; if (webTab) opts.webTab = true
  if (vals.webStatusFile !== undefined) opts.webStatusFile = vals.webStatusFile; if (vals.serverReadyFile !== undefined) opts.serverReadyFile = vals.serverReadyFile
  if (vals.webUrl !== undefined) opts.web = { url: httpUrl(vals.webUrl, "--web-url") }; if (vals.webError !== undefined) opts.web = { error: vals.webError }
  return opts
}

export const relayLinkEnv = "HYA_RELAY_LINK"
export type BridgeFlags = { name?: string; transport?: "auto" | "grpc" | "ws"; relayCa?: string }
export type BridgeReady = { savedTarget?: string; url: string; room: string; proxy: string; label: string; token?: string }
export type BridgeProcess = { pid?: number; write(text: string): void; end(): void; stdout: ReadableStream<Uint8Array>; stderr: ReadableStream<Uint8Array>; exited: Promise<number>; kill(signal?: "SIGTERM" | "SIGKILL"): void }
export type Bridge = BridgeReady & { exited: Promise<number>; readonly stopping: boolean; lastLine(): string | undefined; stop(graceMs?: number): Promise<void> }
export class BridgeError extends Error { constructor(message: string) { super(message); this.name = "BridgeError" } }
const linkPattern = /hya(?:-pair|\+insecure)?:\/\/[^\s#]*#\S*/gi, bridgePrefix = /^(?:error:\s*)?(?:hya bridge:\s*)?/i, transports = ["auto", "grpc", "ws"] as const
export const containsRelayLink = (text: string) => { linkPattern.lastIndex = 0; return linkPattern.test(text) }
export const redactRelayLinks = (text: string) => text.replace(linkPattern, (l) => `${l.slice(0, l.indexOf("#"))}#…`)
export function shellQuote(value: string): string {
  if (value.length > 0 && /^[A-Za-z0-9_./:@+,=-]+$/.test(value)) return value
  return `'${value.replace(/'/g, "'\\''")}'`
}
export function isSafeAttachUrl(raw: string): boolean {
  try {
    const u = new URL(raw)
    return (u.protocol === "http:" || u.protocol === "https:") && !u.username && !u.password && !u.search && !u.hash
  } catch { return false }
}
export type StandaloneResumeOptions = Pick<Options, "server" | "grpc" | "db" | "remote" | "serverLabel">
export function formatStandaloneResumeCommand(options: StandaloneResumeOptions, sessionId: string, env: Record<string, string | undefined> = process.env): string | undefined {
  if (options.grpc) return undefined
  const parts = ["hya"]
  const config = env.HYA_CONFIG?.trim()
  if (config) parts.push("--config", shellQuote(config))
  const profile = env.HYA_PROFILE?.trim()
  if (profile && profile !== "default") parts.push("--profile", shellQuote(profile))
  const explicitServer = options.server?.replace(/\/+$/, "")
  const attachMode = Boolean(options.remote || options.serverLabel || (explicitServer && !options.db))
  if (attachMode) {
    parts.push("attach")
    if (explicitServer && !options.serverLabel && !containsRelayLink(explicitServer) && isSafeAttachUrl(explicitServer)) {
      parts.push(shellQuote(explicitServer))
    }
  } else if (options.db) {
    parts.push("--db", shellQuote(options.db))
  }
  parts.push("--resume", shellQuote(sessionId))
  return redactRelayLinks(parts.join(" "))
}
export function formatStandaloneResumeHint(options: StandaloneResumeOptions, sessionId: string, env: Record<string, string | undefined> = process.env): string | undefined {
  const cmd = formatStandaloneResumeCommand(options, sessionId, env)
  return cmd ? `Resume this session with:\n${cmd}\n` : undefined
}
export const historyEntry = (text: string) => containsRelayLink(text) ? text.replace(linkPattern, "").replace(/[ \t]+/g, " ").trim() : text
const isPairingLink = (value: string) => /^hya-pair:\/\/v2\/#[A-Za-z0-9_-]+$/.test(value)
export const looksLikeRelayLink = (link: string) => isPairingLink(link.trim()) || /^hya(?:\+insecure)?:\/\/[^\s#]+#\S+$/i.test(link.trim())
export const bridgeArgv = (bin: string, flags: BridgeFlags = {}) => [bin, "relay", "bridge", "-", "--json", "--exit-with-stdin", ...(flags.transport ? ["--transport", flags.transport] : []), ...(flags.relayCa ? ["--ca", flags.relayCa] : [])]
export function parseConnectRemote(args: readonly string[]): { link?: string; flags: BridgeFlags } {
  const flags: BridgeFlags = {}; let link: string | undefined
  for (let i = 0; i < args.length; i++) {
    const a = args[i]!; if (!a) continue
    if (a === "--transport") { const v = args[++i]; if (!v || !(transports as readonly string[]).includes(v)) throw new Error("--transport takes auto, grpc, or ws"); flags.transport = v as BridgeFlags["transport"] }
    else if (a === "--name") { const v = args[++i]; if (!v || v.startsWith("--") || containsRelayLink(v)) throw new Error("--name needs a workstation name"); flags.name = v }
    else if (a === "--relay-ca") { const v = args[++i]; if (!v || containsRelayLink(v)) throw new Error("--relay-ca needs a PEM file"); flags.relayCa = v }
    else if (a.startsWith("--") && !containsRelayLink(a)) throw new Error(`Unknown option ${a} · usage: /connect-remote [<link>|@name] [--name NAME] [--transport auto|grpc|ws] [--relay-ca <pem>]`)
    else if (link !== undefined) throw new Error("Usage: /connect-remote [<link>|@name] [--name NAME] [--transport auto|grpc|ws] [--relay-ca <pem>] (one link)")
    else link = a
  }
  return link === undefined ? { flags } : { link, flags }
}
export function parseBridgeReady(line: string): BridgeReady | undefined {
  let v: unknown; try { v = JSON.parse(line) } catch { return undefined }; if (!v || typeof v !== "object") return undefined
  const { url, room: rawRoom, proxy, label: rawLabel, token } = v as Record<string, unknown>; if (typeof url !== "string" || !/^https?:\/\//.test(url)) return undefined
  const room = typeof rawRoom === "string" ? stripTerminalControls(rawRoom) : undefined, label = typeof rawLabel === "string" ? stripTerminalControls(rawLabel).trim() : ""
  return { url, room: room ?? "", proxy: typeof proxy === "string" ? stripTerminalControls(proxy) : "", label: label || `remote: ${room ?? url}`, ...(typeof token === "string" && /^[\x21-\x7e]+$/.test(token) ? { token } : {}) }
}
export const takeServerToken = (env: Record<string, string | undefined> = process.env) => { const t = env[serverTokenEnv]; delete env[serverTokenEnv]; delete env[relayLinkEnv]; return t || undefined }
export const bridgeEnv = (env: Record<string, string | undefined> = process.env) => Object.fromEntries(Object.entries(env).filter(([k, v]) => v !== undefined && k !== relayLinkEnv && k !== serverTokenEnv)) as Record<string, string>
async function readLines(stream: ReadableStream<Uint8Array>, onLine: (line: string) => void) {
  const dec = new TextDecoder(); let buf = ""
  try { for await (const chunk of stream as unknown as AsyncIterable<Uint8Array>) { buf += dec.decode(chunk, { stream: true }); for (let nl = buf.indexOf("\n"); nl >= 0; nl = buf.indexOf("\n")) { const line = buf.slice(0, nl).replace(/\r$/, ""); buf = buf.slice(nl + 1); if (line.trim()) onLine(line) } } } catch {}
  if (buf.trim()) onLine(buf.trim())
}
export const spawnBridge = (argv: string[]): BridgeProcess => { const c = Bun.spawn(argv, { stdin: "pipe", stdout: "pipe", stderr: "pipe", env: bridgeEnv() }); return { pid: c.pid, stdout: c.stdout, stderr: c.stderr, exited: c.exited, write: (t) => { c.stdin.write(t); void c.stdin.flush() }, end: () => { try { void c.stdin.end() } catch {} }, kill: (s = "SIGTERM") => { try { c.kill(s) } catch {} } } }
export async function startBridge({ bin, link, flags = {}, spawn = spawnBridge, timeoutMs = isPairingLink(link.trim()) ? 660_000 : 20_000, onLine, signal }: { bin: string; link: string; flags?: BridgeFlags; spawn?: (argv: string[]) => BridgeProcess; timeoutMs?: number; onLine?: (line: string) => void; signal?: AbortSignal }): Promise<Bridge> {
  if (signal?.aborted) throw new BridgeError("Connection cancelled")
  link = link.trim()
  const enrolling = isPairingLink(link), saved = link.startsWith("@")
  if (!saved && !looksLikeRelayLink(link)) throw new BridgeError("that is not a relay link (use hya-pair://v2/#…, a relay link, or @name)")
  if ((enrolling || saved) && (flags.transport || flags.relayCa)) throw new BridgeError("Paired connections use the transport and certificate from the invitation")
  if (!enrolling && flags.name) throw new BridgeError("--name only applies to a new pairing URL")
  const name = enrolling ? flags.name ?? `paired-${crypto.randomUUID().slice(0, 8)}` : saved ? link.slice(1) : undefined
  if (name !== undefined && (!name.trim() || /[\x00-\x1f\x7f]/.test(name) || containsRelayLink(name))) throw new BridgeError("Invalid workstation name")
  // A new device proves possession once. Keep its original bridge alive on
  // the private stdin pipe, including while the host compares the code.
  const argv = enrolling ? [bin, "remote", "join", "-", "--json", "--bridge", "--label", "Hya TUI", `--name=${name}`]
    : saved ? [bin, "remote", "bridge", "--json", "--exit-with-stdin", "--", name!]
    : bridgeArgv(bin, flags)
  let child: BridgeProcess; try { child = spawn(argv) } catch (e) { throw new BridgeError(`could not run ${bin} bridge: ${e instanceof Error ? e.message : String(e)}`) }
  let last: string | undefined, stopping = false, resolveReady!: (r: BridgeReady | string) => void, timer: ReturnType<typeof setTimeout> | undefined
  const stderrDone = readLines(child.stderr, (raw) => { const l = redactRelayLinks(stripTerminalControls(raw)); if (l.trim()) { last = l; onLine?.(l) } })
  const ready = new Promise<BridgeReady | string>((r) => (resolveReady = r))
  void readLines(child.stdout, (l) => resolveReady(parseBridgeReady(l) ?? "hya bridge printed an unexpected readiness line (is --hya an older hya?)"))
  if (!saved) child.write(`${link}\n`)
  const stop = async (graceMs = 2_000) => { stopping = true; child.end(); const t1 = setTimeout(() => child.kill("SIGTERM"), graceMs), t2 = setTimeout(() => child.kill("SIGKILL"), graceMs + 3_000); await child.exited.catch(() => undefined); clearTimeout(t1); clearTimeout(t2) }
  const cancel = () => resolveReady("Connection cancelled")
  signal?.addEventListener("abort", cancel, { once: true })
  const out = await Promise.race([ready, child.exited.then(async (code) => { await Promise.race([stderrDone, Bun.sleep(500)]); return last ? last.replace(bridgePrefix, "") : `hya bridge exited with code ${code}` }), new Promise<string>((r) => { timer = setTimeout(() => r(`no answer from the relay within ${Math.round(timeoutMs / 1000)} s${last ? ` (${last.replace(bridgePrefix, "")})` : ""}`), timeoutMs) })])
  signal?.removeEventListener("abort", cancel)
  if (timer) clearTimeout(timer); if (typeof out === "string") { await stop(0); throw new BridgeError(out) }
  return { ...out, ...(name ? { savedTarget: name } : {}), exited: child.exited, get stopping() { return stopping }, lastLine: () => last, stop }
}

export class BackendError extends Error { constructor(message: string, readonly detail = "", readonly exitCode?: number) { super(message); this.name = "BackendError" } }
export type DiscoveryInfo = { url: string; pid: number; version: string; startedAt: number }
export type DaemonInfo = DiscoveryInfo & { db: string; started: boolean }
export type Connection = DaemonInfo
export type DaemonOptions = { bin: string; directory: string; db: string; explicitDb?: boolean; env?: Record<string, string | undefined> }
export type LaunchDeps = { readText?: (p: string) => string | undefined; alive?: (pid: number) => boolean; fetcher?: typeof fetch; start?: (o: DaemonOptions) => Promise<DaemonInfo> }
export function resolveHyaBinary({ flag, env, which = (n) => Bun.which(n), exists = existsSync }: { flag?: string; env: Record<string, string | undefined>; which?: (name: string) => string | null; exists?: (path: string) => boolean }): { path: string; source: "--hya" | "HYA_BIN" | "PATH" } {
  if (flag !== undefined) { if (!exists(flag)) throw new BackendError(`hya binary not found: --hya ${flag} does not exist`); return { path: flag, source: "--hya" } }
  if (env.HYA_BIN) { if (!exists(env.HYA_BIN)) throw new BackendError(`hya binary not found: HYA_BIN=${env.HYA_BIN} does not exist`); return { path: env.HYA_BIN, source: "HYA_BIN" } }
  const found = which("hya"); if (found) return { path: found, source: "PATH" }
  throw new BackendError("hya binary not found: pass --hya <path>, set HYA_BIN, or put hya on PATH (or connect to a running backend with --server <url>)")
}
export const defaultDatabase = (env: Record<string, string | undefined>) => join(hyaProfileStateDir(env), "sessions.db")
export function resolveDaemonTarget(options: Pick<Options, "grpc" | "server" | "db">, env: Record<string, string | undefined> = process.env): { db?: string; explicitDb: boolean } {
  if (options.grpc) return { explicitDb: false }
  if (options.db !== undefined) return { db: options.db, explicitDb: true }
  if (options.server !== undefined) return { explicitDb: false }
  return { db: defaultDatabase(env), explicitDb: Boolean(env.HYA_STATE_PROFILE) }
}
export const startDaemonArgv = (opts: Pick<DaemonOptions, "bin" | "db" | "explicitDb">) =>
  [opts.bin, "server", "start", "--json", ...(opts.explicitDb === false ? [] : ["--db", opts.db])]
export const initialSessionId = (sessions: readonly SessionInfo[], startup: { continue: boolean; session?: string }, projectId?: string) => startup.session ?? (startup.continue && projectId ? sessions.filter((s) => !s.parent && !s.archived && s.projectId === projectId).reduce<SessionInfo | undefined>((b, s) => !b || (Date.parse(s.timeUpdated ?? "") || 0) > (Date.parse(b.timeUpdated ?? "") || 0) ? s : b, undefined)?.id : undefined)
export const databasePaths = (db: string, directory: string) => !db || db === ":memory:" || db.startsWith("file:") || db.startsWith("sqlite:") ? undefined : (() => { const p = resolve(directory, db); let dir = dirname(p); try { dir = realpathSync(dir) } catch {}; const name = basename(p); return { lock: join(dir, `${name}.lock`), discovery: join(dir, `${name}.server.json`) } })()
export function parseDiscovery(text: string): DiscoveryInfo | undefined {
  let v: unknown; try { v = JSON.parse(text) } catch { return undefined }; if (!v || typeof v !== "object" || Array.isArray(v)) return undefined
  const { url, pid, version, startedAt } = v as Record<string, unknown>
  return typeof url === "string" && /^https?:\/\//.test(url) && typeof pid === "number" && Number.isInteger(pid) && pid > 0 ? { url, pid, version: typeof version === "string" ? version : "", startedAt: typeof startedAt === "number" ? startedAt : 0 } : undefined
}
export async function startDaemon(opts: DaemonOptions): Promise<DaemonInfo> {
  let child: Bun.Subprocess<"ignore", "pipe", "pipe">; try { child = Bun.spawn(startDaemonArgv(opts), { cwd: opts.directory, env: opts.env ?? process.env, stdin: "ignore", stdout: "pipe", stderr: "pipe" }) } catch (e) { throw new BackendError(`could not run ${opts.bin} server start: ${e instanceof Error ? e.message : String(e)}`) }
  const [stdout, stderr, code] = await Promise.all([new Response(child.stdout).text(), new Response(child.stderr).text(), child.exited]), detail = `${stderr}${stdout}`.slice(-8192).trim()
  if (code !== 0) throw new BackendError(`hya server start exited with code ${code}`, detail, code)
  const line = stdout.trim().split("\n").at(-1) ?? "", found = parseDiscovery(line); if (!found) throw new BackendError("hya server start printed unexpected output (is --hya an older hya?)", detail)
  const raw = JSON.parse(line) as Record<string, unknown>; return { ...found, db: typeof raw.db === "string" ? raw.db : "", started: raw.started === true }
}
export async function probeHealth(url: string, fetcher: typeof fetch = fetch, timeoutMs = 2_000, token?: string): Promise<boolean> { try { const r = await fetcher(`${url.replace(/\/+$/, "")}/v2/health`, { headers: bridgeTokenHeaders(token), signal: AbortSignal.timeout(timeoutMs) }); return r.ok && ((await r.json()) as { ok?: unknown })?.ok === true } catch { return false } }
const alive = (pid: number) => { try { process.kill(pid, 0); return true } catch (e) { return (e as NodeJS.ErrnoException).code === "EPERM" } }, readText = (p: string) => { try { return readFileSync(p, "utf8") } catch { return undefined } }
export async function findRunningServer(db: string, directory: string, deps: LaunchDeps = {}): Promise<DiscoveryInfo | undefined> { const paths = databasePaths(db, directory); if (!paths) return undefined; const text = (deps.readText ?? readText)(paths.discovery), found = text === undefined ? undefined : parseDiscovery(text); return found && (deps.alive ?? alive)(found.pid) && (await probeHealth(found.url, deps.fetcher)) ? found : undefined }
export async function connectOrStart(opts: DaemonOptions, deps: LaunchDeps = {}): Promise<Connection> { const running = await findRunningServer(opts.db, opts.directory, deps); if (running) return { ...running, db: opts.db, started: false }; const started = await (deps.start ?? startDaemon)(opts); return { ...started, db: started.db || opts.db } }
