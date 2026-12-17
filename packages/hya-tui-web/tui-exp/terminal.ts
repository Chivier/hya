import { Terminal } from "@xterm/headless"
import type { Subprocess } from "bun"
import { mkdir, writeFile } from "node:fs/promises"
import { join } from "node:path"
import type { Cell } from "../testing/terminal"

export type KeyboardModes = { applicationCursor: boolean; shiftEnterLf: boolean }
export type MousePoint = { col: number; row: number }
export type MouseModifiers = { shift?: boolean; alt?: boolean; ctrl?: boolean }
export type MouseAction = "down" | "up" | "move" | "wheel-up" | "wheel-down"
export type TerminalOptions = { cols?: number; rows?: number; cwd?: string; env?: Record<string, string>; shiftEnterLf?: boolean; recordFrames?: boolean }

const arrows: Record<string, string> = { ArrowUp: "A", Up: "A", ArrowDown: "B", Down: "B", ArrowRight: "C", Right: "C", ArrowLeft: "D", Left: "D", Home: "H", End: "F" }
const numbered: Record<string, number> = { Insert: 2, Delete: 3, PageUp: 5, PageDown: 6 }

export function encodeKey(shortcut: string, modes: KeyboardModes): string {
  const parts = shortcut.split("+"), key = parts.pop()!
  const mods = new Set(parts.map((p) => p.toLowerCase()))
  for (const m of mods) if (!["control", "ctrl", "alt", "shift"].includes(m)) throw new Error(`Unsupported modifier: ${m}`)
  const ctrl = mods.has("control") || mods.has("ctrl"), alt = mods.has("alt"), shift = mods.has("shift")
  const mod = 1 + Number(shift) + 2 * Number(alt) + 4 * Number(ctrl)
  if (arrows[key]) return mod > 1 ? `\x1b[1;${mod}${arrows[key]}` : `\x1b${modes.applicationCursor ? "O" : "["}${arrows[key]}`
  const fn = /^F([1-9]|1[0-2])$/.exec(key)
  if (fn) {
    const n = Number(fn[1])
    if (n <= 4) return mod === 1 ? `\x1bO${"PQRS"[n - 1]}` : `\x1b[1;${mod}${"PQRS"[n - 1]}`
    return `\x1b[${[15, 17, 18, 19, 20, 21, 23, 24][n - 5]}${mod > 1 ? `;${mod}` : ""}~`
  }
  if (numbered[key]) return `\x1b[${numbered[key]}${mod > 1 ? `;${mod}` : ""}~`
  if (key === "Tab" && !ctrl && !alt) return shift ? "\x1b[Z" : "\t"
  if (key === "Enter" && !ctrl) return `${alt ? "\x1b" : ""}${shift && modes.shiftEnterLf ? "\n" : "\r"}`
  if ((key === "Escape" || key === "Esc") && mod === 1) return "\x1b"
  if (key === "Backspace" && !ctrl && !shift) return `${alt ? "\x1b" : ""}\x7f`
  const ch = key === "Space" ? " " : key
  if ([...ch].length === 1) {
    let value = shift ? ch.toUpperCase() : ch
    if (ctrl) {
      if (shift) throw new Error(`Unsupported legacy key combination: ${shortcut}`)
      const code = ch.toUpperCase().charCodeAt(0)
      if (ch === " ") value = "\0"
      else if (code >= 64 && code <= 95) value = String.fromCharCode(code & 31)
      else throw new Error(`Unsupported control key: ${shortcut}`)
    }
    return `${alt ? "\x1b" : ""}${value}`
  }
  throw new Error(`Unsupported key: ${shortcut}`)
}

export function encodeMouse(action: MouseAction, point: MousePoint, sgr: boolean, modifiers: MouseModifiers = {}, button = 0): string {
  if (!Number.isInteger(point.col) || !Number.isInteger(point.row) || point.col < 0 || point.row < 0) throw new Error("Mouse coordinates must be nonnegative integer cells")
  const modBits = (modifiers.shift ? 4 : 0) + (modifiers.alt ? 8 : 0) + (modifiers.ctrl ? 16 : 0)
  let code = (action.startsWith("wheel-") ? (action === "wheel-up" ? 64 : 65) : button) + (action === "move" ? 32 : 0) + modBits
  if (sgr) return `\x1b[<${code};${point.col + 1};${point.row + 1}${action === "up" ? "m" : "M"}`
  if (point.col > 222 || point.row > 222) throw new Error("Legacy mouse coordinates exceed the protocol range")
  if (action === "up") code = 3 + modBits
  return `\x1b[M${String.fromCharCode(code + 32, point.col + 33, point.row + 33)}`
}

const checkDims = (cols: number, rows: number) => {
  if (![cols, rows].every((v) => Number.isInteger(v) && v > 0 && v <= 4096)) throw new Error("Terminal size must be 1..4096 cells")
}

