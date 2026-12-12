/**
 * Reusable in-memory `testRender` UI harness for `<App />`.
 *
 * Exercises the real Solid/OpenTUI component tree, real `HyaClient`
 * serialization/SSE decoding, real `createController`, and real
 * `createStructureController` without spawning `hya server`, SQLite, or a PTY.
 */
import type { RGBA } from "@opentui/core"
import type { KeyInput, MouseButton } from "@opentui/core/testing"
import { testRender } from "@opentui/solid"
import { existsSync, mkdtempSync, rmSync, writeFileSync } from "node:fs"
import { tmpdir } from "node:os"
import { join } from "node:path"
import { App } from "../../src/app/run"
import { AppContext } from "../../src/app/context"
import { createController, createStructureController, type Controller, type ControllerOptions, type StructureControl, type TerminalAccess } from "../../src/app/controller"
import { HyaClient } from "../../src/client"
import type { WebInfo } from "../../src/cli"
import { extensionCacheDir, locateSdk } from "../../src/extensions/install"
import { extensionManager } from "../../src/extensions/manager"
import type { SandboxPolicy } from "../../src/extensions/sandbox"
import { setCustomKeybindings } from "../../src/keys"
import { loadPreferences, type TuiPreferences } from "../../src/config/tuiConfig"
import { createAppStore, type AppStore } from "../../src/state/store"
import { autoThemeSetting, setTerminalThemeMode, setThemeSetting } from "../../src/theme"
import { FakeBackend, tuiCatalogEntry, type FakeBackendSeed, type TuiCatalogEntry } from "./mockBackend"

export type KeyModifiers = { shift?: boolean; ctrl?: boolean; meta?: boolean; super?: boolean; hyper?: boolean }

export interface FakeTerminal extends TerminalAccess {
  copied: string[]
  notifications: string[]
  suspended: number
  resumed: number
  setFocused(focused: boolean): void
}

function createFakeTerminal(copyAccepts = true): FakeTerminal {
  const focusHandlers = new Set<(focused: boolean) => void>()
  const terminal: FakeTerminal = {
    copied: [],
    notifications: [],
    suspended: 0,
    resumed: 0,
    copy(text: string) {
      if (!copyAccepts) return false
      terminal.copied.push(text)
      return true
    },
    suspend() { terminal.suspended++ },
    resume() { terminal.resumed++ },
    notify(sequence: string) { terminal.notifications.push(sequence) },
    onFocusChange(handler) {
      focusHandlers.add(handler)
      return () => focusHandlers.delete(handler)
    },
    setFocused(focused: boolean) {
      for (const handler of focusHandlers) handler(focused)
    },
  }
  return terminal
}

export interface RenderAppOptions {
  width?: number
  height?: number
  seed?: FakeBackendSeed
  /** TUI preset written to isolated `tui.toml` (e.g. `"workspace"`, `"statusline"`, `"minimal"`, `"compact"`). */
  preset?: string
  /** Raw `tui.toml` text (overrides `preset`). */
  tuiToml?: string
  /** Initial `tui.json` preferences. */
  preferences?: TuiPreferences
  /** Persist preferences to a caller-managed directory instead of a fresh temp dir (tests restart persistence). */
  configDir?: string
  /** Override the state directory passed to `createController` (defaults to `configDir`). */
  stateDir?: string
  remote?: boolean
  serverLabel?: string
  web?: WebInfo
  webTab?: boolean
  startup?: ControllerOptions["startup"]
  env?: Record<string, string | undefined>
  bridge?: ControllerOptions["bridge"]
  home?: ControllerOptions["home"]
  reconnect?: ControllerOptions["reconnect"]
  probe?: ControllerOptions["probe"]
  reloadTui?: ControllerOptions["reloadTui"]
  copyAccepts?: boolean
  /** Skip `controller.start()` when testing pre-connect states. */
  skipStart?: boolean
  /** Wire `client.listTuiExtensions()` -> `extensionManager.load(...)` on startup and scope changes (like `app/run.tsx`), resetting `extensionManager` on `dispose()`. */
  loadExtensions?: boolean
  /** The extension hosts' OS sandbox (default `"disabled"`; the real TUI defaults to `"best-effort"`). */
  sandbox?: SandboxPolicy
}

