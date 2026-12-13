import { appendFileSync, closeSync, constants as fsConstants, openSync, readFileSync, rmSync, writeFileSync, writeSync } from "node:fs"
import { constants } from "node:os"

export function startupMark(mark: string, detail?: string): void {
  const path = process.env.HYA_STARTUP_TRACE_FILE
  if (!path) return
  const wall_ms = performance.timeOrigin + performance.now()
  try { appendFileSync(path, `${JSON.stringify({ hya_startup: true, mark, wall_ms, pid: process.pid, ...(detail ? { detail } : {}) })}\n`) } catch {}
}

export const supervisedEnv = "HYA_TUI_SUPERVISED", reloadExitCode = 75, reloadFileEnv = "HYA_TUI_RELOAD_FILE", exitFileEnv = "HYA_TUI_EXIT_FILE", supervisorEnv = "HYA_TUI_SUPERVISOR", reloadStateEnv = "HYA_TUI_RELOAD"
export type ReloadReason = "reload" | "update" | "restart"
export interface Draft { text: string; cursor: number }
export interface ReloadRequest { argv: string[]; draft?: Draft; reason?: ReloadReason }
export interface ReloadState { draft?: Draft; reason?: ReloadReason }
export interface Supervision { file: string; parent: number }
export type ExitHintMode = "archive" | "background" | "signal"
export interface ExitMetadata { session_id?: string; resumable: boolean; exit_mode: ExitHintMode }
const isDraft = (v: unknown): v is Draft => typeof v === "object" && v !== null && typeof (v as Draft).text === "string" && typeof (v as Draft).cursor === "number"
const isReloadReason = (v: unknown): v is ReloadReason => v === "reload" || v === "update" || v === "restart"

export function reloadArguments(argv: readonly string[], next: { session?: string; server?: string; dropServer?: boolean }): string[] {
  const out: string[] = []
  for (let i = 0; i < argv.length; i++) {
    const a = argv[i]!, v = argv[i + 1]
    if (a === "--continue" || a === "-c") continue
    if (a === "--session" || a === "-s") { i++; continue }
    if (a === "--resume") { if (v !== undefined && !v.startsWith("-")) i++; continue }
    if (a === "--server-ready-file" && v !== undefined) { if (!next.dropServer && next.server) out.push("--server", next.server); i++; continue }
    if (a === "--server" && v !== undefined) { if (!next.dropServer) out.push(a, next.server ?? v); i++; continue }
    out.push(a)
  }
  if (next.session) out.push("--session", next.session)
  return out
}
export const requestReload = (file: string, req: ReloadRequest) => writeFileSync(file, JSON.stringify(req), { mode: 0o600 })
export const parseReloadRequest = (text: string): ReloadRequest | undefined => { try { const v = JSON.parse(text) as Partial<ReloadRequest>; return Array.isArray(v.argv) && v.argv.every((a) => typeof a === "string") ? { argv: v.argv, ...(isDraft(v.draft) ? { draft: v.draft } : {}), ...(isReloadReason(v.reason) ? { reason: v.reason } : {}) } : undefined } catch { return undefined } }
export const takeSupervision = (env: Record<string, string | undefined>): Supervision | undefined => { const file = env[reloadFileEnv], parent = Number(env[supervisorEnv]); delete env[reloadFileEnv]; delete env[supervisorEnv]; delete env[supervisedEnv]; return file && Number.isInteger(parent) && parent > 0 ? { file, parent } : undefined }
export const takeExitFile = (env: Record<string, string | undefined>): string | undefined => { const file = env[exitFileEnv]; delete env[exitFileEnv]; return file?.trim() ? file : undefined }
export function writeExitMetadata(file: string, meta: ExitMetadata): void {
  const flags = fsConstants.O_WRONLY | fsConstants.O_CREAT | fsConstants.O_EXCL | (fsConstants.O_NOFOLLOW ?? 0)
  const fd = openSync(file, flags, 0o600)
  try {
    const buf = Buffer.from(JSON.stringify(meta), "utf8")
    let offset = 0
    while (offset < buf.length) {
      offset += writeSync(fd, buf, offset, buf.length - offset)
    }
  } finally {
    closeSync(fd)
  }
}
export const parseExitMetadata = (text: string): ExitMetadata | undefined => {
  try {
    const v = JSON.parse(text) as Partial<ExitMetadata>
    if (typeof v.resumable !== "boolean") return undefined
    if (v.exit_mode !== "archive" && v.exit_mode !== "background" && v.exit_mode !== "signal") return undefined
    if (v.session_id !== undefined && v.session_id !== null && typeof v.session_id !== "string") return undefined
    return { ...(typeof v.session_id === "string" && v.session_id ? { session_id: v.session_id } : {}), resumable: v.resumable, exit_mode: v.exit_mode }
  } catch { return undefined }
}
export const takeReloadState = (env: Record<string, string | undefined>): ReloadState | undefined => { const raw = env[reloadStateEnv]; delete env[reloadStateEnv]; if (raw === undefined) return undefined; try { const v = JSON.parse(raw) as ReloadState; return typeof v === "object" && v !== null ? { ...(isDraft(v.draft) ? { draft: v.draft } : {}), ...(isReloadReason(v.reason) ? { reason: v.reason } : {}) } : undefined } catch { return undefined } }

type Env = Record<string, string | undefined>
export interface SupervisedChild { exited: Promise<number>; kill(signal: NodeJS.Signals): void }
const sigCode = (s: NodeJS.Signals) => 128 + (constants.signals[s] ?? 0)
const spawnApp = (cmd: string[], env: Env): SupervisedChild => { const c = Bun.spawn(cmd, { env, stdin: "inherit", stdout: "inherit", stderr: "inherit" }); return { exited: c.exited.then(() => c.signalCode ? sigCode(c.signalCode as NodeJS.Signals) : c.exitCode ?? 1), kill: (s) => { c.kill(s) } } }
const listen = (h: (s: NodeJS.Signals) => void) => { for (const s of ["SIGINT", "SIGTERM", "SIGHUP"] as NodeJS.Signals[]) process.on(s, () => h(s)) }
const takeReq = (file: string) => { let t: string; try { t = readFileSync(file, "utf8") } catch { return undefined }; rmSync(file, { force: true }); return parseReloadRequest(t) }
export async function supervise({ bun, entry, argv, env, file, spawn = spawnApp, onSignal = listen }: { bun: string; entry: string; argv: string[]; env: Env; file: string; spawn?: (cmd: string[], env: Env) => SupervisedChild; onSignal?: (h: (s: NodeJS.Signals) => void) => void }): Promise<number> {
  const base: Env = { ...env, [reloadFileEnv]: file, [supervisorEnv]: String(process.pid) }; delete base[reloadStateEnv]; delete base[exitFileEnv]
  let signalled: NodeJS.Signals | undefined, current = spawn([bun, "--config=/dev/null", entry, ...argv], base)
  onSignal((s) => { signalled ??= s; current.kill(s) })
  for (;;) {
    const code = await current.exited, req = code === reloadExitCode ? takeReq(file) : undefined
    if (!req || signalled) { rmSync(file, { force: true }); return signalled ? sigCode(signalled) : code }
    const nextState: ReloadState = { ...(req.draft ? { draft: req.draft } : {}), ...(req.reason ? { reason: req.reason } : {}) }
    current = spawn([bun, "--config=/dev/null", entry, ...req.argv], { ...base, [reloadStateEnv]: JSON.stringify(nextState) })
  }
}