export class PtyTerminal {
  readonly screen: Terminal
  readonly startedAt = performance.now()
  readonly osc52: string[] = []
  private proc?: Subprocess
  private settledExitCode: number | null = null
  private pending = Promise.resolve()
  private replies: string[] = []
  private raw: Uint8Array[] = []
  private rawBytes = 0
  private sgrMouse = false
  private pixelMouse = false
  private focusReporting = false
  private closed = false
  private ptyClosed = false
  private finishPty = () => {}
  private readonly ptyEnded = new Promise<void>((r) => { this.finishPty = r })
  private readonly recordFrames: boolean
  private frames: { ms: number; text: string }[] = []
  private finalScreen?: string

  private constructor(readonly options: TerminalOptions) {
    const cols = options.cols ?? 120, rows = options.rows ?? 36
    checkDims(cols, rows)
    this.recordFrames = options.recordFrames ?? process.env.HYA_TUI_EXP_RECORD_FRAMES === "1"
    this.screen = new Terminal({ cols, rows, allowProposedApi: true, scrollback: 1000 })
    this.screen.onData((data) => {
      if (!this.proc) this.replies.push(data)
      else if (this.proc.exitCode === null && this.proc.terminal && !this.proc.terminal.closed) this.write(data)
    })
    for (const final of ["h", "l"]) {
      this.screen.parser.registerCsiHandler({ prefix: "?", final }, (params: (number | number[])[]) => {
        if (params.includes(1004)) this.focusReporting = final === "h"
        if (params.includes(1006)) this.sgrMouse = final === "h"
        if (params.includes(1016)) this.pixelMouse = final === "h"
        return false
      })
    }
    this.screen.parser.registerOscHandler(52, (payload) => { this.osc52.push(payload); return true })
  }

  static launch(command: string[], options: TerminalOptions = {}): PtyTerminal {
    if (!command.length) throw new Error("A terminal command is required")
    const terminal = new PtyTerminal(options)
    try {
      terminal.proc = Bun.spawn(command, {
        cwd: options.cwd,
        env: { ...process.env, TERM: "xterm-256color", COLORTERM: "truecolor", ...options.env },
        terminal: {
          cols: terminal.screen.cols, rows: terminal.screen.rows,
          data(_pty, bytes) { terminal.receive(bytes) },
          exit() { terminal.ptyClosed = true; terminal.finishPty() },
        },
      })
      void terminal.proc.exited.then((code) => { terminal.settledExitCode = code })
      for (const reply of terminal.replies.splice(0)) terminal.write(reply)
      return terminal
    } catch (error) { terminal.screen.dispose(); throw error }
  }

  get pid(): number { return this.proc!.pid }
  get exitCode(): number | null { return this.settledExitCode ?? this.proc?.exitCode ?? null }

  private receive(bytes: Uint8Array): void {
    const copy = Uint8Array.from(bytes)
    this.raw.push(copy); this.rawBytes += copy.byteLength
    while (this.rawBytes > 750_000 && this.raw.length > 1) this.rawBytes -= this.raw.shift()!.byteLength
    this.pending = this.pending.then(() => new Promise<void>((resolve) => {
      this.screen.write(copy, () => {
        if (this.recordFrames) {
          this.frames.push({ ms: performance.now() - this.startedAt, text: this.text() })
          if (this.frames.length > 100) this.frames.shift()
        }
        resolve()
      })
    }))
  }

  async flush(): Promise<void> { let observed: Promise<void>; do { observed = this.pending; await observed } while (observed !== this.pending) }
  lines(): string[] { const b = this.screen.buffer.active; return Array.from({ length: this.screen.rows }, (_, row) => b.getLine(b.viewportY + row)?.translateToString(true, 0, this.screen.cols) ?? "") }
  text(): string { return this.closed && this.finalScreen !== undefined ? this.finalScreen : this.lines().join("\n") }
  size(): { cols: number; rows: number } { return { cols: this.screen.cols, rows: this.screen.rows } }

  find(needle: string): MousePoint | null {
    for (let row = 0; row < this.screen.rows; row++) {
      let text = ""; const columns: number[] = []
      for (let col = 0; col < this.screen.cols; col++) {
        const c = this.cell(row, col)
        if (c?.width === 0) continue
        const ch = c?.char || " "
        text += ch
        for (let i = 0; i < ch.length; i++) columns.push(col)
      }
      const idx = text.indexOf(needle)
      if (idx !== -1) return { row, col: columns[idx]! }
    }
    return null
  }

  cell(row: number, col: number): Cell | null {
    if (row < 0 || row >= this.screen.rows || col < 0 || col >= this.screen.cols) return null
    const cell = this.screen.buffer.active.getLine(this.screen.buffer.active.viewportY + row)?.getCell(col)
    if (!cell) return null
    const color = (rgb: boolean, pal: boolean, v: number) => rgb ? `#${v.toString(16).padStart(6, "0")}` : pal ? `palette:${v}` : "default"
    return {
      char: cell.getChars(), width: cell.getWidth(),
      fg: color(cell.isFgRGB(), cell.isFgPalette(), cell.getFgColor()),
      bg: color(cell.isBgRGB(), cell.isBgPalette(), cell.getBgColor()),
      bold: cell.isBold() !== 0, italic: cell.isItalic() !== 0, underline: cell.isUnderline() !== 0, inverse: cell.isInverse() !== 0,
    }
  }

