// Generic PTY WebUI host + CLI entrypoint (no domain knowledge of the spawned program).
import type { HTMLBundle, Server, ServerWebSocket, Subprocess } from "bun"
import { existsSync, lstatSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, rmSync, writeFileSync } from "node:fs"
import { createRequire } from "node:module"
import { tmpdir } from "node:os"
import { extname, join, resolve } from "node:path"
import { decodeClientFrame, encodeServerFrame, maxUploadBytes, type ServerFrame, type Upload } from "./protocol"

type StaticAsset = { body: Uint8Array<ArrayBuffer>; type: string; immutable: boolean }
const pkgRoot = resolve(import.meta.dir, "..")
const defaultDistWeb = join(pkgRoot, "dist/web")
const mimeByExt: Record<string, string> = {
  ".html": "text/html; charset=utf-8",
  ".js": "application/javascript; charset=utf-8",
  ".mjs": "application/javascript; charset=utf-8",
  ".css": "text/css; charset=utf-8",
  ".svg": "image/svg+xml",
  ".png": "image/png",
  ".ico": "image/x-icon",
  ".json": "application/json; charset=utf-8",
}

export function loadStaticWeb(dir: string): Map<string, StaticAsset> {
  const assets = new Map<string, StaticAsset>()
  const indexPath = join(dir, "index.html")
  if (!existsSync(indexPath)) return assets
  assets.set("/", { body: new Uint8Array(readFileSync(indexPath)), type: mimeByExt[".html"]!, immutable: false })
  for (const ent of readdirSync(dir, { withFileTypes: true })) {
    if (!ent.isFile()) continue
    const ext = extname(ent.name).toLowerCase()
    assets.set(`/${ent.name}`, {
      body: new Uint8Array(readFileSync(join(dir, ent.name))),
      type: mimeByExt[ext] ?? "application/octet-stream",
      immutable: ent.name !== "index.html",
    })
  }
  return assets
}

const usePrebuiltWeb = existsSync(join(defaultDistWeb, "index.html")) && (!existsSync(join(pkgRoot, "web/index.html")) || !existsSync(join(pkgRoot, "test")))
const prebuiltWeb = usePrebuiltWeb ? loadStaticWeb(defaultDistWeb) : undefined
const devPage: HTMLBundle | undefined = usePrebuiltWeb ? undefined : (createRequire(import.meta.url)("../web/index.html") as HTMLBundle)

export const maxUploadsPerConnection = 32
export const maxFrameBytes = Math.ceil((maxUploadBytes * 4) / 3) + 64 * 1024
export const usage = "Usage: bun packages/hya-tui-web/src/main.ts [--host 127.0.0.1] [--port 7681] [--cwd DIR] [--static-dir DIR] [--shift-enter-lf] -- <command> [args...]\n"
export const sanitizeUploadName = (name: string): string => {
  const s = (name.split(/[\\/]/).at(-1) ?? "").normalize("NFC").replace(/[^\p{L}\p{N} ._+@-]/gu, "_").replace(/^[.\s]+/, "").trim()
  return (s.length > 120 ? s.slice(-120) : s) || "upload"
}

function isPrivateUploadRoot(root: string): boolean {
  const st = lstatSync(root, { throwIfNoEntry: false })
  return st !== undefined && st.isDirectory() && st.uid === process.getuid!() && (st.mode & 0o077) === 0
}

export class UploadStore {
  private readonly dir: string
  private count = 0
  private madeDir = false
  constructor(private readonly root: string, connection: number) { this.dir = join(root, String(connection)) }
  store(u: Upload): ServerFrame {
    const err = this.count >= maxUploadsPerConnection ? `at most ${maxUploadsPerConnection} files per tab` : u.data.byteLength > maxUploadBytes ? "larger than 20 MiB" : !u.data.byteLength ? "empty file" : null
    if (err) return { uploadFailed: { id: u.id, reason: err } }
    try {
      if (!isPrivateUploadRoot(this.root)) throw new Error("the upload directory is no longer private")
      if (!this.madeDir) {
        mkdirSync(this.dir, { mode: 0o700 })
        this.madeDir = true
      }
      const base = sanitizeUploadName(u.name); let path = join(this.dir, base)
      for (let n = 2; existsSync(path); n++) path = join(this.dir, `${n}-${base}`)
      writeFileSync(path, u.data, { mode: 0o600, flag: "wx" }); this.count++; return { uploaded: { id: u.id, path } }
    } catch (e) { return { uploadFailed: { id: u.id, reason: `could not store it: ${e instanceof Error ? e.message : String(e)}` } } }
  }
  clear(): void {
    if (!this.madeDir || !isPrivateUploadRoot(this.root)) return
    rmSync(this.dir, { recursive: true, force: true })
    this.madeDir = false
  }
}

