import { afterEach, describe, expect, spyOn, test } from "bun:test"
import { createHash } from "node:crypto"
import { chmodSync, existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, statSync, symlinkSync } from "node:fs"
import { createConnection } from "node:net"
import { tmpdir } from "node:os"
import { dirname, join, resolve } from "node:path"
import { fileURLToPath } from "node:url"
import {
  maxFlushSliceBytes, maxPendingOutputBytes, maxUploadsPerConnection, parseArgs, PtyOutputQueue, sanitizeUploadName,
  startHost, UploadStore, wsBackpressureBytes, type Host, type OutputSocket,
} from "../src/main"
import {
  createNotificationDeduper, decodeClientFrame, maxUploadBytes, decodeServerFrame, encodeClientFrame,
  encodeServerFrame, notificationTag, osc777Notification, osc9Notification, pageTitle,
  pastedPathsText, shouldShowNotification, type ServerFrame,
} from "../src/protocol"

const textFrameWireBytes = (text: string) => {
  const bytes = Buffer.byteLength(text)
  return bytes + (bytes > 65535 ? 10 : bytes > 125 ? 4 : 2)
}

const pkgRoot = fileURLToPath(new URL("..", import.meta.url))
let host: Host | undefined
afterEach(async () => { await host?.stop(); host = undefined })

function collect(ws: WebSocket) {
  const state = { text: "", exit: null as number | null, frames: [] as ServerFrame[] }
  const decoder = new TextDecoder()
  ws.addEventListener("message", (ev) => {
    const f = decodeServerFrame(String(ev.data))
    if (!f) return
    state.frames.push(f)
    if ("output" in f) state.text += decoder.decode(f.output, { stream: true })
    if ("exit" in f) state.exit = f.exit
  })
  return state
}

const wsUpgrade = { Upgrade: "websocket", Connection: "Upgrade", "Sec-WebSocket-Key": "dGhlIHNhbXBsZSBub25jZQ==", "Sec-WebSocket-Version": "13" }

// Raw request so the test controls the Host header; resolves with the response status code.
function rawStatus(hostUrl: string, path: string, headers: Record<string, string>): Promise<number> {
  const url = new URL(hostUrl)
  return new Promise((resolveStatus, rejectStatus) => {
    const sock = createConnection({ host: url.hostname, port: Number(url.port) })
    let head = ""
    sock.on("data", (chunk: Buffer) => {
      head += chunk.toString("latin1")
      const status = /^HTTP\/1\.1 (\d{3})/.exec(head)?.[1]
      if (status) { sock.destroy(); resolveStatus(Number(status)) }
    })
    sock.once("error", rejectStatus)
    sock.write(`GET ${path} HTTP/1.1\r\n${Object.entries(headers).map(([k, v]) => `${k}: ${v}\r\n`).join("")}\r\n`)
  })
}

// Bun's client sends no Origin unless given one, and the DOM typing hides Bun's `headers` option.
const ptySocket = (h: Host, query: string): WebSocket =>
  new WebSocket(`${h.url.replace("http", "ws")}pty?${query}`, { headers: { origin: new URL(h.url).origin } } as Bun.WebSocketOptions as unknown as string[])

async function until(check: () => boolean, ms = 5000) {
  const deadline = Date.now() + ms
  while (!check()) {
    if (Date.now() > deadline) throw new Error("timed out")
    await Bun.sleep(5)
  }
}