  async waitFor(check: () => boolean | Promise<boolean>, description: string, timeout = 10_000): Promise<void> {
    const deadline = performance.now() + timeout
    while (true) {
      await this.flush()
      if (await check()) return
      if (this.ptyClosed && this.exitCode !== null) throw new Error(`Process exited (${this.exitCode}) while waiting for ${description}\n${this.text()}`)
      if (performance.now() >= deadline) throw new Error(`Timed out waiting for ${description}\n${this.text()}`)
      await Bun.sleep(10)
    }
  }

  async waitForText(pattern: string | RegExp, timeout = 10_000): Promise<void> {
    await this.waitFor(() => typeof pattern === "string" ? this.text().includes(pattern) : new RegExp(pattern.source, pattern.flags.replace(/[gy]/g, "")).test(this.text()), String(pattern), timeout)
  }

  private write(data: string): void {
    if (!this.proc?.terminal || this.proc.terminal.closed) throw new Error("PTY is closed")
    this.proc.terminal.write(data)
  }

  async focus(focused: boolean): Promise<void> {
    await this.waitFor(() => this.focusReporting, "terminal focus reporting (CSI ?1004h)")
    this.write(focused ? "\x1b[I" : "\x1b[O"); await this.flush()
  }
  async type(text: string): Promise<void> { this.write(text); await this.flush() }
  async press(shortcut: string): Promise<void> { this.write(encodeKey(shortcut, { applicationCursor: this.screen.modes.applicationCursorKeysMode, shiftEnterLf: this.options.shiftEnterLf ?? false })); await this.flush() }
  async paste(text: string): Promise<void> { this.write(this.screen.modes.bracketedPasteMode ? `\x1b[200~${text}\x1b[201~` : text); await this.flush() }
  async resize(cols: number, rows: number): Promise<void> { checkDims(cols, rows); this.screen.resize(cols, rows); this.proc!.terminal!.resize(cols, rows); await this.flush() }

  async mouse(action: MouseAction, point: MousePoint, modifiers: MouseModifiers = {}, button = 0): Promise<void> {
    const mode = this.screen.modes.mouseTrackingMode
    if (mode === "none") throw new Error("Application has not enabled mouse reporting")
    if (this.pixelMouse) throw new Error("Pixel mouse mode is not supported by this cell-based harness")
    if (point.col >= this.screen.cols || point.row >= this.screen.rows) throw new Error("Mouse point is outside the screen")
    if ((action === "move" && mode !== "drag" && mode !== "any") || (action === "up" && mode === "x10")) return
    this.write(encodeMouse(action, point, this.sgrMouse, modifiers, button)); await this.flush()
  }

  async click(point: MousePoint): Promise<void> { await this.mouse("down", point); await this.mouse("up", point) }
  async drag(from: MousePoint, to: MousePoint): Promise<void> {
    await this.mouse("down", from)
    const steps = Math.max(Math.abs(to.col - from.col), Math.abs(to.row - from.row))
    for (let s = 1; s <= steps; s++) await this.mouse("move", { col: Math.round(from.col + (to.col - from.col) * s / steps), row: Math.round(from.row + (to.row - from.row) * s / steps) })
    await this.mouse("up", to)
  }

  async waitForExit(timeout = 10_000): Promise<number> {
    let timer: ReturnType<typeof setTimeout> | undefined
    try {
      const code = await Promise.race([
        Promise.all([this.proc!.exited, this.ptyEnded]).then(([c]) => c),
        new Promise<never>((_, rej) => { timer = setTimeout(() => rej(new Error("Timed out waiting for exit")), timeout) }),
      ])
      await this.flush(); return code
    } finally { clearTimeout(timer) }
  }

  async save(directory: string): Promise<void> {
    if (!this.closed) await this.flush()
    await mkdir(directory, { recursive: true })
    const screenText = this.text()
    const frames = this.frames.length ? this.frames : [{ ms: performance.now() - this.startedAt, text: screenText }]
    const encoded = this.raw.map((chunk) => Buffer.from(chunk).toString("base64")).join("\n")
    await Promise.all([
      writeFile(join(directory, "final-screen.txt"), screenText),
      writeFile(join(directory, "frames.json"), JSON.stringify(frames)),
      writeFile(join(directory, "output.base64.txt"), encoded),
    ])
  }

  async close(graceMs = 1000): Promise<void> {
    if (this.closed) return
    this.closed = true
    try {
      if (this.proc && !this.ptyClosed) {
        try { process.kill(-this.pid, "SIGTERM") } catch { if (this.proc.exitCode === null) this.proc.kill("SIGTERM") }
        try { await this.waitForExit(graceMs) } catch {
          try { process.kill(-this.pid, "SIGKILL") } catch { this.proc.kill("SIGKILL") }
          await this.waitForExit(1000)
        }
      }
      await this.flush()
      this.finalScreen = this.lines().join("\n")
    } finally { this.proc?.terminal?.close(); this.screen.dispose() }
  }
}
