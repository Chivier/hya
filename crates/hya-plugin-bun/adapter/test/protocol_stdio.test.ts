import { afterEach, expect, test } from "bun:test"
import { writeFile } from "node:fs/promises"
import path from "node:path"
import { Writable } from "node:stream"
import { runAdapter } from "../src/main"
import { ERROR_CODES, errorResponse, okResponse, parseJsonRpcRequest } from "../src/protocol"
import { MAX_IN_FLIGHT, MAX_LINE_BYTES, readLines, runStdio, writeWithDrain } from "../src/stdio"
import { HOOK_NAMES, isHookParams, isWireCompletionRequest } from "../src/wire.gen"
import { cleanupTempDirs, initializeRequest, makeTempDir, shutdownRequest } from "./helpers"

afterEach(cleanupTempDirs)

function deferred() {
  let resolve!: () => void
  const promise = new Promise<void>((done) => { resolve = done })
  return { promise, resolve }
}

function fixture() {
  let ctrl!: ReadableStreamDefaultController<Uint8Array>
  const input = new ReadableStream<Uint8Array>({ start(c) { ctrl = c } })
  const responses: { id: number; result?: unknown; error?: { code: number; message?: string } }[] = []
  const errors: string[] = []
  const enc = new TextEncoder()
  return {
    input, responses, errors,
    stdout: { write: (line: string) => { responses.push(JSON.parse(line)) } },
    stderr: { write: (line: string) => { errors.push(line) } },
    send: (id: number | undefined, method: string) => ctrl.enqueue(enc.encode(JSON.stringify({ jsonrpc: "2.0", id, method, params: {} }) + "\n")),
    sendRaw: (line: string) => ctrl.enqueue(enc.encode(line)),
    close: () => ctrl.close(),
  }
}

test("parseJsonRpcRequest and response serialization cover requests, notifications, and malformed inputs", () => {
  const req = parseJsonRpcRequest('{"jsonrpc":"2.0","id":42,"method":"initialize","params":{"protocol_version":1}}')
  expect(req.ok && req.request.id === 42 && req.request.method === "initialize").toBe(true)
  const note = parseJsonRpcRequest('{"jsonrpc":"2.0","method":"event","params":{"envelope":{"seq":1}}}')
  expect(note.ok && note.request.id === undefined && note.request.method === "event").toBe(true)
  for (const bad of [
    "{not-json", '{"jsonrpc":"1.0","id":1,"method":"x"}', '{"jsonrpc":"2.0","id":-1,"method":"x"}',
    '{"jsonrpc":"2.0","id":1.5,"method":"x"}', '{"jsonrpc":"2.0","id":1,"method":""}',
    '{"jsonrpc":"2.0","id":1,"method":"x","extra":1}', '["jsonrpc"]',
  ]) {
    const res = parseJsonRpcRequest(bad)
    expect(res.ok).toBe(false)
    if (!res.ok) expect(res.message.length).toBeGreaterThan(0)
  }
  expect(okResponse(7, { ready: true })).toBe('{"jsonrpc":"2.0","id":7,"result":{"ready":true}}\n')
  expect(errorResponse(8, ERROR_CODES.METHOD_NOT_FOUND, "missing")).toBe('{"jsonrpc":"2.0","id":8,"error":{"code":-32601,"message":"missing"}}\n')
})

test("wire guards accept Rust golden payloads, explicit nulls, and reject invalid nested fields", async () => {
  const fixtures = await Bun.file(new URL("../../../../tests/fixtures/hook-wire.json", import.meta.url)).json()
  expect(Object.keys(fixtures).sort()).toEqual([...HOOK_NAMES].sort())
  for (const name of HOOK_NAMES) {
    for (const params of [fixtures[name].params, ...(fixtures[name].other_params ?? [])]) {
      const before = JSON.stringify(params)
      expect(isHookParams(name, params)).toBe(true)
      expect(JSON.stringify(params)).toBe(before)
    }
  }
  expect(isHookParams("tool.execute.before", { session: "s", message: "m", call: "c", tool: "echo" })).toBe(false)
  expect(isHookParams("permission.ask", { action: "read", resource: { type: "path" } })).toBe(false)
  expect(isHookParams("compaction.before", { session: "s", trigger: "overflow", messages_token_estimate: 10 })).toBe(false)
  expect(isWireCompletionRequest({ model: "dev/echo", messages: [], tools: [], extra: { "x-test": 5 } })).toBe(false)
  expect(isWireCompletionRequest({ model: "dev/echo", messages: [], tools: [], system: null })).toBe(true)
})

