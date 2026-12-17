import type { Terminal } from "@xterm/headless"
import { conversationIdle, type InspectionState, type LaunchOptions, type Pointer, type TerminalArtifacts, type TerminalClient } from "../testing/terminal"
import { PtyTerminal } from "./terminal"

export const viewportCells = (width: number, height: number) => ({ cols: Math.max(2, Math.floor((width - 15) / 8.43)), rows: Math.max(1, Math.floor(height / 17)) })

export class PtyTui implements TerminalClient {
  readonly url = "pty:"
  get page(): never {
    throw new Error("This scenario requested a browser page in PTY mode; use the terminal driver API or mark browser-only coverage explicitly")
  }
  readonly terminal: PtyTerminal
  private state: InspectionState = {}
  private point = { col: 0, row: 0 }
  private button: number | undefined

  constructor(command: string[], options: LaunchOptions = {}) {
    const { width = 1100, height = 640 } = options.viewport ?? {}
    const args = options.hostArgs ?? []
    if (args.some((a) => a !== "--shift-enter-lf")) throw new Error(`Unsupported PTY host flags: ${args.join(" ")}`)
    this.terminal = PtyTerminal.launch(command, { ...options, ...viewportCells(width, height), shiftEnterLf: args.includes("--shift-enter-lf") })
  }
  async lines() { await this.terminal.flush(); return this.terminal.lines() }
  async text() { return (await this.lines()).join("\n") }
  async find(needle: string) { await this.terminal.flush(); return this.terminal.find(needle) }
  async cell(row: number, col: number) { await this.terminal.flush(); return this.terminal.cell(row, col) }
  async size() { return this.terminal.size() }
  async type(text: string) { await this.terminal.type(text) }
  async press(key: string) { await this.terminal.press(key) }
  async focus(focused: boolean) { await this.terminal.focus(focused) }
  async paste(text: string) { await this.terminal.paste(text) }
  async exitStatus() { return this.terminal.exitCode }
  async waitForText(pattern: string | RegExp, timeout = 10_000) { await this.terminal.waitForText(pattern, timeout) }
  async waitForIdle(timeout = 10_000) {
    await this.terminal.waitFor(() => conversationIdle(this.terminal.text()), "conversation to become idle", timeout)
  }
  async waitForExit(timeout = 10_000) { return this.terminal.waitForExit(timeout) }
  async resize(width: number, height: number) { const dims = viewportCells(width, height); await this.terminal.resize(dims.cols, dims.rows); return dims }
  async screenBox() { const { cols, rows } = this.terminal.size(); return { x: 0, y: 0, width: cols, height: rows } }
  async inspect<R, A = undefined>(fn: (terminal: Terminal, state: InspectionState, arg: A) => R, arg?: A): Promise<R> { await this.terminal.flush(); return fn(this.terminal.screen, this.state, arg as A) }
  async pause(ms: number) { await Bun.sleep(ms) }
  async disconnect() { process.kill(-this.terminal.pid, "SIGHUP"); await this.terminal.waitForExit() }
  async attach(info: TerminalArtifacts, name: string) {
    const dir = info.outputPath(name); await this.terminal.save(dir)
    await info.attach(`${name}.txt`, { path: `${dir}/final-screen.txt`, contentType: "text/plain" })
  }
  async close() { await this.terminal.close() }
  get mouse(): Pointer {
    const move = async (x: number, y: number, options?: { steps?: number }) => {
      const next = { col: Math.floor(x), row: Math.floor(y) }, from = this.point, steps = options?.steps ?? 1
      for (let n = 1; n <= steps; n++) {
        this.point = { col: Math.round(from.col + (next.col - from.col) * n / steps), row: Math.round(from.row + (next.row - from.row) * n / steps) }
        if (this.button !== undefined) await this.terminal.mouse("move", this.point, {}, this.button)
      }
    }
    const down = async (o?: { button?: string }) => { this.button = o?.button === "right" ? 2 : o?.button === "middle" ? 1 : 0; await this.terminal.mouse("down", this.point, {}, this.button) }
    const up = async () => { await this.terminal.mouse("up", this.point, {}, this.button); this.button = undefined }
    return {
      move, down, up,
      click: async (x, y, o) => { await move(x, y); await down(o); await up() },
      wheel: async (_dx, dy) => { for (let n = 0; n < Math.ceil(Math.abs(dy) / 100); n++) await this.terminal.mouse(dy < 0 ? "wheel-up" : "wheel-down", this.point) },
    }
  }
}
