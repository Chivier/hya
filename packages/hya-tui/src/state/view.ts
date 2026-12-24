import type { SessionGrant } from "../client"

export type Tone = "fg" | "muted" | "add" | "remove" | "hunk" | "error"
export interface ToolLine { text: string; tone: Tone }

export type ViewKind = "providers" | "mcp" | "skills" | "bundles" | "agents" | "rules" | "diff" | "bus"
export interface ViewBusy { label: string; startedAt: number }
export interface ViewNotice { text: string; tone: "info" | "ok" | "error" }
export interface ListDetailRow { id: string; text: string; muted?: boolean; divider?: boolean; badge?: string }
export interface FormField { id: string; label: string; kind: "text" | "secret" | "choice" | "number"; value: string; masked?: number; options?: readonly { id: string; label: string; detail?: string }[]; optional?: boolean; placeholder?: string; initial?: string }
export interface FormState { kind: "addProvider" | "setKey" | "addModel" | "editModel" | "confirm"; title: string; fields: FormField[]; step: number; error?: string; provider?: string; model?: string; action?: "removeKey" | "deleteModel"; confirmText?: string; existing?: readonly string[] }
export interface ProviderTestResult { provider: string; model: string; ok?: boolean; text?: string; finishReason?: string; errorCode?: string; errorMessage?: string; latencyMs?: number | string }
export type BundlePopup = { kind: "install"; step: "path"; path: string; error?: string } | { kind: "install"; step: "target"; path: string; project: boolean } | { kind: "uninstall"; key: string; bundleId: string; project: boolean }
export interface DiffFile { path: string; additions: number; deletions: number; lines: ToolLine[] }
export interface ActiveView { kind: ViewKind; screen: "list" | "detail"; selected?: string; filter: string; filtering: boolean; busy?: ViewBusy; notice?: ViewNotice; model?: string; form?: FormState; test?: ProviderTestResult; toolIndex?: number; auth?: { server: string; url: string; code: string }; scroll?: number; projectTarget?: boolean; popup?: BundlePopup; grantSession?: string; grants?: readonly SessionGrant[]; confirm?: string; files?: readonly DiffFile[]; busConflictsOnly?: boolean; busCandidate?: string; busSaveToProject?: boolean; }
