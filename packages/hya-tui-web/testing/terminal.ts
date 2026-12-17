// Browser and PTY scenarios use the same terminal operations.
// The terminal drivers do not need a browser fixture to describe their operations.
import type { Terminal } from "@xterm/headless"

export type Cell = {
  char: string
  /** `#rrggbb` for truecolor, `palette:N` for indexed, `default` otherwise. */
  fg: string
  bg: string
  bold: boolean
  italic: boolean
  underline: boolean
  inverse: boolean
  width: number
}

export type LaunchOptions = {
  /** Keep the previous client alive for explicit multi-client scenarios. */
  independent?: boolean
  cwd?: string
  env?: Record<string, string>
  /** Browser host flags, before the fixed command separator. */
  hostArgs?: string[]
  /** Browser viewport in CSS pixels (default: the project viewport). */
  viewport?: { width: number; height: number }
}

export type Pointer = {
  move(x: number, y: number, options?: { steps?: number }): Promise<void>
  down(options?: { button?: "left" | "middle" | "right" }): Promise<void>
  up(): Promise<void>
  click(x: number, y: number, options?: { button?: "left" | "middle" | "right" }): Promise<void>
  wheel(dx: number, dy: number): Promise<void>
}

export type InspectionState = { osc52?: string[]; observedCursor?: { style: number | null }; osc9?: string[] }

export interface TerminalArtifacts {
  outputPath(name: string): string
  attach(name: string, file: { path: string; contentType: string }): Promise<void>
}

export interface TerminalClient {
  readonly url: string
  readonly mouse: Pointer
  inspect<R, A = undefined>(fn: (terminal: Terminal, state: InspectionState, arg: A) => R, arg?: A): Promise<R>
  focus(focused: boolean): Promise<void>
  paste(text: string): Promise<void>
  exitStatus(): Promise<number | null>
  screenBox(): Promise<{ x: number; y: number; width: number; height: number }>
  pause(ms: number): Promise<void>
  disconnect(): Promise<void>
  close(): Promise<void>
  lines(): Promise<string[]>
  text(): Promise<string>
  waitForText(pattern: string | RegExp, timeout?: number): Promise<void>
  waitForIdle(timeout?: number): Promise<void>
  find(needle: string): Promise<{ row: number; col: number } | null>
  cell(row: number, col: number): Promise<Cell | null>
  size(): Promise<{ cols: number; rows: number }>
  type(text: string): Promise<void>
  press(key: string): Promise<void>
  resize(width: number, height: number): Promise<{ cols: number; rows: number }>
  waitForExit(timeout?: number): Promise<number>
  attach(testInfo: TerminalArtifacts, name: string): Promise<void>
}

/** Both drivers recognize the same running-turn indicator. */
export function conversationIdle(screen: string): boolean {
  return !screen.includes("Esc to interrupt")
}
