// Playwright fixture that runs a terminal program behind the tui-web host and
// drives it through xterm.js in Chromium. Assertions read the xterm buffer
// (text and per-cell style); screenshots are attached for visual review.

import type { Terminal } from "@xterm/headless"
import { spawn, type ChildProcess } from "node:child_process"
import { writeFile } from "node:fs/promises"
import { fileURLToPath } from "node:url"
import { test as base, expect, type Page, type TestInfo } from "@playwright/test"
import { conversationIdle, type Cell, type InspectionState, type LaunchOptions, type Pointer, type TerminalArtifacts, type TerminalClient } from "../testing/terminal"

export type { Cell, InspectionState, LaunchOptions, Pointer }

const packageDir = fileURLToPath(new URL("..", import.meta.url))

export const terminalDriver = process.env.HYA_TUI_DRIVER === "pty" ? "pty" : "browser"
export const pollIntervals = [20, 50, 100]

// Only browser scenarios use the page. The PTY driver throws on access.
type ScenarioClient = TerminalClient & { readonly page: Page }

export class Tui implements ScenarioClient {
  constructor(readonly page: Page, readonly url: string) {}

  /** Inspect only the emulator and per-client observation state; no DOM access. */
  async inspect<R, A = undefined>(fn: (terminal: Terminal, state: InspectionState, arg: A) => R, arg?: A): Promise<R> {
    return this.page.evaluate(({ source, arg }) => {
      const view = window as typeof window & { terminalInspectionState?: Record<string, unknown> }
      view.terminalInspectionState ??= {}
      return new Function("terminal", "state", "arg", `return (${source})(terminal, state, arg)`)(window.hyaTerm.term, view.terminalInspectionState, arg)
    }, { source: fn.toString(), arg })
  }
  async focus(focused: boolean): Promise<void> {
    await this.page.evaluate((focused) => {
      const input = document.querySelector<HTMLElement>(".xterm-helper-textarea")
      if (focused) input?.focus(); else input?.blur()
    }, focused)
  }
  async paste(text: string): Promise<void> { await this.page.evaluate((text) => window.hyaTerm.term.paste(text), text) }
  async exitStatus(): Promise<number | null> { return this.page.evaluate(() => window.hyaTerm.exitCode) }
  async screenBox(): Promise<{ x: number; y: number; width: number; height: number }> { return (await this.page.locator(".xterm-screen").boundingBox())! }
  get mouse(): Pointer { return this.page.mouse }
  async pause(ms: number): Promise<void> { await this.page.waitForTimeout(ms) }
  async disconnect(): Promise<void> { await this.page.goto("about:blank") }
  async close(): Promise<void> { await this.page.close() }

  /** Visible screen rows, right-trimmed. Clipped to the current width: after a shrink xterm.js keeps the old cells past `cols` in its lines. */
  async lines(): Promise<string[]> {
    return this.page.evaluate(() => {
      const term = window.hyaTerm.term
      const buffer = term.buffer.active
      const rows: string[] = []
      for (let y = 0; y < term.rows; y++) {
        rows.push(buffer.getLine(buffer.viewportY + y)?.translateToString(true, 0, term.cols) ?? "")
      }
      return rows
    })
  }

  async text(): Promise<string> {
    return (await this.lines()).join("\n")
  }

  async waitForText(pattern: string | RegExp, timeout = 10_000): Promise<void> {
    await expect
      .poll(async () => {
        const text = await this.text()
        return typeof pattern === "string" ? text.includes(pattern) : pattern.test(text)
      }, { timeout, intervals: pollIntervals, message: `screen never showed ${pattern}` })
      .toBe(true)
  }

  /** Wait until the conversation has no running-turn indicator. */
  async waitForIdle(timeout = 10_000): Promise<void> {
    await expect
      .poll(async () => conversationIdle(await this.text()), {
        timeout,
        intervals: pollIntervals,
        message: "conversation never became idle",
      })
      .toBe(true)
  }

  /** Row/column of the first occurrence of `needle` on screen, or null. */
  async find(needle: string): Promise<{ row: number; col: number } | null> {
    const lines = await this.lines()
    for (let row = 0; row < lines.length; row++) {
      const col = lines[row]!.indexOf(needle)
      if (col !== -1) return { row, col }
    }
    return null
  }

  /** Style of one screen cell. `col` is a terminal column, not a string index. */
  async cell(row: number, col: number): Promise<Cell | null> {
    return this.page.evaluate(
      ([row, col]) => {
        const buffer = window.hyaTerm.term.buffer.active
        const cell = buffer.getLine(buffer.viewportY + row)?.getCell(col)
        if (!cell) return null
        const color = (rgb: boolean, palette: boolean, value: number) =>
          rgb ? `#${value.toString(16).padStart(6, "0")}` : palette ? `palette:${value}` : "default"
        return {
          char: cell.getChars(),
          fg: color(cell.isFgRGB(), cell.isFgPalette(), cell.getFgColor()),
          bg: color(cell.isBgRGB(), cell.isBgPalette(), cell.getBgColor()),
          bold: cell.isBold() !== 0,
          italic: cell.isItalic() !== 0,
          underline: cell.isUnderline() !== 0,
          inverse: cell.isInverse() !== 0,
          width: cell.getWidth(),
        }
      },
      [row, col] as const,
    )
  }

