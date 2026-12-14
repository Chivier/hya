import * as grpc from "@grpc/grpc-js"
import * as protoLoader from "@grpc/proto-loader"
import { existsSync, readdirSync } from "node:fs"
import { resolve } from "node:path"
import { HttpError, HyaClient, type StreamFrame } from "./client"
import { isJson, type JsonValue } from "./extensions/wire"
import catalog from "./operations.json"
import { isBundled, packageRoot } from "./packageRoot"

export interface GrpcOperation { service: string; method: string; request: Record<string, unknown>; streaming: boolean }
export interface GrpcWire { unary(s: string, m: string, r: Record<string, unknown>, sig?: AbortSignal): Promise<unknown>; stream(s: string, m: string, r: Record<string, unknown>, onFrame: (f: StreamFrame) => void | Promise<void>, sig: AbortSignal, onOpen?: () => void | Promise<void>): Promise<void>; close(): void }
type WireMethod = { path: string; requestSerialize(v: Record<string, unknown>): Buffer; responseDeserialize(b: Buffer): unknown; requestStream: boolean; responseStream: boolean }
type ProtoValue = { nullValue?: string; boolValue?: boolean; numberValue?: number; stringValue?: string; listValue?: { values?: ProtoValue[] }; structValue?: { fields?: Record<string, ProtoValue> } }

const camel = (s: string) => s.replace(/_([a-z])/g, (_, c: string) => c.toUpperCase())
const ops = catalog.map((d) => { const placeholders: string[] = [], parts = d.path.split("/").map((p) => p.startsWith("{") && p.endsWith("}") ? (placeholders.push(camel(p.slice(1, -1))), p === "{path}" ? "(.+)" : "([^/]+)") : p.replace(/[.*+?^${}()|[\]\\]/g, "\\$&")), [service = "", rpcMethod = ""] = d.operationId.split("."); return { httpMethod: d.method, pattern: new RegExp(`^${parts.join("/")}$`), placeholders, service, rpcMethod, streaming: d.streaming } })
const encodeJson = (v: JsonValue): ProtoValue => v === null ? { nullValue: "NULL_VALUE" } : typeof v === "boolean" ? { boolValue: v } : typeof v === "number" ? { numberValue: v } : typeof v === "string" ? { stringValue: v } : Array.isArray(v) ? { listValue: { values: v.map(encodeJson) } } : { structValue: { fields: Object.fromEntries(Object.entries(v).map(([k, x]) => [k, encodeJson(x)])) } }
const decodeJson = (v: ProtoValue): JsonValue => v.structValue ? Object.fromEntries(Object.entries(v.structValue.fields ?? {}).map(([k, x]) => [k, decodeJson(x)])) : v.listValue ? (v.listValue.values ?? []).map(decodeJson) : (v.boolValue ?? v.numberValue ?? v.stringValue ?? null)

export function resolveGrpcOperation(method: string, path: string, body: unknown, directory: string): GrpcOperation {
  if (!path.startsWith("/v2/") || path.startsWith("//")) throw new Error("API path must start with /v2/")
  const url = new URL(path, "http://hya.invalid"), upper = method.toUpperCase(), hit = ops.filter((r) => r.httpMethod === upper).map((r) => ({ r, seg: r.pattern.exec(url.pathname) })).find((x) => x.seg)
  if (!hit?.seg || !hit.r.service || !hit.r.rpcMethod) throw new Error(`No hya.v2 gRPC operation for ${upper} ${url.pathname}`)
  if (hit.r.service === "BundleApi" && hit.r.rpcMethod.startsWith("Invoke")) {
    const scoped = hit.r.rpcMethod === "InvokeSessionBundleApi", [, a, b, c] = hit.seg; if (body !== undefined && !isJson(body)) throw new Error("BundleApi request body must be JSON")
    const query: Record<string, string> = {}; for (const [k, v] of url.searchParams) query[k] = Object.hasOwn(query, k) ? `${query[k]},${v}` : v
    return { service: hit.r.service, method: hit.r.rpcMethod, streaming: false, request: { bundle: decodeURIComponent((scoped ? b : a)!), ...(scoped ? { session: decodeURIComponent(a!) } : {}), method: upper, path: `/${scoped ? c : b}`, query, ...(body === undefined ? {} : { body: encodeJson(body) }) } }
  }
  if (body !== undefined && (body === null || typeof body !== "object" || Array.isArray(body))) throw new Error("gRPC request body must be a JSON object")
  const request: Record<string, unknown> = { directory, ...(body as Record<string, unknown> | undefined) }
  for (const [k, v] of url.searchParams) { const fs = k.split(".").map(camel); let t = request; for (const f of fs.slice(0, -1)) { if (!t[f] || typeof t[f] !== "object" || Array.isArray(t[f])) t[f] = {}; t = t[f] as Record<string, unknown> }; t[fs.at(-1) ?? k] = v }
  hit.r.placeholders.forEach((f, i) => { request[f] = decodeURIComponent(hit.seg?.[i + 1] ?? "") })
  return { service: hit.r.service, method: hit.r.rpcMethod, request, streaming: hit.r.streaming }
}

