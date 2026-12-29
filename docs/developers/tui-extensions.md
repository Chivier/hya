# TUI Extensions (@hya/tui-sdk)

Build panels, workspace panes, slash commands and tool cards for the terminal and WebUI with `@hya/tui-sdk` v2. Both interfaces load the same [bundle](bundles.md).

[Build a viewer](#minimal-working-extension) · [Permissions](#permissions-reference-tuipermissions) · [Preview in the browser](#tui-browser) · [Run a UI test](#testing-with-testrender)

## Minimal Working Extension

Create a `worker-ui` directory with two files. The `/worker <session-id>` command opens a pane on the right and embeds the selected session’s transcript. The host supplies the SDK at runtime.

<div class="docs-tabs" data-label="Worker viewer files">

<div id="tui-manifest" data-tab="Manifest">

Save as `worker-ui/bundle.yaml`. Declare the entry file as an asset and request only the permissions used by this viewer.

```yaml
kind: Bundle
schema_version: 2
identity:
  id: acme/worker-ui
  version: 1.0.0
  publisher: acme
assets:
  - { id: tui-entry, path: tui/main.ts }
tui:
  api_version: 2
  entry: tui/main.ts
  sdk: "2.1.0"
  permissions:
    - tui.panel
    - tui.action
    - tui.keys
    - tui.transcript.embed
```

</div>

<div id="tui-entry" data-tab="TypeScript">

Save as `worker-ui/tui/main.ts`. Each session ID identifies a separate pane instance.

```ts
import { defineTuiExtension, transcriptNode } from "@hya/tui-sdk"

export default defineTuiExtension({
  activate(api) {
    api.registerPane({
      id: "viewer",
      title: "Worker Viewer",
      defaultSlot: "right",
      defaultSize: { width: "40%", minWidth: 32 },
      pinnable: true,
      closable: true,
      render: ({ instance }) => {
        const sessionId = instance
        if (!sessionId) {
          return { kind: "text", text: "No active worker", style: { color: "muted" } }
        }
        return {
          kind: "column",
          gap: 1,
          children: [
            { kind: "text", text: `Worker ${sessionId}`, style: { color: "heading", bold: true } },
            transcriptNode(sessionId, { follow: true, compact: true }),
          ],
        }
      },
      onKey: (key, _ctx, meta) => {
        if (!meta?.instance) return
        if (key.name === "p") return { commands: [{ command: "pane.pin", pane: "viewer", instance: meta.instance, pinned: true }] }
        if (key.name === "q") return { commands: [{ command: "pane.close", pane: "viewer", instance: meta?.instance }] }
      },
    })

    api.registerCommand({
      name: "worker",
      description: "Inspect a worker session",
      argumentHint: "<session-id>",
      execute: async ({ args }) => {
        const id = args.trim()
        if (!id) return "Usage: /worker <session-id>"
        return {
          notice: `Opened worker ${id}`,
          commands: [{ command: "pane.open", pane: "viewer", instance: id, slot: "right", focus: true }],
        }
      },
    })
  },
})
```

</div>

<div id="tui-try" data-tab="Try it">

Use the [seeded preview](#tui-seed) for a known session ID, or put `worker-ui/` under `.hya/bundles/` in a [trusted project](../guide/projects-and-permissions.md). In the project, run `/reload-bundles` and check `/extensions` for `acme/worker-ui`.

In the seeded preview, enter `/worker hysec_1`. In a real workspace, substitute an existing session ID. Look for **Worker Viewer** on the right. With the pane focused, press `p` to pin it or `q` to close it.

If you see the usage hint, supply a session ID. If the command is missing, check the path under both `assets` and `tui.entry`, then check that `tui.action` is granted.

</div>

</div>

<details class="guide-detail">
<summary>Imports and file resolution</summary>

Use `@hya/tui-sdk` and relative JavaScript, TypeScript, or JSON imports inside your extension's materialized directory. Use literal paths for dynamic imports so Bun can bundle them. When a JavaScript specifier has no matching file, `.js` can resolve to `.ts` or `.tsx`, `.jsx` to `.tsx`, `.mjs` to `.mts`, and `.cjs` to `.cts`. Import `.json` files directly or add `with { type: "json" }`. The extension host rejects all other import attributes, external imports, absolute paths, and symlinks that leave the source directory. Bun's `node_modules` macro restriction applies even when the OS sandbox is disabled.

</details>

<details class="guide-detail">
<summary>Classic JSX and supported tsconfig.json settings</summary>

For classic JSX in `.tsx`, `.jsx`, and `.js`, place `tsconfig.json` at the root of the materialized extension and include it in the bundle assets. The file accepts JSONC, including comments and trailing commas. Set `compilerOptions.jsx` to `"react"` and set `jsxFactory` and `jsxFragmentFactory` as needed.

The extension host applies only these JSX settings and ignores options used for type checking. It raises a build error for `experimentalDecorators: true`, `emitDecoratorMetadata: true`, and `useDefineForClassFields: false` because the bundler does not honor those settings in extension modules.

</details>

## Building UI Surfaces

### Panels vs. Dynamic Workspace Panes

<div class="docs-tabs" data-label="Choose a display surface">

<div id="tui-panel" data-tab="Panel">

**Static panels (`api.registerPanel`):** Persistent sidebar boxes or workspace slot replacements (`placement: "sidebar" | "pane"`, optional `replaces` for standard slots like `projects`, `sessions`, `todos`, `context`, or `jobs`).

</div>

<div id="tui-pane" data-tab="Pane">

**Dynamic panes (`api.registerPane`):** Multi-instance named panes (`defaultSlot`: `"left" | "right" | "top" | "bottom" | "main" | "overlay"`, `defaultSize`, `pinnable`, `closable`). Open, pin, focus, or close instances dynamically by returning `HostCommand`s (`pane.open`, `pane.pin`, `pane.focus`, `pane.close`), or place any surface manually with `/layout split left extension <bundle-id>#<pane-id>`.

**Browser-safe keys:** Keep `onKey` bindings free of browser-reserved shortcuts (`Ctrl/Cmd+W`, `Ctrl/Cmd+T`, `Ctrl/Cmd+N`, `Ctrl/Cmd+L`, `Tab`, `Ctrl+Tab`) so your pane works identically in Terminal TUI and Browser WebUI.

</div>

<div id="tui-status" data-tab="Status item">

For a bundle that supplies a `workers` array in its session projection, add `tui.status_item` and `tui.extension_state.read` to the manifest. Place this registration inside `activate(api)`. The badge stays hidden when no workers are active.

```ts
api.registerStatusItem({
  id: "workers",
  label: "Workers",
  priority: 10,
  render: () => {
    const count = api.extensionState.get<{ workers?: { id: string }[] }>()?.workers?.length ?? 0
    return count > 0 ? `${count} active` : null
  },
})
```

</div>

</div>

### Custom Tool-Call Renderers

Use `api.registerToolRenderer` for tools supplied by your bundle. Grant `tui.render` to register the renderer and `tui.transcript.read` to access tool input, output and errors. Return `null` or `undefined` to keep the default card.

<details class="guide-detail">
<summary>Example renderer for an inspect tool</summary>

```ts
import { asRecord, defineTuiExtension, unwrapToolOutput } from "@hya/tui-sdk"

export default defineTuiExtension({
  activate(api) {
    api.registerToolRenderer({
      id: "inspect-card",
      tools: ["inspect"],
      // Optional: re-render automatically when child sessions or bundle projection state update
      watch: ["sessions", "extension_state"],
      render(call) {
        const args = asRecord(call.input)
        const output = unwrapToolOutput(call.output)
        return {
          summary: `Inspection · ${typeof args.target === "string" ? args.target : "workspace"}`,
          statusChip: call.status === "completed" ? "Ready" : "Inspecting",
          expandedByDefault: false,
          body: {
            kind: "text",
            text: typeof output === "string" ? output : "Waiting for results…",
          },
        }
      },
    })
  },
})
```

</details>

<details class="guide-detail">
<summary>Card caching, refresh triggers and output helpers</summary>

- **Pure, flicker-free caching:** Tool cards are cached per `(input, resultJson, width)` with stale-while-revalidate during streaming deltas and are **not** re-run on 200 ms `tui/context` ticks unless `watch` (`"sessions"` or `"extension_state"`) changes or `onAction` returns `{ invalidate: true }`.
- **Helpers:** `asRecord(value)` narrows unknown JSON to `Record<string, unknown>` (or `{}`), and `unwrapToolOutput(output)` unwraps `{ output: ... }` envelopes cleanly.

</details>

### Reading State & Calling Your Backend

The host restricts state reads and API calls to the current bundle ID. Paths cannot traverse directories with `..`.

<div class="docs-tabs" data-label="Access bundle data">

<div id="tui-state" data-tab="Projection">

**Folded projection state (`api.extensionState`):** Reads `Projection::extensions[bundleId]` synchronously via `api.extensionState.get<T>()` (updated live whenever your backend emits an `extensionEvent`) or asynchronously for any session via `api.extensionState.read<T>({ sessionId })`.

Use the synchronous value for rendering and the asynchronous read when you need a particular session.

</div>

<div id="tui-api" data-tab="HTTP routes">

**Bundle HTTP routes (`api.bundleApi`):** Calls your bundle's own `hya.v2` `BundleApi` routes (`api.bundleApi.get("/queue")`, `api.bundleApi.post("/approve", body, { sessionId })`).

Grant `tui.bundle_api` and implement the route in your bundle before calling it. For example, a bundle with a `POST /inspect` route can add this line inside the async `/worker` handler after validating `id`.

```ts
await api.bundleApi.post("/inspect", { sessionId: id })
```

The [viewer](#tui-entry) works without this optional call. See [Bundle endpoints](protocol-and-sdk.md#bundle-endpoints-bundleapi--extensionevents).

</div>

</div>

### Declarative `RenderNode` & `HostCommand` Shapes

<div class="docs-tabs" data-label="Rendering and host actions">

<div id="tui-nodes" data-tab="RenderNode">

Render callbacks return declarative `RenderNode` trees (capped at depth 32, 2,000 nodes, and 32 KiB per string).

Theme color tokens for `style.color`: `fg`, `muted`, `focus`, `heading`, `link`, `activity`, `success`, `warning`, `error`, `border` (or `#rrggbb`).

<details class="guide-detail">
<summary>Node shapes and transcript options</summary>

```ts
export type RenderNode =
  | { readonly kind: "text"; readonly text: string; readonly style?: TextStyle; readonly action?: NodeAction }
  | { readonly kind: "row" | "column"; readonly children: readonly RenderNode[]; readonly gap?: number }
  | { readonly kind: "box"; readonly children: readonly RenderNode[]; readonly title?: string; readonly border?: boolean; readonly padding?: number }
  | { readonly kind: "table"; readonly columns: readonly string[]; readonly rows: readonly (readonly string[])[] }
  | { readonly kind: "progress"; readonly value: number; readonly total: number; readonly label?: string }
  | { readonly kind: "slot" }
  | {
      readonly type: "transcript"      // helper: transcriptNode(sessionId, opts)
      readonly sessionId: string
      readonly follow?: boolean        // default true
      readonly scrollOffset?: number
      readonly maxMessages?: number    // 1..1000
      readonly compact?: boolean
    }
```

</details>

</div>

<div id="tui-actions" data-tab="HostCommand">

Action handlers (`onAction`), key handlers (`onKey`), and slash commands (`execute`) can return `{ notice?: string, commands?: readonly HostCommand[] }` to drive the host UI:

- **Pane control (`tui.panel`):** `pane.open`, `pane.pin`, `pane.close`, `pane.focus`
- **Backend calls (`tui.bundle_api`):** `bundle.api` (`GET` | `POST` | `PUT` | `PATCH` | `DELETE`, optional `token` delivered back to `onResult`)
- **Session & project navigation (`tui.session.control` / `tui.project.control`):** `session.open` (`exact: true` to open a child session directly), `session.menu`, `session.new_temporary`, `project.switch`, `project.menu`, `project.create`, `project.rename`, `project.set_roots`, `project.delete`, `fs.complete`
- **Overlay lifecycle:** `ui.open`, `ui.close`, `ui.release`

</div>

</div>

## Permissions Reference (`tui.permissions`)

Declare only the permissions your extension uses (inspect active permissions anytime with `/extensions` in the TUI).

<div class="docs-tabs" data-label="Permissions by feature">

<div id="tui-display" data-tab="UI">

| Permission | Grants access to |
| --- | --- |
| `tui.panel` | `registerPanel`, `registerPane`, and `pane.*` commands. |
| `tui.status_item` | `registerStatusItem` in the Context box and bottom status line. |
| `tui.render` | `registerToolRenderer`, `registerRenderer` (`tool_call`, `composer`), and `registerFormatter`. |
| `tui.action` | Clickable `NodeAction`s, `registerCommand`, and `registerInterceptor` (`submit`). |
| `tui.keys` | `onKey` keyboard events while your panel or pane is focused. |

</div>

<div id="tui-messages" data-tab="Session">

| Permission | Grants access to |
| --- | --- |
| `tui.transcript.read` | `context.transcript` (up to 50 recent messages) and tool-call `input` / `output` / `error`. |
| `tui.transcript.embed` | Host-virtualized `{ type: "transcript", sessionId }` nodes (rendered directly by the host without copying messages over IPC). |
| `tui.session.read` / `tui.sessions.read` | Active `context.session` metadata / `context.sessions` list. |
| `tui.interactions.read` | Read-only `context.interactions` inbox of pending permissions and questions visible to the TUI. Each item has `id`, `type`, and `title`, with optional `session`, `detail`, `options`, and `followerCount` (for grouped approvals). An empty inbox is `[]`; without the permission the field is omitted. |
| `tui.todos.read` / `tui.status.read` | `context.todos` / `context.status`. |

</div>

<div id="tui-files" data-tab="Workspace">

| Permission | Grants access to |
| --- | --- |
| `tui.workspace.read` / `tui.projects.read` | Active `context.workspace` / `context.projects` list. |
| `workspace.git.read` | `context.git` (`branch`, `HEAD`, `dirty`, `ahead`, `behind`). |
| `tui.session.control` / `tui.project.control` | `session.*` / `project.*` and `fs.complete` host commands. |
| `fs.read` | Read-only `api.fs.{read, list, stat, watch}` strictly inside active Project roots (`<= 1 MiB` per file). |

</div>

<div id="tui-data" data-tab="Bundle">

| Permission | Grants access to |
| --- | --- |
| `tui.extension_state.read` | `api.extensionState.get()` / `.read()` (confined to your `bundleId`). |
| `tui.bundle_api` | `api.bundleApi.*` and `{ command: "bundle.api" }` (confined to your `bundleId`). |

</div>

</div>

Remote extensions always run in the QuickJS VM. Check the connected backend before enabling a remote extension.

<details class="guide-detail">
<summary>Local trust and remote activation</summary>

Untrusted TUI extensions run inside a **QuickJS WebAssembly VM** with a 64 MiB memory limit, a 2-second per-call deadline, and no direct access to the network, shell, or environment variables. Local first-party bundles and local extensions you mark with `/extensions trust <bundle-id>` use JavaScriptCore's JIT under the same permission model. Every remote extension uses the VM, including entries the remote backend marks as first-party. When OS confinement is active, the extension host can read the SDK and the connected backend's extension cache in addition to system runtime files.

Remote extensions the backend marks as first-party can start automatically. Other remote extensions start `blocked` until you run `/extensions enable <bundle-id>` while connected to that backend. Enable preferences are backend-specific, and `/extensions trust` applies only to local extensions.

</details>

<details class="guide-detail">
<summary>OS sandbox modes and extension cache paths</summary>

Use `/extensions sandbox required` to refuse extensions if OS isolation is unavailable.
The default `/extensions sandbox best-effort` warns and continues in that case.
`/extensions sandbox disabled` skips OS isolation. On Linux and macOS the TUI
tries the local `hya __confine` launcher first, then a Bun launcher if needed.
Both use Landlock and seccomp on Linux and the system sandbox on macOS.

The extension cache stores local sources under `tui-extensions/local/node_modules/<digest>/` and remote sources under `tui-extensions/remote/<backend-hash>/node_modules/<digest>/`. After upgrading, the TUI fetches sources into the new layout as needed.

</details>

## Live Browser Preview & Testing

### Live Preview with `bun run dev`

Use a [Hya checkout](contributing.md#tui-development) with Bun and the TUI dependencies installed. From the repository root, open the TUI package directory. The mock backend requires no model credentials.

```sh
cd packages/hya-tui
```

<div class="docs-tabs" data-label="Development preview">

<div id="tui-browser" data-tab="Browser">

Replace the example path with the directory containing `bundle.yaml`.

```sh
bun run dev --bundle /path/to/your-bundle
```

Open `http://127.0.0.1:7681/`. The mock backend listens on `127.0.0.1:7680`. Use `--port` for the backend and `--tui-port` for the browser. Stop the current preview before starting another on the same ports.

</div>

<div id="tui-terminal" data-tab="Terminal">

Run the same development backend in the current terminal.

```sh
bun run dev --terminal --bundle /path/to/worker-ui
```

</div>

<div id="tui-seed" data-tab="Seed data">

In `packages/hya-tui`, create `seed.ts` to provide a sample session and a worker count for the optional status item.

```ts
import type { FakeBackendSeed } from "./test/support/mockBackend"

export default {
  sessions: [{
    id: "hysec_1",
    agent: "hya-main",
    workdir: "/workspace",
    projectId: "prj_work",
    kind: "SESSION_KIND_PROJECT",
    extensions: { "acme/worker-ui": { workers: [{ id: "hysec_1" }] } },
  }],
} satisfies FakeBackendSeed
```

```sh
bun run dev --bundle /path/to/worker-ui --seed ./seed.ts
```

Open the browser preview and enter `/worker hysec_1`. The transcript can be empty because the seed has no messages.

</div>

</div>

<details class="guide-detail">
<summary>Preview with a real backend</summary>

From the repository root, use the compiled debug binary and a project with the bundle installed. This command starts a real session and uses your configured backend.

```sh
HYA_BIN=target/debug/hya bun packages/hya-tui-web/src/main.ts --port 7681 -- \
  bun packages/hya-tui/src/main.ts --dir "$PWD"
```

</details>

### Testing with `testRender`

Use `testRender` from `@opentui/solid` for an isolated `RenderTree`. Use `renderApp` to exercise slash commands and pane layout against `FakeBackend`. The example below uses the same `seed.ts` as the [seeded preview](#tui-seed).

<details class="guide-detail">
<summary>Complete worker viewer test</summary>

In `packages/hya-tui/test`, create `worker-ui.test.tsx`. Replace the bundle path with the directory holding the two viewer files.

```tsx
import { expect, test } from "bun:test"
import { renderApp } from "./support/appHarness"
import { tuiCatalogEntry } from "./support/mockBackend"
import seed from "../seed"

test("worker opens a transcript pane", async () => {
  const app = await renderApp({
    width: 120,
    height: 36,
    preset: "workspace",
    loadExtensions: true,
    seed: {
      ...seed,
      tuiExtensions: [tuiCatalogEntry("/path/to/worker-ui")],
    },
    startup: { continue: false, session: "hysec_1" },
  })
  try {
    await app.submit("/worker hysec_1")
    await app.waitForText("Worker hysec_1")
    expect(app.frame()).toContain("Worker hysec_1")
  } finally {
    await app.dispose()
  }
})
```

</details>

Run the test from `packages/hya-tui`. The assertion waits for the pane heading, so it checks that the extension rendered after handling the command.

```sh
bun test ./test/worker-ui.test.tsx
```