export type HostOptions = {
  command: string[]
  cwd?: string
  env?: Record<string, string>
  hostname?: string
  port?: number
  stopGraceMs?: number
  shiftEnterLf?: boolean
  staticDir?: string
  maxPendingOutputBytes?: number
  wsBackpressureBytes?: number
  maxFlushSliceBytes?: number
}
export type Host = { url: string; reloadStaticAssets(): boolean; stop(): Promise<void> }
export interface OutputSocket {
  readonly readyState: number
  getBufferedAmount(): number
  send(data: string | Uint8Array): number
  close(code?: number, reason?: string): void
}
type Conn = { cols: number; rows: number; proc?: Subprocess; uploads?: UploadStore; queue?: PtyOutputQueue }

const clamp = (v: string | null, fb: number): number => { const n = Number(v); return Number.isInteger(n) && n > 0 && n <= 4096 ? n : fb }
const alive = (p: Subprocess): boolean => p.exitCode === null && p.signalCode === null
export const ptyBatchMs = 4
export const maxFlushSliceBytes = 64 * 1024
export const wsBackpressureBytes = 4 * 1024 * 1024
export const maxPendingOutputBytes = 4 * 1024 * 1024

function wireFrameBytes(payloadBytes: number): number {
  return payloadBytes + (payloadBytes > 65535 ? 10 : payloadBytes > 125 ? 4 : 2)
}

const outputEnvelopeBytes = encodeServerFrame({ output: new Uint8Array() }).length
const outputFrameBytes = (rawBytes: number): number => wireFrameBytes(outputEnvelopeBytes + 4 * Math.ceil(rawBytes / 3))
// Reserve space for the longest signed 32-bit exit status.
const exitFrameBytes = wireFrameBytes(encodeServerFrame({ exit: -2147483648 }).length)

function outputLimits(pending = maxPendingOutputBytes, slice = maxFlushSliceBytes, backpressure = wsBackpressureBytes) {
  const maxPendingBytes = Math.max(1, pending)
  const maxSliceBytes = Math.max(1, Math.min(maxPendingBytes, slice))
  const backpressureBytes = Math.max(0, backpressure)
  const fullSliceBytes = outputFrameBytes(maxSliceBytes)
  const tail = maxPendingBytes % maxSliceBytes
  // Normal flushing can overshoot the threshold by one frame. takeSlice
  // coalesces PTY chunks, so only the last pending slice can be short.
  const forcedFlushBytes = backpressureBytes
    + (1 + Math.floor(maxPendingBytes / maxSliceBytes)) * fullSliceBytes
    + (tail ? outputFrameBytes(tail) : 0)
  return { maxPendingBytes, maxSliceBytes, backpressureBytes, forcedFlushBytes }
}

export class PtyOutputQueue {
  private chunks: Uint8Array[] = []
  private head = 0
  private headOffset = 0
  private pending = 0
  private timer: ReturnType<typeof setTimeout> | undefined
  private closed = false
  private readonly maxPendingBytes: number
  private readonly maxSliceBytes: number
  private readonly backpressureBytes: number
  private readonly forcedFlushBytes: number
  private readonly batchMs: number
  private readonly onOverflow: () => void

  constructor(
    private readonly ws: OutputSocket,
    opts: { maxPendingBytes?: number; maxSliceBytes?: number; backpressureBytes?: number; batchMs?: number; onOverflow?: () => void } = {},
  ) {
    const { maxPendingBytes, maxSliceBytes, backpressureBytes, forcedFlushBytes } =
      outputLimits(opts.maxPendingBytes, opts.maxSliceBytes, opts.backpressureBytes)
    this.maxPendingBytes = maxPendingBytes
    this.maxSliceBytes = maxSliceBytes
    this.backpressureBytes = backpressureBytes
    this.forcedFlushBytes = forcedFlushBytes
    this.batchMs = Math.max(0, opts.batchMs ?? ptyBatchMs)
    this.onOverflow = opts.onOverflow ?? (() => {})
  }