export const resolveProtoRoot = (root = packageRoot, bundled = isBundled) => {
  const order = bundled ? ["dist/proto", "proto", "../../proto"] : ["../../proto", "proto", "dist/proto"]
  for (const rel of order) { const p = resolve(root, rel); if (existsSync(resolve(p, "hya/v2"))) return p }
  throw new Error(`hya/v2 proto directory not found relative to ${root}`)
}

class NativeGrpcWire implements GrpcWire {
  private readonly client: grpc.Client; private readonly defs: protoLoader.PackageDefinition
  constructor(endpoint: string) { const root = resolveProtoRoot(), dir = resolve(root, "hya/v2"); this.defs = protoLoader.loadSync(readdirSync(dir).filter((n) => n.endsWith(".proto")).map((n) => resolve(dir, n)), { includeDirs: [root], keepCase: false, longs: String, enums: String, defaults: false }); this.client = new grpc.Client(endpoint, grpc.credentials.createInsecure()) }
  private method(s: string, n: string): WireMethod { const m = (this.defs[`hya.v2.${s}`] as Record<string, WireMethod> | undefined)?.[n]; if (!m) throw new Error(`Unknown hya.v2 gRPC method ${s}.${n}`); return m }
  unary(s: string, n: string, req: Record<string, unknown>, sig?: AbortSignal): Promise<unknown> {
    const m = this.method(s, n); if (m.requestStream || m.responseStream) throw new Error(`${s}.${n} streams; use a live client`)
    return new Promise((res, rej) => { const call = this.client.makeUnaryRequest(m.path, m.requestSerialize, m.responseDeserialize, req, new grpc.Metadata(), (e, r) => { sig?.removeEventListener("abort", abort); e ? rej(e) : res(r) }), abort = () => call.cancel(); sig?.addEventListener("abort", abort, { once: true }); if (sig?.aborted) abort() })
  }
  stream(s: string, n: string, req: Record<string, unknown>, onFrame: (f: StreamFrame) => void | Promise<void>, sig: AbortSignal, onOpen?: () => void | Promise<void>): Promise<void> {
    const m = this.method(s, n); if (m.requestStream || !m.responseStream) throw new Error(`${s}.${n} is not a server stream`)
    return new Promise((res, rej) => {
      const call = this.client.makeServerStreamRequest(m.path, m.requestSerialize, m.responseDeserialize, req, new grpc.Metadata())
      let settled = false, opened = false, pending: Promise<void> | undefined
      const finish = (e?: unknown) => { if (settled) return; settled = true; sig.removeEventListener("abort", abort); e ? rej(e) : res() }, abort = () => call.cancel()
      const chainAsync = (fn: () => void | Promise<void>) => {
        call.pause()
        const next = (pending ?? Promise.resolve()).then(fn).then(() => { if (pending === next) { pending = undefined; if (!sig.aborted && !settled) call.resume() } })
        pending = next
        next.catch((e) => { call.cancel(); finish(e) })
      }
      const open = () => { if (!opened) { opened = true; if (!onOpen) return; try { const r = onOpen(); if (r && typeof (r as PromiseLike<void>).then === "function") chainAsync(() => r) } catch (e) { call.cancel(); finish(e) } } }
      sig.addEventListener("abort", abort, { once: true }); if (sig.aborted) abort()
      call.on("metadata", open)
      call.on("data", (f: StreamFrame) => {
        open()
        if (pending) { chainAsync(() => onFrame(f)); return }
        try { const r = onFrame(f); if (r && typeof (r as PromiseLike<void>).then === "function") chainAsync(() => r) } catch (e) { call.cancel(); finish(e) }
      })
      call.on("error", (e: grpc.ServiceError) => finish(sig.aborted && e.code === grpc.status.CANCELLED ? undefined : e))
      call.on("end", () => { if (pending) void pending.then(() => finish(), finish); else finish() })
    })
  }
  close() { this.client.close() }
}