describe("hya-tui-web protocol, host, uploads, and CLI", () => {
  test("frames: client/server protojson round-trip and malformed rejection", () => {
    const out = new TextEncoder().encode("\x1b[1mhé\x1b[0m")
    const outText = encodeServerFrame({ output: out })
    expect(JSON.parse(outText)).toEqual({ output: Buffer.from(out).toString("base64") })
    expect(decodeServerFrame(outText)).toEqual({ output: out })

    const input = new TextEncoder().encode("q\r")
    const png = new Uint8Array([0x89, 0x50, 0x4e, 0x47])
    for (const frame of [{ input }, { resize: { cols: 120, rows: 40 } }, { ping: true as const }, { upload: { id: "u1", name: "shot 1.png", mime: "image/png", data: png } }]) {
      expect(decodeClientFrame(encodeClientFrame(frame))).toEqual(frame)
    }
    expect(JSON.parse(encodeClientFrame({ upload: { id: "u1", name: "shot 1.png", mime: "image/png", data: png } }))).toEqual({
      upload: { id: "u1", name: "shot 1.png", mime: "image/png", data: "iVBORw==" },
    })
    expect(decodeClientFrame(JSON.stringify({ upload: { id: "u2", data: "" } }))).toEqual({
      upload: { id: "u2", name: "", mime: "", data: new Uint8Array() },
    })

    for (const frame of [{ exit: 3 }, { pong: true as const }, { uploaded: { id: "u1", path: "/tmp/x/shot 1.png" } }, { uploadFailed: { id: "u1", reason: "too large" } }]) {
      expect(decodeServerFrame(encodeServerFrame(frame))).toEqual(frame)
    }
    for (const bad of ["not json", JSON.stringify({ attach: { id: "x" } }), JSON.stringify({ resize: { cols: 0, rows: 10 } }), JSON.stringify({ upload: { id: 3, data: "" } })]) {
      expect(decodeClientFrame(bad)).toBeNull()
    }
    expect(decodeServerFrame("[]")).toBeNull()
  })

  test("notify & title: OSC 9/777 parsing, visibility gate, tag isolation, deduper, and pageTitle", () => {
    expect(osc9Notification("Turn finished · demo")).toEqual({ title: "", body: "Turn finished · demo" })
    expect(osc9Notification("")).toEqual({ title: "", body: "" })
    expect(osc777Notification("notify;hya;Turn finished · demo")).toEqual({ title: "hya", body: "Turn finished · demo" })
    expect(osc777Notification("notify;hya;a;b;c")).toEqual({ title: "hya", body: "a;b;c" })
    for (const bad of ["other;x;y", "notify", ""]) expect(osc777Notification(bad)).toBeUndefined()

    for (const [page, show] of [
      [{ hidden: true, focused: false }, true],
      [{ hidden: true, focused: true }, true],
      [{ hidden: false, focused: false }, true],
      [{ hidden: false, focused: true }, false],
    ] as const) expect(shouldShowNotification(page)).toBe(show)

    expect(notificationTag({ title: "hya", body: "Done" })).toBe(notificationTag({ title: "hya", body: "Done" }))
    expect(notificationTag({ title: "", body: "Done" })).not.toBe(notificationTag({ title: "hya", body: "Done" }))

    const deduper = createNotificationDeduper(250)
    expect(deduper.shouldShow("Turn finished", 1000)).toBe(true)
    expect(deduper.shouldShow("Turn finished", 1010)).toBe(false)
    expect(deduper.shouldShow("Turn failed", 1010)).toBe(true)
    expect(deduper.shouldShow("Turn finished", 1200)).toBe(false)
    expect(deduper.shouldShow("Turn finished", 1300)).toBe(true)

    expect(pageTitle("● Fix login bug · web", "hya")).toBe("● Fix login bug · web")
    expect(pageTitle("", "hya")).toBe("hya")
    expect(pageTitle("   ", "hya")).toBe("hya")
  })

  test("uploads: sanitizeUploadName, pastedPathsText, and UploadStore limits/isolation/clear", () => {
    for (const [raw, expected] of [
      ["shot 1.png", "shot 1.png"],
      ["../../etc/passwd", "passwd"],
      ["C:\\\\Users\\\\me\\\\a b.png", "a b.png"],
      [".hidden", "hidden"],
      ["it's $(rm).png", "it_s __rm_.png"],
      ["", "upload"],
    ] as const) expect(sanitizeUploadName(raw)).toBe(expected)
    expect(sanitizeUploadName("x".repeat(300) + ".png").length).toBe(120)
    expect(pastedPathsText(["/tmp/a b.png", "/tmp/c'd.png"])).toBe(`'/tmp/a b.png' '/tmp/c'\\''d.png'`)

    const root = mkdtempSync(join(tmpdir(), "uploads-"))
    try {
      const store = new UploadStore(root, 7)
      expect(store.store({ id: "a", name: "shot.png", mime: "image/png", data: new Uint8Array([1, 2, 3]) })).toEqual({ uploaded: { id: "a", path: join(root, "7", "shot.png") } })
      expect(statSync(join(root, "7")).mode & 0o777).toBe(0o700)
      expect([...readFileSync(join(root, "7", "shot.png"))]).toEqual([1, 2, 3])
      expect(store.store({ id: "b", name: "shot.png", mime: "", data: new Uint8Array([4]) })).toEqual({ uploaded: { id: "b", path: join(root, "7", "2-shot.png") } })
      // A planted (dangling) symlink is refused, not followed.
      symlinkSync(join(root, "outside"), join(root, "7", "link.png"))
      expect(store.store({ id: "l", name: "link.png", mime: "", data: new Uint8Array([5]) })).toMatchObject({ uploadFailed: { id: "l" } })
      expect(existsSync(join(root, "outside"))).toBe(false)
      expect(store.store({ id: "c", name: "big.bin", mime: "", data: new Uint8Array(maxUploadBytes + 1) })).toEqual({ uploadFailed: { id: "c", reason: "larger than 20 MiB" } })
      expect(store.store({ id: "d", name: "empty", mime: "", data: new Uint8Array() })).toEqual({ uploadFailed: { id: "d", reason: "empty file" } })
      for (let n = 2; n < maxUploadsPerConnection; n++) store.store({ id: `x${n}`, name: "f", mime: "", data: new Uint8Array([n]) })
      expect(store.store({ id: "over", name: "f", mime: "", data: new Uint8Array([1]) })).toEqual({ uploadFailed: { id: "over", reason: `at most ${maxUploadsPerConnection} files per tab` } })
      store.clear()
      expect(existsSync(join(root, "7"))).toBe(false)
    } finally { rmSync(root, { recursive: true, force: true }) }
  })

  test("uploads refuse missing, shared, or symlinked roots and preexisting connection directories", () => {
    const tmp = mkdtempSync(join(tmpdir(), "uploads-"))
    try {
      for (const replacement of ["missing", "shared", "symlink"] as const) {
        const root = join(tmp, `root-${replacement}`)
        mkdirSync(root, { mode: 0o700 })
        const store = new UploadStore(root, 1)
        rmSync(root, { recursive: true })
        if (replacement === "shared") {
          mkdirSync(root)
          chmodSync(root, 0o770)
        } else if (replacement === "symlink") {
          const target = join(tmp, `target-${replacement}`)
          mkdirSync(target, { mode: 0o700 })
          symlinkSync(target, root)
        }
        expect(store.store({ id: "a", name: "notes.txt", mime: "", data: new Uint8Array([1]) }))
          .toMatchObject({ uploadFailed: { id: "a" } })
        expect(existsSync(join(root, "1"))).toBe(false)
      }

      const preRoot = join(tmp, "preexisting"), dir = join(preRoot, "1")
      mkdirSync(dir, { recursive: true, mode: 0o700 })
      chmodSync(preRoot, 0o700)
      const preStore = new UploadStore(preRoot, 1)
      expect(preStore.store({ id: "a", name: "notes.txt", mime: "", data: new Uint8Array([1]) }))
        .toMatchObject({ uploadFailed: { id: "a" } })
      preStore.clear()
      expect(existsSync(dir)).toBe(true)
      expect(existsSync(join(dir, "notes.txt"))).toBe(false)
    } finally { rmSync(tmp, { recursive: true, force: true }) }
  })

  test("CLI parseArgs and entrypoint startup URL, SIGTERM cleanup, and exit 2 on bad args", async () => {
    expect(parseArgs(["--help"])).toBeNull()
    expect(parseArgs(["-h"])).toBeNull()
    expect(parseArgs(["--host", "0.0.0.0", "--port", "0", "--cwd", "/tmp", "--shift-enter-lf", "--", "sh", "-c", "true"])).toEqual({
      hostname: "0.0.0.0", port: 0, cwd: resolve("/tmp"), shiftEnterLf: true, command: ["sh", "-c", "true"],
    })
    for (const bad of [[], ["--port", "abc", "--", "true"], ["--bogus", "--", "true"], ["--host"]]) {
      expect(() => parseArgs(bad)).toThrow()
    }

    const badProc = Bun.spawn([process.execPath, join(pkgRoot, "src/main.ts"), "--bogus"], { stdout: "pipe", stderr: "pipe" })
    const proc = Bun.spawn([process.execPath, join(pkgRoot, "src/main.ts"), "--port", "0", "--", "sh", "-c", "true"], { stdout: "pipe", stderr: "pipe" })
    await Promise.all([
      (async () => {
        expect(await badProc.exited).toBe(2)
        expect(await new Response(badProc.stderr).text()).toContain("Usage:")
      })(),
      (async () => {
        const reader = proc.stdout.getReader()
        const line = new TextDecoder().decode((await reader.read()).value ?? new Uint8Array())
        reader.releaseLock()
        expect(line).toMatch(/^hya-tui-web listening on http:\/\/127\.0\.0\.1:\d+\/\n$/)
        proc.kill("SIGTERM")
        expect(await proc.exited).toBe(0)
      })(),
    ])
  })

  test("host HTTP routes: page, /input-config shiftEnterLf toggle, 404, and cross-origin 403", async () => {
    host = startHost({ command: ["sh", "-c", "true"], port: 0 })
    const pageRes = await fetch(host.url)
    expect(pageRes.status).toBe(200)
    expect(await pageRes.text()).toContain('<div id="terminal"')
    expect(await (await fetch(`${host.url}input-config`)).json()).toEqual({ shiftEnterLf: false })
    expect((await fetch(`${host.url}missing`)).status).toBe(404)
    expect((await fetch(`${host.url}pty`, {
      headers: { upgrade: "websocket", connection: "upgrade", origin: "https://evil.example", "sec-websocket-key": "dGhlIHNhbXBsZSBub25jZQ==", "sec-websocket-version": "13" },
    })).status).toBe(403)
    // Host allow-list and strict Origin: a DNS-rebound name (Origin == Host) and a missing Origin cannot open /pty.
    const port = new URL(host.url).port
    const rebound = `attacker.example:${port}`
    expect(await rawStatus(host.url, "/pty", { Host: rebound, Origin: `http://${rebound}`, ...wsUpgrade })).toBe(403)
    expect(await rawStatus(host.url, "/pty", { Host: `127.0.0.1:${port}`, ...wsUpgrade })).toBe(403)
    expect(await rawStatus(host.url, "/input-config", { Host: rebound, Origin: `http://${rebound}` })).toBe(403)
    expect(await rawStatus(host.url, "/input-config", { Host: `127.0.0.1:${port}`, Origin: "http://evil.example" })).toBe(403)
    expect(await rawStatus(host.url, "/input-config", { Host: `localhost:${port}` })).toBe(200)
    for (const name of ["127.0.0.1", "localhost", "[::1]"]) {
      expect(await rawStatus(host.url, "/pty", { Host: `${name}:${port}`, Origin: `http://${name}:${port}`, ...wsUpgrade })).toBe(101)
    }
    await host.stop()

    host = startHost({ command: ["sh", "-c", "true"], port: 0, shiftEnterLf: true })
    expect(await (await fetch(`${host.url}input-config`)).json()).toEqual({ shiftEnterLf: true })
    await host.stop()
    host = undefined

    const distDir = mkdtempSync(join(tmpdir(), "tui-web-dist-"))
    try {
      const built = await Bun.build({
        entrypoints: [join(pkgRoot, "web/index.html")],
        outdir: distDir,
        minify: true,
        target: "browser",
      })
      expect(built.success).toBe(true)
      host = startHost({ command: ["sh", "-c", "true"], port: 0, staticDir: distDir })
      const htmlRes = await fetch(host.url)
      expect(htmlRes.status).toBe(200)
      expect(htmlRes.headers.get("content-type")).toContain("text/html")
      const html = await htmlRes.text()
      expect(html).toContain('<div id="terminal">')
      const jsRef = /src="\.\/([^"]+\.js)"/.exec(html)?.[1]
      const cssRef = /href="\.\/([^"]+\.css)"/.exec(html)?.[1]
      expect(jsRef).toBeTruthy()
      expect(cssRef).toBeTruthy()
      const jsRes = await fetch(`${host.url}${jsRef}`)
      expect(jsRes.status).toBe(200)
      expect(jsRes.headers.get("content-type")).toContain("javascript")
      expect((await jsRes.text()).length).toBeGreaterThan(1000)
      const cssRes = await fetch(`${host.url}${cssRef}`)
      expect(cssRes.status).toBe(200)
      expect(cssRes.headers.get("content-type")).toContain("text/css")
      expect((await fetch(`${host.url}missing`)).status).toBe(404)
      expect(await rawStatus(host.url, "/", { Host: `attacker.example:${new URL(host.url).port}` })).toBe(403)
    } finally {
      await host?.stop()
      host = undefined
      rmSync(distDir, { recursive: true, force: true })
    }
  })

  test("host PTY lifecycle: sized real PTY, exit code, input, resize, and ping/pong", async () => {
    host = startHost({ command: ["sh", "-c", "test -t 0 && echo tty; stty size; read line; stty size; echo got:$line; exit 3"], port: 0 })
    const ws = ptySocket(host, "cols=91&rows=17")
    const state = collect(ws)
    await new Promise((r) => ws.addEventListener("open", r))
    ws.send(encodeClientFrame({ ping: true }))
    await until(() => state.text.includes("17 91") && state.frames.some((f) => "pong" in f))
    ws.send(encodeClientFrame({ resize: { cols: 132, rows: 43 } }))
    ws.send(encodeClientFrame({ input: new TextEncoder().encode("hello\r") }))
    await until(() => state.exit !== null)
    expect(state.text).toContain("tty")
    expect(state.text).toContain("43 132")
    expect(state.text).toContain("got:hello")
    expect(state.exit).toBe(3)
  })

  test("host uploads: stores upload frame in a private per-host root, replies with path, and clears on close and stop", async () => {
    const upload = async (h: Host) => {
      const ws = ptySocket(h, "cols=80&rows=24")
      const state = collect(ws)
      await new Promise((r) => ws.addEventListener("open", r))
      ws.send(encodeClientFrame({ upload: { id: "u1", name: "drop me.txt", mime: "text/plain", data: new TextEncoder().encode("hi\n") } }))
      await until(() => state.frames.some((f) => "uploaded" in f || "uploadFailed" in f))
      const answer = state.frames.find((f) => "uploaded" in f || "uploadFailed" in f)
      if (!answer || !("uploaded" in answer)) throw new Error(`no upload answer: ${JSON.stringify(state.frames)}`)
      expect(answer.uploaded.id).toBe("u1")
      expect(readFileSync(answer.uploaded.path, "utf8")).toBe("hi\n")
      return { ws, path: answer.uploaded.path, root: dirname(dirname(answer.uploaded.path)) }
    }
    host = startHost({ command: ["sh", "-c", "sleep 30"], port: 0 })
    const first = await upload(host)
    // A fresh mkdtemp root, not a predictable per-pid path in shared /tmp.
    expect(dirname(first.root)).toBe(tmpdir())
    expect(first.root).toMatch(/\/hya-tui-web-[^/]{6}$/)
    const st = statSync(first.root)
    expect(st.mode & 0o777).toBe(0o700)
    expect(st.uid).toBe(process.getuid!())
    const other = startHost({ command: ["sh", "-c", "sleep 30"], port: 0 })
    try { expect((await upload(other)).root).not.toBe(first.root) } finally { await other.stop() }
    first.ws.close()
    await until(() => !existsSync(first.path))
    await host.stop()
    host = undefined
    expect(existsSync(first.root)).toBe(false)
  })

  test("host uploads: rechecks root permissions and skips cleanup if the root is shared", async () => {
    host = startHost({ command: ["cat"], port: 0 })
    const ws = ptySocket(host, "cols=80&rows=24")
    const state = collect(ws)
    const upload = { id: "a", name: "notes.txt", mime: "", data: new Uint8Array([1]) }
    await new Promise((r) => ws.addEventListener("open", r))
    ws.send(encodeClientFrame({ upload }))
    await until(() => state.frames.some((f) => "uploaded" in f))
    const first = state.frames.find((f) => "uploaded" in f)!
    const path = first.uploaded.path
    const root = dirname(dirname(path))
    try {
      chmodSync(root, 0o770)
      ws.send(encodeClientFrame({ upload: { ...upload, id: "b" } }))
      await until(() => state.frames.some((f) => ("uploaded" in f && f.uploaded.id === "b") || "uploadFailed" in f))
      expect(state.frames).toContainEqual({
        uploadFailed: { id: "b", reason: "could not store it: the upload directory is no longer private" },
      })
      await host.stop()
      host = undefined
      expect(existsSync(path)).toBe(true)
    } finally { rmSync(root, { recursive: true, force: true }) }
  })

  test("host reports a failed spawn to the client and closes with 1011", async () => {
    const cwd = join(tmpdir(), `hya-missing-cwd-${process.pid}-${Date.now()}`)
    host = startHost({ command: ["sh", "-c", "true"], cwd, port: 0 })
    const ws = ptySocket(host, "cols=80&rows=24")
    const state = collect(ws)
    const code = await new Promise<number>((r) => ws.addEventListener("close", (e) => r(e.code)))
    expect(code).toBe(1011)
    expect(state.text).toContain("hya-tui-web: could not start sh: ")
    expect(state.text).toContain("ENOENT")
  })

  test("host stop() kills PTY processes that ignore SIGHUP after stopGraceMs", async () => {
    host = startHost({ command: ["sh", "-c", "trap '' HUP; echo pid:$$; while :; do sleep 1; done"], port: 0, stopGraceMs: 100 })
    const ws = ptySocket(host, "cols=80&rows=24")
    const state = collect(ws)
    await until(() => /pid:\d+/.test(state.text))
    const pid = Number(/pid:(\d+)/.exec(state.text)![1])
    const alive = () => { try { process.kill(pid, 0); return true } catch { return false } }
    expect(alive()).toBe(true)
    await host.stop()
    host = undefined
    expect(alive()).toBe(false)
  })

  test("closing a tab kills its PTY process group after stopGraceMs when the child ignores SIGHUP", async () => {
    host = startHost({ command: ["sh", "-c", "trap '' HUP; echo pid:$$; while :; do sleep 1; done"], port: 0, stopGraceMs: 100 })
    const ws = ptySocket(host, "cols=80&rows=24")
    const state = collect(ws)
    await until(() => /pid:\d+/.test(state.text))
    const pid = Number(/pid:(\d+)/.exec(state.text)![1])
    const alive = () => { try { process.kill(pid, 0); return true } catch { return false } }
    ws.close()
    await until(() => !alive(), 2000)
  })

  test("PtyOutputQueue enforces pending byte cap, flushes in bounded slices, and closes saturated slow clients", () => {
    const sentSlices: Uint8Array[] = []
    let buffered = 0
    let closedWith: { code?: number; reason?: string } | undefined
    let overflows = 0
    const socket: OutputSocket = {
      get readyState() { return closedWith ? WebSocket.CLOSED : WebSocket.OPEN },
      getBufferedAmount: () => buffered,
      send(frame) {
        const parsed = decodeServerFrame(String(frame))
        if (parsed && "output" in parsed) sentSlices.push(parsed.output)
        return String(frame).length
      },
      close(code, reason) { closedWith = { code, reason } },
    }

    const q = new PtyOutputQueue(socket, {
      maxPendingBytes: 16 * 1024,
      maxSliceBytes: 4 * 1024,
      backpressureBytes: 8 * 1024,
      batchMs: 50,
      onOverflow: () => { overflows += 1 },
    })

    // 1. Backpressure defers flushing while staying under maxPendingBytes, then drain() flushes in <= 4 KiB slices.
    buffered = 16 * 1024
    const input = new Uint8Array(10 * 1024)
    for (let i = 0; i < input.length; i++) input[i] = i & 0xff
    expect(q.enqueue(input.subarray(0, 5 * 1024))).toBe(true)
    expect(q.enqueue(input.subarray(5 * 1024))).toBe(true)
    expect(sentSlices.length).toBe(0)
    expect(q.pendingBytes).toBe(10 * 1024)

    buffered = 0
    q.drain()
    expect(q.pendingBytes).toBe(0)
    expect(sentSlices.length).toBe(3)
    expect(sentSlices.every((s) => s.byteLength <= 4 * 1024)).toBe(true)
    const reassembled = Buffer.concat(sentSlices)
    expect(reassembled.equals(Buffer.from(input))).toBe(true)
    expect(closedWith).toBeUndefined()

    // 2. Sustained backpressure past maxPendingBytes closes slow client, frees queue, and invokes onOverflow.
    buffered = 16 * 1024
    expect(q.enqueue(new Uint8Array(8 * 1024))).toBe(true)
    expect(q.enqueue(new Uint8Array(8 * 1024))).toBe(true)
    expect(q.pendingBytes).toBe(16 * 1024)
    expect(q.enqueue(new Uint8Array(1))).toBe(false)
    expect(q.isClosed).toBe(true)
    expect(q.pendingBytes).toBe(0)
    expect(overflows).toBe(1)
    expect(closedWith?.code).toBe(1008)
    expect(q.enqueue(new Uint8Array(16))).toBe(false)
  })

  test("PtyOutputQueue forced exit flush delivers 4 MiB of pending output at peak normal backpressure", () => {
    const input = Buffer.alloc(maxFlushSliceBytes + 4 * 1024 * 1024)
    for (let i = 0; i < input.length; i++) input[i] = i % 251
    const delivered: Buffer[] = []
    let buffered = wsBackpressureBytes
    let closeCode: number | undefined
    const socket: OutputSocket = {
      get readyState() { return closeCode === undefined ? WebSocket.OPEN : WebSocket.CLOSED },
      getBufferedAmount: () => buffered,
      send(frame) {
        const text = String(frame)
        delivered.push(Buffer.from(JSON.parse(text).output, "base64"))
        buffered += textFrameWireBytes(text)
        return -1
      },
      close(code) { closeCode = code },
    }
    const q = new PtyOutputQueue(socket)
    try {
      // The first full slice is sent at the normal threshold, overshooting by one frame.
      q.enqueue(input.subarray(0, maxFlushSliceBytes))
      // Misalign PTY chunks with the send slices so the flush must coalesce them.
      for (let off = maxFlushSliceBytes; off < input.length; off += 48 * 1024) {
        expect(q.enqueue(input.subarray(off, off + 48 * 1024))).toBe(true)
      }
      expect(q.pendingBytes).toBe(input.length - maxFlushSliceBytes)
      q.flush(true)
      const output = Buffer.concat(delivered)
      expect({ bytes: output.length, closeCode }).toEqual({ bytes: input.length, closeCode: undefined })
      expect(output.equals(input)).toBe(true)
      expect(q.pendingBytes).toBe(0)
    } finally { q.close() }
  })

  test("PtyOutputQueue forced flush rejects an over-budget socket with 1008", () => {
    // A 3-byte slice is 19 wire bytes. The budget fits one overshoot plus three
    // frames for the 7 pending bytes, on top of the 16-byte normal threshold.
    const forcedFlushLimit = 16 + 4 * 19
    let closeCode: number | undefined
    const q = new PtyOutputQueue({
      readyState: WebSocket.OPEN,
      getBufferedAmount: () => forcedFlushLimit + 1,
      send() { throw new Error("must not send above the forced flush limit") },
      close(code) { closeCode = code },
    }, { backpressureBytes: 16, maxPendingBytes: 7, maxSliceBytes: 3 })
    try {
      expect(q.enqueue(Uint8Array.of(1))).toBe(true)
      q.flush(true)
      expect(closeCode).toBe(1008)
      expect(q.pendingBytes).toBe(0)
    } finally { q.close() }
  })

  test("host sends a full pending queue and the exit frame before closing with 1000", async () => {
    const serve = Bun.serve
    const withBackpressure: typeof Bun.serve = (options) => {
      const handler = options.websocket!
      const open = handler.open!
      handler.open = (ws) => {
        // Keep I/O real while controlling buffer accounting independently of TCP timing.
        const fullSlice = encodeServerFrame({ output: new Uint8Array(maxFlushSliceBytes) })
        let buffered = wsBackpressureBytes + textFrameWireBytes(fullSlice)
        const send = ws.send.bind(ws)
        ws.getBufferedAmount = () => buffered
        ws.send = (frame, compress) => {
          if (buffered > handler.backpressureLimit!) return 0
          if (typeof frame !== "string") throw new Error("expected a text WebSocket frame")
          buffered += textFrameWireBytes(frame)
          return send(frame, compress)
        }
        open(ws)
      }
      return serve(options)
    }
    const serveSpy = spyOn(Bun, "serve").mockImplementationOnce(withBackpressure)
    const server = (() => {
      // Feed a single full-size binary block. Keep dd's transfer statistics out of the PTY.
      const command = ["sh", "-c", 'exec dd if=/dev/zero bs="$1" count=1 2>/dev/null', "emit", String(maxPendingOutputBytes)]
      try { return startHost({ command, port: 0 }) }
      finally { serveSpy.mockRestore() }
    })()
    const ws = ptySocket(server, "")
    try {
      let bytes = 0
      let exit: number | undefined
      let bytesAtExit: number | undefined
      ws.addEventListener("message", (event) => {
        const frame = JSON.parse(String(event.data))
        if ("output" in frame) bytes += Buffer.from(frame.output, "base64").length
        if ("exit" in frame) {
          exit = frame.exit
          bytesAtExit = bytes
        }
      })
      const closeCode = await new Promise<number>((done) => ws.addEventListener("close", (event) => done(event.code), { once: true }))
      expect({ bytes, bytesAtExit, exit, closeCode })
        .toEqual({ bytes: maxPendingOutputBytes, bytesAtExit: maxPendingOutputBytes, exit: 0, closeCode: 1000 })
    } finally {
      ws.close()
      await server.stop()
    }
  })

  test("PtyOutputQueue forced flush closes the socket with 1011 when the transport drops a send, and sends everything when it only reports backpressure", () => {
    // Bun send(): -1 = queued under backpressure, 0 = dropped (buffered amount above backpressureLimit).
    const run = (dropAbove: number) => {
      const delivered: number[] = []
      let buffered = 16, closeCode: number | undefined
      const socket: OutputSocket = {
        get readyState() { return closeCode === undefined ? WebSocket.OPEN : WebSocket.CLOSED },
        getBufferedAmount: () => buffered,
        send(frame) {
          if (buffered > dropAbove) return 0
          const parsed = decodeServerFrame(String(frame))
          if (parsed && "output" in parsed) delivered.push(...parsed.output)
          buffered += String(frame).length
          return -1
        },
        close(code) { closeCode = code },
      }
      const q = new PtyOutputQueue(socket, { backpressureBytes: 16, maxPendingBytes: 64, maxSliceBytes: 1 })
      q.enqueue(Uint8Array.of(1)); q.enqueue(Uint8Array.of(2)); q.enqueue(Uint8Array.of(3))
      expect({ delivered, pending: q.pendingBytes }).toEqual({ delivered: [1], pending: 2 })
      q.flush(true)
      return { delivered, pending: q.pendingBytes, closed: q.isClosed, closeCode }
    }
    expect(run(16)).toEqual({ delivered: [1], pending: 0, closed: true, closeCode: 1011 })
    expect(run(16 + 64 + 64)).toEqual({ delivered: [1, 2, 3], pending: 0, closed: false, closeCode: undefined })
  })

  test("host closes slow WebSocket client and terminates PTY when output queue saturates", async () => {
    const pidFile = join(tmpdir(), `hya-slow-pty-${Date.now()}-${Math.random().toString(16).slice(2)}.pid`)
    host = startHost({
      command: ["sh", "-c", `echo $$ > "${pidFile}"; exec yes "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"`],
      port: 0,
      wsBackpressureBytes: 16 * 1024,
      maxPendingOutputBytes: 64 * 1024,
      maxFlushSliceBytes: 16 * 1024,
    })
    const url = new URL(host.url)
    const key = Buffer.from("0123456789abcdef").toString("base64")
    const expectedAccept = createHash("sha1").update(`${key}258EAFA5-E914-47DA-95CA-C5AB0DC85B11`).digest("base64")

    const sock = createConnection({ host: url.hostname, port: Number(url.port) })
    let closed = false
    let pid = 0
    try {
      await new Promise<void>((resolveConn, rejectConn) => {
        let headerBuf = ""
        const onData = (chunk: Buffer) => {
          headerBuf += chunk.toString("latin1")
          if (!headerBuf.includes("\r\n\r\n")) return
          sock.off("data", onData)
          if (!headerBuf.includes("101") || !headerBuf.includes(expectedAccept)) {
            rejectConn(new Error(`unexpected handshake: ${headerBuf}`))
            return
          }
          // Stop reading from the TCP socket so server send buffer + output queue saturate.
          sock.pause()
          resolveConn()
        }
        sock.on("data", onData)
        sock.once("error", rejectConn)
        sock.write(
          `GET /pty?cols=80&rows=24 HTTP/1.1\r\n` +
          `Host: ${url.host}\r\n` +
          `Origin: ${url.origin}\r\n` +
          `Upgrade: websocket\r\n` +
          `Connection: Upgrade\r\n` +
          `Sec-WebSocket-Key: ${key}\r\n` +
          `Sec-WebSocket-Version: 13\r\n\r\n`,
        )
      })
      sock.on("close", () => { closed = true })
      sock.on("end", () => { closed = true })

      await until(() => existsSync(pidFile) && Number(readFileSync(pidFile, "utf8").trim()) > 0, 5000)
      pid = Number(readFileSync(pidFile, "utf8").trim())

      const alive = () => { try { process.kill(pid, 0); return true } catch { return false } }
      // Server must kill the PTY once pending output exceeds maxPendingOutputBytes instead of buffering unboundedly.
      await until(() => !alive(), 10_000)
      expect(alive()).toBe(false)
      // Resuming the paused socket observes the server-initiated close.
      sock.resume()
      await until(() => closed, 5000)
      expect(closed).toBe(true)
    } finally {
      sock.destroy()
      rmSync(pidFile, { force: true })
    }
  })
})