  get pendingBytes(): number { return this.pending }
  get isClosed(): boolean { return this.closed }

  enqueue(data: Uint8Array): boolean {
    if (!data.byteLength || this.closed || this.ws.readyState !== WebSocket.OPEN) return false
    if (data.byteLength > this.maxSliceBytes && this.pending + data.byteLength > this.maxPendingBytes) {
      for (let off = 0; off < data.byteLength; off += this.maxSliceBytes) {
        if (!this.enqueue(data.subarray(off, Math.min(data.byteLength, off + this.maxSliceBytes)))) return false
      }
      return true
    }
    if (this.pending + data.byteLength > this.maxPendingBytes) {
      if (this.ws.getBufferedAmount() <= this.backpressureBytes) this.flush(false)
      if (this.closed || this.ws.readyState !== WebSocket.OPEN) return false
      if (this.pending + data.byteLength > this.maxPendingBytes) {
        this.failSlowClient()
        return false
      }
    }
    const copy = new Uint8Array(data.byteLength)
    copy.set(data)
    this.chunks.push(copy)
    this.pending += copy.byteLength
    if (this.pending >= this.maxSliceBytes) this.flush(false)
    else if (!this.timer) this.timer = setTimeout(() => this.flush(false), this.batchMs)
    return true
  }

  flush(force = false): void {
    if (this.timer) { clearTimeout(this.timer); this.timer = undefined }
    if (this.pending === 0) return
    if (this.closed || this.ws.readyState !== WebSocket.OPEN) { this.clear(); return }
    while (this.pending > 0) {
      const buffered = this.ws.getBufferedAmount()
      if (!force && buffered > this.backpressureBytes) {
        this.timer = setTimeout(() => this.flush(false), 16)
        return
      }
      if (force && buffered + outputFrameBytes(Math.min(this.pending, this.maxSliceBytes)) > this.forcedFlushBytes) {
        this.failSlowClient()
        return
      }
      const slice = this.takeSlice(this.maxSliceBytes)
      if (!slice) return
      const sent = this.ws.send(encodeServerFrame({ output: slice }))
      if (sent === 0) { this.closed = true; this.clear(); this.ws.close(1011, "output dropped"); return }
      if (!force && (sent === -1 || this.ws.getBufferedAmount() > this.backpressureBytes)) {
        if (this.pending > 0) this.timer = setTimeout(() => this.flush(false), 16)
        return
      }
    }
  }

  drain(): void {
    if (!this.closed && this.pending > 0) this.flush(false)
  }

  close(): void {
    this.closed = true
    this.clear()
  }

  clear(): void {
    if (this.timer) { clearTimeout(this.timer); this.timer = undefined }
    this.chunks.length = 0
    this.head = 0
    this.headOffset = 0
    this.pending = 0
  }

  private failSlowClient(): void {
    if (this.closed) return
    this.closed = true
    this.clear()
    this.onOverflow()
    if (this.ws.readyState === WebSocket.OPEN) this.ws.close(1008, "output buffer overflow: slow client")
  }

  private takeSlice(limit: number): Uint8Array | null {
    if (this.pending === 0) return null
    const take = Math.min(this.pending, limit)
    const first = this.chunks[this.head]!
    const avail = first.byteLength - this.headOffset
    let out: Uint8Array
    if (avail >= take) {
      out = this.headOffset === 0 && avail === take ? first : first.subarray(this.headOffset, this.headOffset + take)
      this.headOffset += take
      if (this.headOffset >= first.byteLength) { this.head++; this.headOffset = 0 }
    } else {
      out = new Uint8Array(take)
      let off = 0
      while (off < take) {
        const cur = this.chunks[this.head]!
        const rem = cur.byteLength - this.headOffset
        const n = Math.min(take - off, rem)
        out.set(cur.subarray(this.headOffset, this.headOffset + n), off)
        off += n
        this.headOffset += n
        if (this.headOffset >= cur.byteLength) { this.head++; this.headOffset = 0 }
      }
    }
    this.pending -= take
    if (this.pending === 0) { this.chunks.length = 0; this.head = 0; this.headOffset = 0 }
    else if (this.head > 64 && this.head * 2 >= this.chunks.length) { this.chunks = this.chunks.slice(this.head); this.head = 0 }
    return out
  }
}