test("initialization barrier, retry on response or throw, and shutdown drain", async () => {
  const f = fixture(), init = deferred(), entered = deferred(), held = deferred(), obs = deferred(), quick = deferred()
  const invoked: string[] = []
  const run1 = runStdio(f, async (req) => {
    invoked.push(req.method)
    if (req.method === "initialize") { entered.resolve(); await init.promise }
    if (req.method === "held") await held.promise
    if (req.method === "event") await obs.promise
    if (req.method === "quick") quick.resolve()
    return { response: req.id === undefined ? "" : okResponse(req.id, {}), ok: req.id !== undefined }
  })
  f.send(1, "initialize"); f.send(2, "held"); f.send(undefined, "event"); f.send(3, "quick"); f.send(4, "shutdown"); f.send(5, "after-shutdown")
  await entered.promise
  expect(invoked).not.toContain("held")
  init.resolve(); await quick.promise
  expect(invoked).not.toContain("shutdown"); expect(invoked).toContain("event")
  held.resolve(); obs.resolve(); f.close(); await run1
  expect(invoked).toEqual(["initialize", "held", "event", "quick", "shutdown"])
  expect(f.responses.map((r) => r.id)).toEqual([1, 3, 2, 4])

  for (const failure of ["response", "throw"] as const) {
    const g = fixture(), calls: string[] = []
    let attempts = 0
    const run2 = runStdio(g, async (req) => {
      calls.push(req.method)
      if (req.method === "initialize" && attempts++ === 0) {
        if (failure === "throw") throw new Error("initialize failed")
        return { response: errorResponse(req.id!, -32602, "initialize failed"), ok: false }
      }
      return { response: okResponse(req.id!, {}), ok: true }
    })
    g.send(1, "early"); g.send(undefined, "event"); g.send(2, "initialize"); g.send(3, "between"); g.send(undefined, "initialize"); g.send(4, "initialize"); g.send(5, "ready")
    g.close(); await run2
    expect(calls).toEqual(["initialize", "initialize", "ready"])
    expect(g.responses.filter((r) => r.error).map((r) => r.id)).toEqual([1, 2, 3])
    expect(g.errors).toHaveLength(2)
  }
})

test("oversized UTF-8 reply and CRLF byte cap return RPC errors and keep peers alive", async () => {
  const f = fixture()
  const run1 = runStdio(f, (req) => ({ response: okResponse(req.id!, req.method === "oversized" ? "é".repeat(530_000) : true), ok: true }))
  f.send(1, "initialize"); f.send(2, "oversized"); f.send(3, "peer"); f.send(4, "shutdown"); f.close(); await run1
  expect(f.responses.find((r) => r.id === 2)).toMatchObject({ error: { code: -32603, message: "frame exceeds 1048576 bytes" } })
  expect(f.responses.find((r) => r.id === 3)?.result).toBe(true)

  const g = fixture(), invoked: number[] = [], limit = 1024 * 1024
  const run2 = runStdio(g, (req) => { invoked.push(req.id!); return { response: okResponse(req.id!, true), ok: true } })
  const frame = (id: number, bytes: number) => { const j = JSON.stringify({ jsonrpc: "2.0", id, method: "ordinary", params: {} }); return j + " ".repeat(bytes - j.length - 2) + "\r\n" }
  g.send(1, "initialize"); g.sendRaw(frame(2, limit)); g.sendRaw(frame(3, limit + 1)); g.send(4, "ordinary"); g.close(); await run2
  expect(invoked).toEqual([1, 2, 4])
  expect(g.responses.find((r) => r.id === 3)).toMatchObject({ error: { code: -32603, message: "frame exceeds 1048576 bytes" } })
})

