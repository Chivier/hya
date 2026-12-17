import { expect, test } from "bun:test"
import { mkdtempSync, readFileSync, rmSync } from "node:fs"
import { tmpdir } from "node:os"
import { join } from "node:path"
import { fileURLToPath } from "node:url"
import { encodeKey, encodeMouse, PtyTerminal } from "./terminal"
import { PtyTui } from "./driver"

const modes = { applicationCursor: false, shiftEnterLf: false }

test("input encoding: keys follow cursor mode/modifiers and mouse uses 1-based SGR/legacy wire formats", () => {
  for (const [key, opts, expected] of [
    ["ArrowUp", modes, "\x1b[A"], ["ArrowUp", { ...modes, applicationCursor: true }, "\x1bOA"],
    ["Alt+ArrowRight", modes, "\x1b[1;3C"], ["F2", modes, "\x1bOQ"], ["F6", modes, "\x1b[17~"],
    ["Shift+F12", modes, "\x1b[24;2~"], ["Control+C", modes, "\x03"], ["Shift+Tab", modes, "\x1b[Z"],
    ["Shift+Enter", modes, "\r"], ["Shift+Enter", { ...modes, shiftEnterLf: true }, "\n"],
  ] as const) expect(encodeKey(key, opts)).toBe(expected)
  expect(() => encodeKey("Control+Shift+C", modes)).toThrow("Unsupported legacy")
  expect(() => encodeKey("Meta+Q", modes)).toThrow("Unsupported modifier")

  expect(encodeMouse("down", { col: 4, row: 2 }, true)).toBe("\x1b[<0;5;3M")
  expect(encodeMouse("up", { col: 4, row: 2 }, true)).toBe("\x1b[<0;5;3m")
  expect(encodeMouse("move", { col: 4, row: 2 }, true, { alt: true })).toBe("\x1b[<40;5;3M")
  expect(encodeMouse("wheel-down", { col: 4, row: 2 }, true)).toBe("\x1b[<65;5;3M")
  expect(encodeMouse("up", { col: 0, row: 0 }, false)).toBe("\x1b[M#!!")
  expect(() => encodeMouse("down", { col: -1, row: 2 }, true)).toThrow("nonnegative")
})

test.concurrent("real PTY renders overwritten cells, truecolor, wide glyphs, DSR replies, and raw keyboard/paste/mouse/focus input", async () => {
  const render = `process.stdin.setRawMode(true);
    process.stdout.write("\\x1b[2J\\x1b[Hobsolete\\r\\x1b[2K\\x1b[38;2;115;200;232m你好|\\x1b[0m\\x1b[6n");
    process.stdin.on("data", b => process.stdout.write("\\r\\nreply:" + b.toString("hex")));`
  const probe = `process.stdin.setRawMode(true); process.stdout.write("\\x1b[?1h\\x1b[?1002h\\x1b[?1006h\\x1b[?2004h\\x1b[?1004hready\\r\\n");
    let rx = ""; process.stdin.on("data", b => { rx += b.toString("hex"); process.stdout.write("\\x1b[2;1H\\x1b[2Kinput:" + rx); if (b.includes(3)) process.exit(0); });`
  await Promise.all([
    (async () => {
      const t1 = PtyTerminal.launch(["bun", "-e", render], { cols: 80, rows: 24 })
      try {
        await t1.waitForText("reply:1b5b313b3652")
        expect(t1.text()).not.toContain("obsolete")
        expect(t1.cell(0, 0)).toMatchObject({ char: "你", width: 2, fg: "#73c8e8" })
        expect(t1.cell(0, 2)).toMatchObject({ char: "好", width: 2 })
        expect(t1.find("|")).toEqual({ row: 0, col: 4 })
      } finally { await t1.close() }
    })(),
    (async () => {
      const t2 = PtyTerminal.launch(["bun", "-e", probe], { cols: 200, rows: 24 })
      try {
        await t2.waitForText("ready")
        await t2.press("ArrowUp"); await t2.paste("hello")
        await t2.click({ col: 4, row: 2 }); await t2.drag({ col: 0, row: 0 }, { col: 1, row: 0 })
        await t2.mouse("wheel-down", { col: 4, row: 2 }); await t2.focus(false); await t2.focus(true)
        const wire = "\x1bOA\x1b[200~hello\x1b[201~\x1b[<0;5;3M\x1b[<0;5;3m\x1b[<0;1;1M\x1b[<32;2;1M\x1b[<0;2;1m\x1b[<65;5;3M\x1b[O\x1b[I"
        await t2.waitForText(`input:${Buffer.from(wire).toString("hex")}`)
        await t2.press("Control+C")
        expect(await t2.waitForExit()).toBe(0)
      } finally { await t2.close() }
    })(),
  ])
})