export function startHost(options: HostOptions): Host {
  const conns = new Set<ServerWebSocket<Conn>>(), procs = new Set<Subprocess>()
  const env = { ...process.env, TERM: "xterm-256color", COLORTERM: "truecolor", ...options.env }
  const staticSourceDir = options.staticDir ?? (usePrebuiltWeb ? defaultDistWeb : undefined)
  let staticAssets = options.staticDir ? loadStaticWeb(options.staticDir) : prebuiltWeb
  const reloadStaticAssets = (): boolean => {
    if (!staticSourceDir) return false
    try {
      const next = loadStaticWeb(staticSourceDir)
      if (!next.size) return false
      staticAssets = next
      return true
    } catch {
      return false
    }
  }
  const { maxPendingBytes, maxSliceBytes, backpressureBytes, forcedFlushBytes } =
    outputLimits(options.maxPendingOutputBytes, options.maxFlushSliceBytes, options.wsBackpressureBytes)
  const stopGraceMs = options.stopGraceMs ?? 3000
  let ids = 0
  const killGroup = (p: Subprocess) => { try { process.kill(-p.pid, "SIGKILL") } catch { p.kill("SIGKILL") } }
  const stopProc = (proc?: Subprocess) => {
    proc?.terminal?.close()
    if (!proc || !alive(proc)) return
    proc.kill("SIGHUP")
    const timer = setTimeout(() => { if (alive(proc)) killGroup(proc) }, stopGraceMs)
    void proc.exited.then(() => clearTimeout(timer))
  }
  const close = (ws: ServerWebSocket<Conn>) => { ws.data.queue?.close(); conns.delete(ws); ws.data.uploads?.clear(); stopProc(ws.data.proc) }

  const server: Server<Conn> = Bun.serve<Conn>({
    hostname: options.hostname ?? "127.0.0.1", port: options.port ?? 7681, development: false,
    ...(staticAssets ? {} : { routes: { "/": devPage! } }),
    fetch(req, srv) {
      const url = new URL(req.url), host = req.headers.get("host")?.toLowerCase() ?? ""
      // DNS rebinding sends a foreign Host with a matching Origin; only loopback and the bound name are served.
      if (!allowedHosts.has(host)) return new Response("Forbidden", { status: 403 })
      if (staticAssets && (req.method === "GET" || req.method === "HEAD")) {
        const asset = staticAssets.get(url.pathname)
        if (asset) {
          return new Response(req.method === "HEAD" ? null : asset.body, {
            headers: {
              "content-type": asset.type,
              "cache-control": asset.immutable ? "public, max-age=31536000, immutable" : "no-cache",
            },
          })
        }
      }
      if (url.pathname !== "/input-config" && url.pathname !== "/pty") return new Response("Not found", { status: 404 })
      const origin = req.headers.get("origin"), sameOrigin = origin === `http://${host}` || origin === `https://${host}`
      // A same-origin GET carries no Origin, so /input-config refuses only a foreign one; /pty requires a matching Origin.
      if (url.pathname === "/input-config" ? origin !== null && !sameOrigin : !sameOrigin) return new Response("Forbidden", { status: 403 })
      if (url.pathname === "/input-config") return Response.json({ shiftEnterLf: options.shiftEnterLf === true })
      return srv.upgrade(req, { data: { cols: clamp(url.searchParams.get("cols"), 80), rows: clamp(url.searchParams.get("rows"), 24) } }) ? undefined : new Response("Expected a WebSocket upgrade", { status: 400 })
    },
    websocket: {
      maxPayloadLength: maxFrameBytes,
      backpressureLimit: forcedFlushBytes + exitFrameBytes,
      close,
      drain(ws) { ws.data.queue?.drain() },
      open(ws) {
        conns.add(ws); ws.data.uploads = new UploadStore(uploads, ++ids)
        const queue = new PtyOutputQueue(ws, { maxPendingBytes, maxSliceBytes, backpressureBytes, onOverflow: () => stopProc(ws.data.proc) })
        ws.data.queue = queue
        let proc: Subprocess
        try {
          proc = Bun.spawn(options.command, { cwd: options.cwd, env, terminal: { cols: ws.data.cols, rows: ws.data.rows, data: (_t, b) => { queue.enqueue(b) } } })
        } catch (e) {
          ws.send(encodeServerFrame({ output: new TextEncoder().encode(`hya-tui-web: could not start ${options.command[0]}: ${e instanceof Error ? e.message : String(e)}\r\n`) }))
          ws.close(1011, "spawn failed")
          return
        }
        ws.data.proc = proc; procs.add(proc)
        void proc.exited.then(async (code) => {
          procs.delete(proc); await Bun.sleep(50); proc.terminal?.close()
          if (queue.isClosed || ws.readyState !== WebSocket.OPEN) return
          queue.flush(true)
          if (!queue.isClosed && ws.readyState === WebSocket.OPEN) {
            if (ws.send(encodeServerFrame({ exit: code })) === 0) ws.close(1011, "exit frame dropped")
            else ws.close(1000, "process exited")
          }
        })
      },
      message(ws, text) {
        const f = decodeClientFrame(String(text)), term = ws.data.proc?.terminal
        if (!f || !term || term.closed) return
        if ("input" in f) term.write(f.input)
        else if ("resize" in f) term.resize(f.resize.cols, f.resize.rows)
        else ws.send(encodeServerFrame("upload" in f ? ws.data.uploads!.store(f.upload) : { pong: true }))
      },
    },
  })
  // Random and 0700: a predictable path in shared /tmp could be pre-created by another user.
  const uploads = mkdtempSync(join(tmpdir(), "hya-tui-web-"))
  const allowedHosts = new Set(["127.0.0.1", "localhost", "[::1]", server.url.hostname].map((name) => new URL(`http://${name}:${server.port}`).host))

  return {
    url: server.url.toString(),
    reloadStaticAssets,
    async stop() {
      for (const ws of conns) close(ws)
      const running = [...procs], exited = Promise.all(running.map((p) => p.exited))
      for (const p of running) if (alive(p)) p.kill("SIGHUP")
      if (!(await Promise.race([exited.then(() => true), Bun.sleep(stopGraceMs).then(() => false)]))) {
        for (const p of running) if (alive(p)) killGroup(p)
        await exited
      }
      if (running.length) await Bun.sleep(100)
      await server.stop(true)
      if (isPrivateUploadRoot(uploads)) rmSync(uploads, { recursive: true, force: true })
    },
  }
}