const grpcStatus: Record<number, number> = { [grpc.status.INVALID_ARGUMENT]: 400, [grpc.status.NOT_FOUND]: 404, [grpc.status.PERMISSION_DENIED]: 403, [grpc.status.FAILED_PRECONDITION]: 409, [grpc.status.UNIMPLEMENTED]: 405, [grpc.status.RESOURCE_EXHAUSTED]: 429, [grpc.status.UNAVAILABLE]: 503 }
const wireStatus: Record<string, number> = { invalid_argument: 400, bundle_api_bad_request: 400, permission_denied: 403, not_found: 404, session_not_found: 404, bundle_api_not_found: 404, bundle_api_method_not_allowed: 405, session_busy: 409, failed_precondition: 409, conflict: 409, overloaded: 429, internal: 500, bundle_api_failed: 502, unavailable: 503 }

export class GrpcHyaClient extends HyaClient {
  private wire: GrpcWire; private endpoint: string; private readonly customWire: boolean; private readonly wireFactory: (endpoint: string) => GrpcWire; private direct = true
  constructor(endpoint: string, directory: string, wire?: GrpcWire | ((endpoint: string) => GrpcWire)) {
    super(`grpc://${endpoint}`, directory)
    this.endpoint = endpoint
    if (typeof wire === "function") { this.customWire = false; this.wireFactory = wire; this.wire = wire(endpoint) }
    else if (wire) { this.customWire = true; this.wireFactory = () => wire; this.wire = wire }
    else { this.customWire = false; this.wireFactory = (ep) => new NativeGrpcWire(ep); this.wire = this.wireFactory(endpoint) }
  }
  override setBaseUrl(baseUrl: string, token?: string, opts?: { forceReconnect?: boolean }) {
    const nextDirect = baseUrl.startsWith("grpc://")
    if (nextDirect) {
      const nextEndpoint = baseUrl.slice("grpc://".length).replace(/\/+$/, "")
      if (!this.customWire && (opts?.forceReconnect || nextEndpoint !== this.endpoint || !this.direct)) {
        this.wire.close()
        this.wire = this.wireFactory(nextEndpoint)
        this.endpoint = nextEndpoint
      }
    }
    this.direct = nextDirect
    super.setBaseUrl(baseUrl, token, opts)
  }
  override async request<T>(method: string, path: string, body?: unknown, signal?: AbortSignal): Promise<T> {
    if (!this.direct) return super.request(method, path, body, signal)
    const revision = this.backendRevision
    const op = resolveGrpcOperation(method, path, body, this.directory); if (op.streaming) throw new Error("This endpoint streams events; open a session to view its live updates")
    let res: unknown
    try { res = await this.wire.unary(op.service, op.method, op.request, signal) } catch (e) {
      const se = e as { code?: unknown; details?: unknown; metadata?: { get?: (k: string) => unknown[] } }; if (typeof se.code !== "number") throw e
      const first = se.metadata?.get?.("x-hya-error-code")?.[0], wc = typeof first === "string" && first ? first : first instanceof Uint8Array && first.length ? Buffer.from(first).toString("utf8") : undefined
      const status = (wc ? wireStatus[wc] : undefined) ?? grpcStatus[se.code] ?? 500, detail = String(se.details ?? e)
      throw new HttpError(status, method, path, wc ? `${wc}: ${detail}` : status === 404 && op.service === "BundleApi" && op.method === "InvokeGlobalBundleApi" ? `bundle_api_not_found: ${detail}` : detail)
    }
    this.checkBackend(revision)
    if (op.service !== "BundleApi" || !op.method.startsWith("Invoke")) return res as T
    const reply = res as { status: number; body?: ProtoValue }, val = reply.body ? decodeJson(reply.body) : undefined
    if (reply.status >= 200 && reply.status < 300) return val as T
    const err = (val as { error?: { code?: string; message?: string } } | undefined)?.error
    throw new HttpError(reply.status, method, path, err?.code ? `${err.code}: ${err.message ?? ""}` : `HTTP ${reply.status}`)
  }
  override streamSession(session: string, sinceSeq: string, onFrame: (f: StreamFrame) => void | Promise<void>, sig: AbortSignal, onOpen?: () => void | Promise<void>, desc = false) { return this.direct ? this.wire.stream("Events", "StreamSessionEvents", { session, sinceSeq, ...(desc ? { includeDescendants: true } : {}) }, onFrame, sig, onOpen) : super.streamSession(session, sinceSeq, onFrame, sig, onOpen, desc) }
  override streamGlobal(onFrame: (f: StreamFrame) => void | Promise<void>, sig: AbortSignal, onOpen?: () => void | Promise<void>) { return this.direct ? this.wire.stream("Events", "StreamGlobalEvents", { interactionsOnly: true }, onFrame, sig, onOpen) : super.streamGlobal(onFrame, sig, onOpen) }
  close() { this.wire.close() }
}