test("handler rejection isolates errors and concurrent tool calls complete out of order", async () => {
  const f = fixture()
  const run1 = runStdio(f, async (req) => { if (req.method === "fail") throw new Error("failed handler"); return { response: okResponse(req.id!, {}), ok: true } })
  f.send(0, "initialize"); f.send(1, "fail"); f.send(2, "quick"); f.close(); await run1
  expect(f.responses.find((r) => r.id === 1)?.error?.code).toBe(-32603)
  expect(f.responses.find((r) => r.id === 2)?.result).toEqual({})

  const root = await makeTempDir(), ext = path.join(root, "pending.ts"), held = deferred(), second = deferred()
  await writeFile(ext, `export default { id: "pending", server: async () => ({ tool: { held: { description: "held", execute: () => globalThis[${JSON.stringify(root)}] }, quick: { description: "quick", execute: () => "quick" } } }) }`)
  Object.assign(globalThis, { [root]: held.promise })
  let ctrl!: ReadableStreamDefaultController<Uint8Array>
  const input = new ReadableStream<Uint8Array>({ start(c) { ctrl = c } }), enc = new TextEncoder(), ids: number[] = []
  const send = (r: unknown) => ctrl.enqueue(enc.encode(JSON.stringify(r) + "\n"))
  const run2 = runAdapter({ input, version: "test", extensions: [ext], stderr: { write: () => {} }, stdout: { write: (l) => { const id = JSON.parse(l).id; ids.push(id); if (id === 3) second.resolve() } } })
  send(initializeRequest(1))
  send({ jsonrpc: "2.0", id: 2, method: "tool/call", params: { session: "s", call: "held", tool: "held", input: {} } })
  send({ jsonrpc: "2.0", id: 3, method: "tool/call", params: { session: "s", call: "quick", tool: "quick", input: {} } })
  let timer: ReturnType<typeof setTimeout> | undefined
  try {
    await Promise.race([second.promise, new Promise((_, rej) => { timer = setTimeout(() => rej(new Error("second call blocked")), 1000) })])
    expect(ids).toEqual([1, 3])
  } finally {
    clearTimeout(timer); held.resolve(); send(shutdownRequest(4)); ctrl.close(); await run2; Reflect.deleteProperty(globalThis, root)
  }
})

test("sustained input admits calls in wire order up to MAX_IN_FLIGHT and stops pulling", async () => {
  const count = 8192, enc = new TextEncoder(); let sent = 0
  const input = new ReadableStream<Uint8Array>({
    pull(c) {
      if (sent > count + 1) { c.close(); return }
      const method = sent === 0 ? "initialize" : sent <= count ? "tool/call" : "shutdown"
      c.enqueue(enc.encode(JSON.stringify({ jsonrpc: "2.0", id: sent++, method }) + "\n"))
    },
  })
  const full = deferred(); let batch = deferred(), active = 0, peak = 0
  const admitted: number[] = [], replies: string[] = []
  let shutdown: { active: number; written: number } | undefined
  const running = runStdio({ input, stdout: { write: (l) => { replies.push(l) } }, stderr: { write: (l) => { throw new Error(l) } } }, async (req) => {
    if (req.method === "tool/call") {
      admitted.push(req.id!); const entered = admitted.length; peak = Math.max(peak, ++active)
      if (entered === MAX_IN_FLIGHT) full.resolve()
      const held = batch
      if (entered > MAX_IN_FLIGHT && entered % MAX_IN_FLIGHT === 0) { batch = deferred(); held.resolve() }
      await held.promise; active--
    } else if (req.method === "shutdown") shutdown = { active, written: replies.length }
    return { response: okResponse(req.id!, {}), ok: true }
  })
  await full.promise; await new Promise<void>((r) => setImmediate(r))
  const paused = { active, sent }, held = batch; batch = deferred(); held.resolve(); await running
  expect(paused.active).toBe(MAX_IN_FLIGHT)
  expect(paused.sent).toBeLessThanOrEqual(MAX_IN_FLIGHT + 2)
  expect(admitted).toEqual(Array.from({ length: count }, (_, i) => i + 1))
  expect(peak).toBe(MAX_IN_FLIGHT)
  expect(shutdown).toEqual({ active: 0, written: count + 1 })
  expect(replies).toHaveLength(count + 2)
})