function rgbaHex(color: RGBA | undefined): string | undefined {
  if (!color) return undefined
  const [r, g, b] = [color.r, color.g, color.b].map((n) => Math.round(n * 255).toString(16).padStart(2, "0"))
  return `#${r}${g}${b}`
}

export interface RenderedApp {
  setup: Awaited<ReturnType<typeof testRender>>
  store: AppStore
  controller: Controller
  client: HyaClient
  backend: FakeBackend
  terminal: FakeTerminal
  structure: StructureControl
  configDir: string
  preferencesPath: string
  tuiConfigPath: string
  quitCalls: Array<"archive" | "background">
  render(): Promise<void>
  frame(): string
  lines(): string[]
  find(pattern: string | RegExp): { row: number; col: number; line: string } | null
  span(text: string): { text: string; fg?: string; bg?: string; attributes: number } | undefined
  waitFor(predicate: () => boolean | Promise<boolean>, what?: string, timeoutMs?: number): Promise<void>
  waitForText(pattern: string | RegExp, timeoutMs?: number): Promise<string>
  waitForGone(pattern: string | RegExp, timeoutMs?: number): Promise<void>
  type(text: string): Promise<void>
  press(key: KeyInput, mods?: KeyModifiers): Promise<void>
  paste(text: string): Promise<void>
  clickText(pattern: string | RegExp, button?: MouseButton): Promise<void>
  resize(width: number, height: number): Promise<void>
  submit(text: string): Promise<void>
  dispose(): Promise<void>
}

