/** Shared stdio transport. Release staging embeds it in each adapter. */
import { Buffer } from "node:buffer"
import type { Writable } from "node:stream"
import { HOOK_METHODS } from "./wire.gen"
import { ERROR_CODES, errMsg, errorResponse, isRecord, parseJsonRpcRequest, type JsonRpcMessage } from "./protocol"

export type TextSink = { readonly write: (data: string) => unknown }
export type HandledRequest = { readonly response: string; readonly ok: boolean }
export const MAX_IN_FLIGHT = 64, MAX_LINE_BYTES = 16 * 1024 * 1024
const DEFAULT_LINE_BYTES = 1024 * 1024

export function writeWithDrain(stdout: Writable, line: string): void | Promise<void> {
  if (stdout.destroyed || stdout.writableEnded) throw stdout.errored ?? new Error("adapter stdout closed")
  if (stdout.write(line)) return
  return new Promise((resolve, reject) => {
    const off = () => stdout.off("drain", ok).off("error", err).off("close", cls)
    const ok = () => { off(); resolve() }, err = (e: Error) => { off(); reject(e) }, cls = () => err(new Error("adapter stdout closed before drain"))
    stdout.once("drain", ok).once("error", err).once("close", cls)
  })
}

export async function* readLines(input: ReadableStream<Uint8Array>, signal?: AbortSignal): AsyncGenerator<{ line: string; bytes: number }> {
  const reader = input.getReader(), dec = new TextDecoder()
  let cancelled: Promise<void> | undefined, buf = "", bytes = 0
  const cancel = () => { cancelled = reader.cancel() }
  signal?.addEventListener("abort", cancel, { once: true })
  try {
    for (;;) {
      signal?.throwIfAborted()
      const { value: chunk, done } = await reader.read()
      signal?.throwIfAborted()
      if (done) break
      for (let i = 0; i < chunk.length;) {
        const nl = chunk.indexOf(10, i)
        bytes += (nl < 0 ? chunk.length : nl + 1) - i
        if (bytes > MAX_LINE_BYTES) throw new Error(`adapter stdin line exceeds ${MAX_LINE_BYTES} bytes`)
        if (nl < 0) { buf += dec.decode(chunk.subarray(i), { stream: true }); break }
        buf += dec.decode(chunk.subarray(i, nl + 1), { stream: true })
        yield { line: buf.slice(0, -1).replace(/\r$/, ""), bytes }
        bytes = 0; buf = ""; signal?.throwIfAborted(); i = nl + 1
      }
    }
    const tail = buf + dec.decode()
    if (tail) yield { line: tail.replace(/\r$/, ""), bytes }
  } finally {
    signal?.removeEventListener("abort", cancel)
    try { await (cancelled ?? reader.cancel()) } finally { reader.releaseLock() }
  }
}

export async function runStdio(
  options: { readonly input: ReadableStream<Uint8Array>; readonly stdout: TextSink; readonly stderr: TextSink },
  handle: (request: JsonRpcMessage) => HandledRequest | Promise<HandledRequest>,
): Promise<void> {
  const ac = new AbortController(), ids = new Set<number>()
  let active = 0, init = false, wake: (() => void) | undefined, out = Promise.resolve()
  const waitSlot = () => new Promise<void>((r) => { wake = r })
  const drain = async () => { while (active > 0) { ac.signal.throwIfAborted(); await waitSlot() } ac.signal.throwIfAborted() }
  const write = (s: string) => (out = out.then(async () => { if (s) await options.stdout.write(s) }))
  const over = (id: number, lim: number) => errorResponse(id, ERROR_CODES.INTERNAL_ERROR, `frame exceeds ${lim} bytes`)
  const dispatch = async (req: JsonRpcMessage, lim: number) => {
    let res: HandledRequest
    try { res = await handle(req) } catch (e) {
      if (req.id === undefined) { await options.stderr.write(`notification ${req.method}: ${errMsg(e)}\n`); return false }
      res = { response: errorResponse(req.id, ERROR_CODES.INTERNAL_ERROR, errMsg(e)), ok: false }
    }
    if (Buffer.byteLength(res.response) > lim) { if (req.id !== undefined) await write(over(req.id, lim)); return false }
    await write(res.response); return res.ok
  }
  for await (const { line, bytes } of readLines(options.input, ac.signal)) {
    if (!line) continue
    const parsed = parseJsonRpcRequest(line)
    if (!parsed.ok) { await options.stderr.write(`invalid JSON-RPC request: ${parsed.message}\n`); continue }
    const req = parsed.request, id = req.id, lim = req.method === HOOK_METHODS.ChatParams && isRecord(req.params) && req.params.scope === "full_history" ? MAX_LINE_BYTES : DEFAULT_LINE_BYTES
    if (bytes > lim) { if (id !== undefined) await write(over(id, lim)); continue }
    if (id !== undefined && req.method === "initialize") { init ? await write(errorResponse(id, ERROR_CODES.INVALID_PARAMS, "adapter already initialized")) : (init = await dispatch(req, lim)); continue }
    if (id !== undefined && req.method === "shutdown") { await drain(); await dispatch(req, lim); return }
    if (!init) { await (id === undefined ? options.stderr.write(`notification ${req.method}: adapter not initialized; ignored\n`) : write(errorResponse(id, ERROR_CODES.INVALID_PARAMS, "adapter not initialized"))); continue }
    if (id !== undefined && ids.has(id)) { await write(errorResponse(id, ERROR_CODES.INVALID_PARAMS, "duplicate active request id")); continue }
    if (id !== undefined) ids.add(id)
    active++
    void dispatch(req, lim).catch((e) => ac.abort(e)).finally(() => { active--; if (id !== undefined) ids.delete(id); wake?.(); wake = undefined })
    if (active === MAX_IN_FLIGHT) { await waitSlot(); ac.signal.throwIfAborted() }
  }
  await drain()
}