  async size(): Promise<{ cols: number; rows: number }> {
    return this.page.evaluate(() => ({ cols: window.hyaTerm.term.cols, rows: window.hyaTerm.term.rows }))
  }

  async type(text: string): Promise<void> {
    await this.page.keyboard.type(text)
  }

  async press(key: string): Promise<void> {
    await this.page.keyboard.press(key)
  }

  /** Resize the browser viewport; xterm refits and the PTY gets SIGWINCH. */
  async resize(width: number, height: number): Promise<{ cols: number; rows: number }> {
    const before = await this.size()
    await this.page.setViewportSize({ width, height })
    await expect.poll(async () => JSON.stringify(await this.size()), { intervals: pollIntervals }).not.toBe(JSON.stringify(before))
    return this.size()
  }

  async waitForExit(timeout = 10_000): Promise<number> {
    await expect.poll(() => this.page.evaluate(() => window.hyaTerm.exitCode), { timeout, intervals: pollIntervals }).not.toBeNull()
    return (await this.page.evaluate(() => window.hyaTerm.exitCode))!
  }

  /** Write `<name>.png` and `<name>.txt` into the test's output dir and attach both. */
  async attach(testInfo: TerminalArtifacts, name: string): Promise<void> {
    const png = testInfo.outputPath(`${name}.png`)
    const txt = testInfo.outputPath(`${name}.txt`)
    await this.page.screenshot({ path: png })
    await writeFile(txt, await this.text())
    await testInfo.attach(`${name}.png`, { path: png, contentType: "image/png" })
    await testInfo.attach(`${name}.txt`, { path: txt, contentType: "text/plain" })
  }
}

function startHost(command: string[], options: LaunchOptions): Promise<{ child: ChildProcess; url: string }> {
  const args = ["src/main.ts", "--port", "0", ...(options.cwd ? ["--cwd", options.cwd] : []), ...(options.hostArgs ?? []), "--", ...command]
  const child = spawn("bun", args, { cwd: packageDir, env: { ...process.env, ...options.env }, stdio: ["ignore", "pipe", "pipe"] })
  return new Promise((resolve, reject) => {
    let output = ""
    const onData = (chunk: Buffer) => {
      output += chunk.toString()
      const match = /listening on (\S+)/.exec(output)
      if (match) resolve({ child, url: match[1]! })
    }
    child.stdout!.on("data", onData)
    child.stderr!.on("data", onData)
    child.once("exit", (code) => reject(new Error(`tui-web host exited (${code}): ${output}`)))
  })
}

const browserTest = base.extend<{ tui: (command: string[], options?: LaunchOptions) => Promise<ScenarioClient> }>({
  tui: async ({ page }, use, testInfo) => {
    const children: ChildProcess[] = []
    let last: Tui | undefined
    await use(async (command, options = {}) => {
      const { child, url } = await startHost(command, options)
      children.push(child)
      const clientPage = options.independent ? await page.context().newPage() : page
      if (options.viewport) await clientPage.setViewportSize(options.viewport)
      await clientPage.goto(url)
      await expect.poll(() => clientPage.evaluate(() => window.hyaTerm?.connected ?? false), { intervals: pollIntervals }).toBe(true)
      last = new Tui(clientPage, url)
      return last
    })
    // A derived fixture may already have captured the final screen.
    const captured = testInfo.attachments.some((attachment) => attachment.name === "final-screen.png")
    if (last && !captured) await last.attach(testInfo, "final-screen").catch(() => {})
    for (const child of children) child.kill("SIGTERM")
  },
})

export { expect }

/** argv that runs a fixture TUI under Bun, e.g. `fixture("opentui-probe.ts")`. */
export function fixture(name: string): string[] {
  return ["bun", fileURLToPath(new URL(`./fixtures/${name}`, import.meta.url))]
}

export function shouldAttachPtyArtifacts(testInfo: TestInfo): boolean {
  return process.env.HYA_TUI_EXP_ALWAYS_ATTACH === "1" || (testInfo.status !== undefined && testInfo.status !== testInfo.expectedStatus)
}

// The PTY fixture never requests page/browser, so Playwright runs assertions and
// fixture lifetimes without starting Chromium. Bun supplies the real PTY API.
const ptyTest = base.extend<{ tui: (command: string[], options?: LaunchOptions) => Promise<ScenarioClient> }>({
  page: async ({}, _use) => {
    throw new Error("PTY scenarios cannot request Playwright's page fixture. Use tui() or explicitly mark a browser-only scenario.")
  },
  tui: async ({}, use, testInfo) => {
    const { PtyTui } = await import("../tui-exp/driver")
    const clients: InstanceType<typeof PtyTui>[] = []
    let active: InstanceType<typeof PtyTui> | undefined
    let threw = false
    try {
      await use(async (command, options = {}) => {
        if (!options.independent && active) {
          await active.close()
        }
        const client = new PtyTui(command, options)
        if (!options.independent) active = client
        clients.push(client)
        return client
      })
    } catch (error) {
      threw = true
      throw error
    } finally {
      const attach = threw || shouldAttachPtyArtifacts(testInfo)
      for (const [index, client] of clients.entries()) {
        try { if (attach) await client.attach(testInfo, `client-${index}-final-screen`).catch(() => {}) }
        finally { await client.close() }
      }
    }
  },
})
export const test = terminalDriver === "pty" ? ptyTest : browserTest