export async function renderApp(options: RenderAppOptions = {}): Promise<RenderedApp> {
  const width = options.width ?? 156
  const height = options.height ?? 41
  const backend = new FakeBackend(options.seed)
  const loadExtensions = options.loadExtensions ?? false
  const ownConfigDir = !options.configDir
  const configDir = options.configDir ?? mkdtempSync(join(tmpdir(), "hya-tui-harness-"))
  const preferencesPath = join(configDir, "tui.json")
  const tomlPath = join(configDir, "tui.toml")
  if (options.preferences) writeFileSync(preferencesPath, JSON.stringify(options.preferences, null, 2))
  if (options.tuiToml !== undefined) writeFileSync(tomlPath, options.tuiToml)
  else if (options.preset) writeFileSync(tomlPath, `preset = ${JSON.stringify(options.preset)}\n`)

  setTerminalThemeMode("dark")

  const store = createAppStore()
  const client = new HyaClient("http://127.0.0.1:9999", options.remote ? "" : backend.directory, backend.fetcher)
  store.set("serverUrl", client.baseUrl)
  if (options.serverLabel) store.set("serverLabel", options.serverLabel)
  if (options.web) store.set("web", options.web)
  if (options.webTab) store.set("webTab", true)

  let updatePreferredMode: ((mode: string | undefined) => void) | undefined
  const structure = createStructureController({
    store, path: tomlPath, preferencesPath,
    onPermissionMode: (mode) => updatePreferredMode?.(mode),
  })
  const terminal = createFakeTerminal(options.copyAccepts ?? true)
  const quitCalls: Array<"archive" | "background"> = []

  if (loadExtensions) {
    extensionManager.configure({
      cacheRoot: join(configDir, "ext-cache"),
      sdk: locateSdk(),
      sandbox: options.sandbox ?? "disabled",
      vmDeadlineMs: 1_500,
      restartDelayMs: 25,
      notice: (text) => store.set("status", text),
    })
  }

  const refreshExtensions = loadExtensions
    ? async (sessionId?: string): Promise<void> => {
      try {
        const remote = options.remote === true ? client.baseUrl : false
        const catalog = await client.listTuiExtensions(extensionCacheDir(join(configDir, "ext-cache"), remote), sessionId ?? store.state.selected?.id)
        const { extensionEnabled = {}, extensionTrusted = {} } = loadPreferences(preferencesPath).preferences
        const rejected = await extensionManager.load(catalog, {
          enabled: (id) => extensionEnabled[id],
          remote,
          trusted: (id) => extensionTrusted[id],
        })
        if (rejected.length) store.set("status", `TUI extensions rejected: ${rejected.join(" · ")}`)
      } catch (error) {
        const reason = error instanceof Error ? error.message : String(error)
        extensionManager.catalogFailed(reason)
        store.set("status", `TUI extensions unavailable: ${reason}`)
      }
    }
    : undefined

  const controller = createController({
    client,
    store,
    directory: backend.directory,
    remote: options.remote === true,
    quit: (mode) => quitCalls.push(mode),
    startup: options.startup ?? { continue: false },
    preferencesPath, stateDir: options.stateDir ?? configDir,
    preferredPermissionMode: structure.preferredPermissionMode(),
    terminal,
    env: options.env ?? process.env,
    ...(options.bridge ? { bridge: options.bridge } : {}),
    ...(options.home ? { home: options.home } : {}),
    ...(options.reconnect ? { reconnect: options.reconnect } : {}),
    ...(options.probe ? { probe: options.probe } : {}),
    ...(options.reloadTui ? { reloadTui: options.reloadTui } : {}),
    ...(refreshExtensions ? { refreshExtensions, onScopeChanged: refreshExtensions } : {}),
    structure,
  })
  updatePreferredMode = controller.modes.setPreferredMode

  const setup = await testRender(() => (
    <AppContext.Provider value={{ store, controller, server: client.baseUrl, ui: controller.ui }}>
      <App />
    </AppContext.Provider>
  ), { width, height, exitOnCtrlC: false, autoFocus: false })
  setup.renderer.setMaxListeners(64)

  if (!options.skipStart) {
    await controller.start()
    if (refreshExtensions) await refreshExtensions()
  }
  // The transcript's scrollbar follows the first pass's layout, so a second pass returns a settled frame.
  await setup.renderOnce()
  await setup.renderOnce()

  const frame = (): string => setup.captureCharFrame()
  const lines = (): string[] => frame().split("\n").map((line) => line.trimEnd())
  const matches = (line: string, pattern: string | RegExp): number => {
    if (typeof pattern === "string") return line.indexOf(pattern)
    const found = pattern.exec(line)
    return found ? found.index : -1
  }
  const find = (pattern: string | RegExp) => {
    const all = lines()
    for (let row = 0; row < all.length; row++) {
      const col = matches(all[row]!, pattern)
      if (col >= 0) return { row, col, line: all[row]! }
    }
    return null
  }
  const waitFor = async (predicate: () => boolean | Promise<boolean>, what = "condition", timeoutMs = 3_000): Promise<void> => {
    const deadline = Date.now() + timeoutMs
    for (;;) {
      await setup.renderOnce()
      if (await predicate()) return
      if (Date.now() > deadline) throw new Error(`Timed out waiting for ${what}\n--- frame ---\n${frame()}`)
      await new Promise((resolve) => setTimeout(resolve, 5))
    }
  }
  const waitForText = async (pattern: string | RegExp, timeoutMs = 3_000): Promise<string> => {
    await waitFor(() => typeof pattern === "string" ? frame().includes(pattern) : pattern.test(frame()), String(pattern), timeoutMs)
    return frame()
  }
  const waitForGone = async (pattern: string | RegExp, timeoutMs = 3_000): Promise<void> => {
    await waitFor(() => typeof pattern === "string" ? !frame().includes(pattern) : !pattern.test(frame()), `gone:${String(pattern)}`, timeoutMs)
  }

  return {
    setup, store, controller, client, backend, terminal, structure, configDir, preferencesPath, tuiConfigPath: tomlPath, quitCalls,
    render: async () => { await setup.renderOnce() },
    frame,
    lines,
    find,
    span(text: string) {
      for (const line of setup.captureSpans().lines) {
        for (const item of line.spans) {
          if (item.text.includes(text)) {
            return { text: item.text, fg: rgbaHex(item.fg), bg: rgbaHex(item.bg), attributes: item.attributes }
          }
        }
      }
      return undefined
    },
    waitFor,
    waitForText,
    waitForGone,
    async type(text: string) {
      await setup.mockInput.typeText(text)
      await setup.renderOnce()
    },
    async press(key: KeyInput, mods?: KeyModifiers) {
      setup.mockInput.pressKey(key, mods)
      if ((key === "ESCAPE" || key === "\u001b") && !mods?.ctrl && !mods?.meta) {
        // OpenTUI's stdin parser buffers a lone ESC briefly to distinguish it from Alt+key sequences.
        await new Promise((resolve) => setTimeout(resolve, 25))
      }
      await setup.renderOnce()
    },
    async paste(text: string) {
      await setup.mockInput.pasteBracketedText(text)
      await setup.renderOnce()
    },
    async clickText(pattern: string | RegExp, button?: MouseButton) {
      const hit = find(pattern)
      if (!hit) throw new Error(`clickText could not find ${String(pattern)}\n${frame()}`)
      await setup.mockMouse.click(hit.col + 1, hit.row, button)
      await setup.renderOnce()
    },
    async resize(nextWidth: number, nextHeight: number) {
      setup.resize(nextWidth, nextHeight)
      await setup.renderOnce()
    },
    async submit(text: string) {
      await setup.mockInput.typeText(text)
      setup.mockInput.pressEnter()
      await setup.renderOnce()
    },
    async dispose() {
      backend.closeAllStreams()
      controller.dispose()
      if (!setup.renderer.isDestroyed) setup.renderer.destroy()
      if (loadExtensions) await extensionManager.reset()
      setThemeSetting(autoThemeSetting)
      setTerminalThemeMode("dark")
      setCustomKeybindings({})
      if (ownConfigDir) rmSync(configDir, { recursive: true, force: true })
    },
  }
}