test("readLines preserves split UTF-8, CRLF, unterminated tail, and rejects over-cap lines before EOF", async () => {
  const enc = new TextEncoder()
  const split = new ReadableStream<Uint8Array>({ start(c) { for (const b of enc.encode("é\r\n\n尾")) c.enqueue(Uint8Array.of(b)); c.close() } })
  const lines = []; for await (const l of readLines(split)) lines.push(l)
  expect(lines).toEqual([{ line: "é", bytes: 4 }, { line: "", bytes: 1 }, { line: "尾", bytes: 3 }])

  const chunk = enc.encode("é".repeat(512 * 1024)); let pulls = 0
  const huge = new ReadableStream<Uint8Array>({ pull(c) { pulls++; c.enqueue(pulls <= 16 ? chunk : enc.encode("é")) } })
  await expect(readLines(huge).next()).rejects.toThrow(`line exceeds ${MAX_LINE_BYTES} bytes`)
  expect(pulls).toBeLessThanOrEqual(18); expect(huge.locked).toBe(false)
})

test("stdout drain holds admission slots and resumes input in order", async () => {
  const f = fixture(), writing = deferred(); let finish!: () => void
  const written: number[] = [], admitted: number[] = []
  const sink = new Writable({ highWaterMark: 1, write(line, _e, cb) { const { id } = JSON.parse(line.toString()); written.push(id); if (id !== 1) cb(); else { finish = cb; writing.resolve() } } })
  const running = runStdio({ ...f, stdout: { write: (l) => writeWithDrain(sink, l) } }, (req) => { admitted.push(req.id!); return { response: okResponse(req.id!, {}), ok: true } })
  f.send(0, "initialize"); for (let id = 1; id <= MAX_IN_FLIGHT + 1; id++) f.send(id, "tool/call"); f.send(MAX_IN_FLIGHT + 2, "shutdown"); f.close()
  await writing.promise; await new Promise<void>((r) => setImmediate(r))
  try { expect(admitted).toEqual(Array.from({ length: MAX_IN_FLIGHT + 1 }, (_, i) => i)); expect(written).toEqual([0, 1]) } finally { finish() }
  await running
  expect(written).toEqual(Array.from({ length: MAX_IN_FLIGHT + 3 }, (_, i) => i))
  for (const ev of ["drain", "error", "close"]) expect(sink.listenerCount(ev)).toBe(0)
})

test("stdout error and close reject the adapter while stdin is open", async () => {
  for (const ev of ["error", "close"] as const) {
    const f = fixture(), writing = deferred()
    const sink = new Writable({ highWaterMark: 1, write(line, _e, cb) { if (JSON.parse(line.toString()).id === 0) cb(); else writing.resolve() } })
    const running = runStdio({ ...f, stdout: { write: (l) => writeWithDrain(sink, l) } }, (req) => ({ response: okResponse(req.id!, {}), ok: true }))
    f.send(0, "initialize"); f.send(1, "tool/call"); await writing.promise
    const err = ev === "error" ? new Error("EPIPE") : undefined
    sink.destroy(err)
    await expect(running).rejects.toThrow(err?.message ?? "stdout closed before drain")
    for (const e of ["drain", "error", "close"]) expect(sink.listenerCount(e)).toBe(0)
    expect(f.input.locked).toBe(false)
  }
})