export function parseArgs(argv: string[]): HostOptions | null {
  const split = argv.indexOf("--"), flags = split === -1 ? argv : argv.slice(0, split), command = split === -1 ? [] : argv.slice(split + 1)
  let hostname = "127.0.0.1", port = 7681, cwd = process.cwd(), shiftEnterLf = false, staticDir: string | undefined
  for (let i = 0; i < flags.length; i++) {
    const f = flags[i], v = flags[i + 1]
    if (f === "--help" || f === "-h") return null
    if (f === "--shift-enter-lf") { shiftEnterLf = true; continue }
    if (f === "--host" && v) hostname = v
    else if (f === "--port" && v && /^\d+$/.test(v)) port = Number(v)
    else if (f === "--cwd" && v) cwd = resolve(v)
    else if (f === "--static-dir" && v) staticDir = resolve(v)
    else throw new Error(`Unknown or incomplete option: ${f}`)
    i++
  }
  if (!command.length) throw new Error("Missing command after --")
  return { hostname, port, cwd, shiftEnterLf, ...(staticDir ? { staticDir } : {}), command }
}

if (import.meta.main) {
  try {
    const opts = parseArgs(process.argv.slice(2))
    if (!opts) process.stdout.write(usage)
    else {
      const host = startHost(opts)
      let stopping = false; const stop = () => { if (!stopping) { stopping = true; void host.stop().finally(() => process.exit(0)) } }
      for (const sig of ["SIGINT", "SIGTERM"] as const) process.on(sig, stop)
      process.on("SIGHUP", () => {
        if (host.reloadStaticAssets()) process.stdout.write("hya-tui-web reloaded static assets\n")
      })
      process.stdout.write(`hya-tui-web listening on ${host.url}\n`)
    }
  } catch (e) { process.stderr.write(`${e instanceof Error ? e.message : String(e)}\n${usage}`); process.exit(2) }
}
