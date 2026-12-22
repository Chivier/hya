import { describe, expect, test } from "bun:test"
import { HyaClient } from "../src/client"
import { createCommandRegistry, type AppActions } from "../src/commands"
import type { KeyLike } from "../src/keys"
import { createAppStore } from "../src/state/store"
import { commonListKey, createViewsController, defaultModelRef, errorText, invalidEffortSuffix, offlineProviderId, parseDiff, serverStateText, settleId, stepId, viewKeyHelp } from "../src/views/views"
import { FakeBackend } from "./support/mockBackend"

const k = (name: string, opts: Partial<KeyLike> = {}): KeyLike => ({ name, ctrl: false, meta: false, shift: false, sequence: name.length === 1 ? name : "", ...opts })

describe("Generic ListDetail primitives", () => {
  test("stepId, settleId, and commonListKey handle navigation, filtering, detail, and Esc", () => {
    const ids = ["a", "b", "c"]
    expect(stepId(ids, "a", 1)).toBe("b")
    expect(stepId(ids, "a", -1)).toBe("c")
    expect(stepId(ids, "a", -1, false)).toBe("a")
    expect(settleId(ids, "missing")).toBe("a")
    expect(settleId(ids, "b")).toBe("b")
    expect(settleId([], "b")).toBe("b")

    const base: { screen: "list" | "detail"; selected?: string; filter: string; filtering: boolean } = { screen: "list", selected: "a", filter: "", filtering: false }
    const down = commonListKey(base, k("down"), ids, { hasDetail: true })
    expect(down.type === "update" && down.view.selected).toBe("b")
    const det = commonListKey(base, k("return"), ids, { hasDetail: true })
    expect(det.type === "update" && det.view.screen).toBe("detail")
    const fStart = commonListKey(base, k("/"), ids)
    expect(fStart.type === "update" && fStart.view.filtering).toBe(true)
    const fChar = commonListKey({ ...base, filtering: true }, k("x"), ids)
    expect(fChar.type === "update" && fChar.view.filter).toBe("x")
    const fBack = commonListKey({ ...base, filtering: true, filter: "xy" }, k("backspace"), ids)
    expect(fBack.type === "update" && fBack.view.filter).toBe("x")
    const fEnd = commonListKey({ ...base, filtering: true, filter: "x" }, k("return"), ids)
    expect(fEnd.type === "update" && fEnd.view.filtering).toBe(false)
    const fClear = commonListKey({ ...base, filter: "x" }, k("escape"), ids)
    expect(fClear.type === "update" && fClear.view.filter).toBe("")
    expect(commonListKey(base, k("escape"), ids)).toEqual({ type: "close" })
    expect(commonListKey({ ...base, busy: { label: "Loading", startedAt: 0 } }, k("escape"), ids)).toEqual({ type: "cancelBusy" })
    expect(viewKeyHelp).toHaveLength(7)
  })

  test("view helpers parse diff hunks, provider/server statuses, and effort suffixes", () => {
    expect(offlineProviderId).toBe("hya")
    expect(serverStateText("MCP_SERVER_STATE_CONNECTED")).toBe("connected")
    expect(defaultModelRef({ pendingModel: "openai/gpt-5", agents: [], models: [] })).toBe("openai/gpt-5")
    const models = [{ id: "openai/gpt-5", reasoning: true, reasoningVariants: ["low", "high"] }]
    expect(invalidEffortSuffix("openai/gpt-5#high", models)).toBeUndefined()
    expect(invalidEffortSuffix("openai/gpt-5#ultra", models)).toBeDefined()
    expect(errorText(new Error("oops"))).toBe("oops")

    const diff = parseDiff([
      "diff --git a/src/a.ts b/src/a.ts",
      "--- a/src/a.ts",
      "+++ b/src/a.ts",
      "@@ -1,2 +1,3 @@",
      " line1",
      "-old",
      "+new1",
      "+new2",
    ].join("\n"))
    expect(diff).toHaveLength(1)
    expect(diff[0]?.path).toBe("src/a.ts")
    expect(diff[0]?.additions).toBe(2)
    expect(diff[0]?.deletions).toBe(1)
  })
})

describe("Views controller across all 7 ListDetail views", () => {
  const setup = () => {
    const backend = new FakeBackend({
      mcpServers: [{ name: "docs", state: "MCP_SERVER_STATE_CONNECTED", tools: ["search"] }],
      skills: [{ name: "review", description: "Review code", source: "workspace", content: "# Review\nSteps here." }],
      savedRules: [{ id: "rule-1", permission: "allow", tool: "bash", pattern: "git status" }],
      diff: "diff --git a/a.ts b/a.ts\n--- a/a.ts\n+++ a/a.ts\n@@ -1 +1 @@\n-old\n+new\n",
    })
    const store = createAppStore()
    store.set("providers", [{ id: "fake", name: "Fake", kind: "openai", auth: "AUTH_STATUS_CREDENTIALED", modelCount: 1 }])
    store.set("models", [{ id: "fake/model", providerId: "fake", modelId: "model", displayName: "Model" }])
    store.set("savedRules", [{ id: "rule-1", permission: "allow", tool: "bash", pattern: "git status" }])
    const client = new HyaClient("http://127.0.0.1:9999", backend.directory, backend.fetcher)
    const views = createViewsController({
      store,
      client,
      directory: backend.directory,
      ui: {},
      refresh: async () => {},
      openPicker: () => {},
      selectAgent: async () => {},
      readSkills: async () => ({ skills: [], diagnostics: [] }),
      fillInput: () => {},
      copyText: () => true,
      refreshExtensions: async () => {},
      savePreferences: () => {},
      pickModel: () => {},
    })
    return { backend, store, client, views }
  }

  test("opens and navigates providers view with filter, form open, and Esc close", () => {
    const { store, views } = setup()
    views.open("providers")
    expect(store.state.activeView?.kind).toBe("providers")
    views.key(k("down"))
    views.key(k("/"))
    views.key(k("f"))
    views.key(k("return"))
    expect(store.state.activeView?.filter).toBe("f")
    views.key(k("escape"))
    expect(store.state.activeView?.filter).toBe("")
    views.key(k("escape"))
    expect(store.state.activeView).toBeUndefined()
  })

  test("opens MCP, Skills, Bundles, Agents, Rules, and Diff views cleanly", () => {
    const { store, views } = setup()
    for (const kind of ["mcp", "skills", "bundles", "agents", "rules", "diff"] as const) {
      views.open(kind)
      expect(store.state.activeView?.kind).toBe(kind)
      views.close()
      expect(store.state.activeView).toBeUndefined()
    }
  })

  test("/effort reports the level the session still sends after a provider refusal", async () => {
    const store = createAppStore()
    const refused = { id: "s", agent: "a", workdir: "/w", lastSeq: "1", model: { providerId: "openai", modelId: "gpt-5" }, effortSource: "EFFORT_SOURCE_PREFERENCE" as const, effectiveEffort: "high" }
    store.openSession(refused)
    const client = new HyaClient("http://127.0.0.1:9999", "", async (_url, request) => Response.json(request?.method === "PUT" ? { effort: "max" } : refused))
    const actions = { refresh: async () => {} } as unknown as AppActions
    const reg = createCommandRegistry()
    await reg.dispatch("/effort max", { store, client, actions })
    expect(store.state.status).toBe('⚠ Thinking effort "max" is not supported by openai/gpt-5; downgraded to "high"')
    await reg.dispatch("/effort high", { store, client, actions })
    expect(store.state.status).toBe("Thinking effort → high")
  })
})
