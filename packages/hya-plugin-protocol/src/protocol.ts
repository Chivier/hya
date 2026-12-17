export const JSONRPC_VERSION = "2.0"
export const ERROR_CODES = { METHOD_NOT_FOUND: -32601, INVALID_PARAMS: -32602, INTERNAL_ERROR: -32603 } as const
export type JsonRpcRequest = { readonly jsonrpc: "2.0"; readonly id: number; readonly method: string; readonly params: unknown }
export type JsonRpcNotification = { readonly jsonrpc: "2.0"; readonly id?: undefined; readonly method: string; readonly params: unknown }
export type JsonRpcMessage = JsonRpcRequest | JsonRpcNotification
export type ParseRequestResult = { readonly ok: true; readonly request: JsonRpcMessage } | { readonly ok: false; readonly message: string }

const TOP_KEYS = new Set(["jsonrpc", "id", "method", "params"])
export const isRecord = (v: unknown): v is Record<string, unknown> => typeof v === "object" && v !== null && !Array.isArray(v)
export const isNonEmptyString = (v: unknown): v is string => typeof v === "string" && v.length > 0
export const errMsg = (e: unknown): string => (e instanceof Error ? e.message : String(e))

export function parseJsonRpcRequest(line: string): ParseRequestResult {
  let v: unknown
  try { v = JSON.parse(line) } catch (e) { if (e instanceof Error) return { ok: false, message: e.message }; throw e }
  if (!isRecord(v)) return { ok: false, message: "request must be a JSON object" }
  const bad = Object.keys(v).find((k) => !TOP_KEYS.has(k))
  if (bad !== undefined) return { ok: false, message: `unknown request field: ${bad}` }
  if (v.jsonrpc !== JSONRPC_VERSION) return { ok: false, message: 'jsonrpc must be "2.0"' }
  if (!isNonEmptyString(v.method)) return { ok: false, message: "method must be a non-empty string" }
  const params = v.params === undefined ? {} : v.params
  if (v.id === undefined) return { ok: true, request: { jsonrpc: JSONRPC_VERSION, method: v.method, params } }
  if (typeof v.id !== "number" || !Number.isInteger(v.id) || v.id < 0) return { ok: false, message: "id must be a non-negative integer" }
  return { ok: true, request: { jsonrpc: JSONRPC_VERSION, id: v.id, method: v.method, params } }
}

export const okResponse = (id: number, result: unknown): string => `${JSON.stringify({ jsonrpc: JSONRPC_VERSION, id, result })}\n`
export const errorResponse = (id: number, code: number, message: string): string => `${JSON.stringify({ jsonrpc: JSONRPC_VERSION, id, error: { code, message } })}\n`