test.concurrent("focus waits for focus reporting enabled after the first paint and fails if the app exits first", async () => {
  await Promise.all([
    (async () => {
      // The app paints before it enables CSI ?1004h, as the TUI does.
      const late = `process.stdin.setRawMode(true); process.stdout.write("ready\\r\\n"); setTimeout(() => process.stdout.write("\\x1b[?1004h"), 300);
        let rx = ""; process.stdin.on("data", b => { rx += b.toString("hex"); process.stdout.write("\\x1b[2;1H\\x1b[2Kinput:" + rx); });`
      const t = PtyTerminal.launch(["bun", "-e", late], { cols: 80, rows: 24 })
      try {
        await t.waitForText("ready")
        await t.focus(true)
        await t.waitForText(`input:${Buffer.from("\x1b[I").toString("hex")}`)
      } finally { await t.close() }
    })(),
    (async () => {
      const t = PtyTerminal.launch(["sh", "-c", "printf ready; sleep 0.3; exit 7"])
      try {
        await t.waitForText("ready")
        await expect(t.focus(true)).rejects.toThrow("Process exited (7) while waiting for terminal focus reporting")
      } finally { await t.close() }
    })(),
  ])
})

test.concurrent("OpenTUI renders at cell dimensions and handles real key input and resize", async () => {
  const terminal = PtyTerminal.launch(["bun", fileURLToPath(new URL("../e2e/fixtures/opentui-probe.ts", import.meta.url))], { cols: 100, rows: 30 })
  try {
    await terminal.waitForText("size 100x30")
    const accent = terminal.find("accent")!
    expect(terminal.cell(accent.row, accent.col)?.fg).toBe("#73c8e8")
    await terminal.type("headless works"); await terminal.press("Enter")
    await terminal.waitForText("echo:headless works")
    await terminal.resize(80, 24); await terminal.waitForText("size 80x24")
    await terminal.press("Control+C")
    expect(await terminal.waitForExit()).toBe(0)
  } finally { await terminal.close() }
})

test.concurrent("exit codes come from the real process and a hung child is killed on close", async () => {
  await Promise.all([
    (async () => {
      const exited = PtyTerminal.launch(["sh", "-c", "printf 'done'; exit 3"])
      const dir = mkdtempSync(join(tmpdir(), "hya-pty-save-"))
      try {
        expect(await exited.waitForExit()).toBe(3)
        expect(exited.text()).toContain("done")
        await exited.close()
        await exited.save(dir)
        expect(readFileSync(join(dir, "final-screen.txt"), "utf8")).toContain("done")
        const frames = JSON.parse(readFileSync(join(dir, "frames.json"), "utf8")) as { text: string }[]
        expect(frames.some((f) => f.text.includes("done"))).toBe(true)
        const rawDecoded = readFileSync(join(dir, "output.base64.txt"), "utf8").split("\n").filter(Boolean).map((l) => Buffer.from(l, "base64").toString("utf8")).join("")
        expect(rawDecoded).toContain("done")
      } finally { await exited.close(); rmSync(dir, { recursive: true, force: true }) }
    })(),
    (async () => {
      const hung = PtyTerminal.launch(["sh", "-c", "trap '' TERM; printf ready; while :; do sleep 1; done"])
      await hung.waitForText("ready"); await hung.close(150)
      expect(hung.exitCode).toBe(128 + 9)
      expect(await hung.waitForExit()).toBe(128 + 9)
      expect(() => process.kill(hung.pid, 0)).toThrow()
    })(),
  ])
})

test("PTY scenarios wait for a running turn and reject browser-only operations", async () => {
  const client = new PtyTui(["bun", "-e", `process.stdin.setRawMode(true)
    process.stdout.write("Esc to interrupt")
    process.stdin.on("data", () => process.stdout.write("\\r\\x1b[2Kready"))`])
  try {
    expect(client.url).toBe("pty:")
    expect(() => client.page).toThrow("browser page in PTY mode")
    await client.waitForText("Esc to interrupt")
    await expect(client.waitForIdle(0)).rejects.toThrow("conversation to become idle")
    await client.type("x")
    await client.waitForIdle()
    expect(await client.text()).toContain("ready")
  } finally {
    await client.close()
  }
})
