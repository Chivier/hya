import { stripTerminalControls } from "../cli"
import { HttpError } from "../client"

export const errorLine = (error: unknown) => (error instanceof HttpError ? error.detail : error instanceof TypeError ? `unavailable: ${error.message}` : error instanceof Error ? error.message : String(error)).split(/\r?\n/).map((p) => stripTerminalControls(p).trim()).find(Boolean) ?? "unknown error"
export const errorText = (e: unknown) => e instanceof HttpError ? e.detail : e instanceof Error ? e.message : String(e)