let basicComponentsDir: string | undefined

/** The `ListTuiExtensions` row of an offline fixture bundle (test/fixtures/registry-bundles/<name>). */
export function builtinTuiCatalogEntry(name: string): TuiCatalogEntry {
  return tuiCatalogEntry(join(import.meta.dir, "../fixtures/registry-bundles", name))
}

/** Load the fixture for `hya/basic-tui-components` extension once for suites testing Sessions/Projects/Todos/Context panes. */
export async function loadBasicComponents(): Promise<void> {
  if (extensionManager.list().some((e) => e.id === "hya/basic-tui-components" && e.state === "running")) return
  basicComponentsDir ??= mkdtempSync(join(tmpdir(), "hya-tui-basic-ext-"))
  extensionManager.configure({
    cacheRoot: join(basicComponentsDir, "cache"),
    sdk: locateSdk(),
    sandbox: "disabled",
    vmDeadlineMs: 500,
    restartDelayMs: 25,
  })
  await extensionManager.load(
    [builtinTuiCatalogEntry("basic-tui-components")],
    { enabled: () => undefined, remote: false, trusted: () => true },
  )
  await extensionManager.settled()
}

/** Restore the global `extensionManager` singleton to pre-catalog state in `afterAll()`. */
export async function resetBasicComponents(): Promise<void> {
  await extensionManager.reset()
  if (basicComponentsDir) {
    rmSync(basicComponentsDir, { recursive: true, force: true })
    basicComponentsDir = undefined
  }
}
