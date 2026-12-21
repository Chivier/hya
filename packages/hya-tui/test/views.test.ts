import { describe, expect, test } from "bun:test"
import { HyaClient } from "../src/client"
import { createCommandRegistry, type AppActions } from "../src/commands"
import type { KeyLike } from "../src/keys"
import { canonicalEffort, createAppStore, effortChoices, isKnownEffort } from "../src/state/store"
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
    expect(invalidEffortSuffix("openai/gpt-5#presist", models)).toBeDefined()
    expect(invalidEffortSuffix("openai/gpt-5#", models)).toBe("")
    expect(canonicalEffort("presist")).toBe("persistent")
    expect(canonicalEffort("persist")).toBe("persistent")

    const chatgptProviders = [{ id: "chatgpt", name: "ChatGPT", kind: "openai-chatgpt" }]
    const chatgptModels = [
      { id: "chatgpt/gpt-6.3-astra", providerId: "chatgpt", modelId: "gpt-6.3-astra", reasoning: true, reasoningVariants: ["low", "medium", "high", "xhigh", "max", "ultra", "persistent"] },
      { id: "chatgpt/gpt-5.2", providerId: "chatgpt", modelId: "gpt-5.2", reasoning: true, reasoningVariants: ["none", "low", "medium", "high", "xhigh"] },
    ]
    expect(effortChoices(chatgptModels[0], "openai-chatgpt")).toEqual(["low", "medium", "high", "xhigh", "max", "ultra", "persistent"])
    expect(isKnownEffort(chatgptModels[0], "max", "openai-chatgpt")).toBe(true)
    expect(isKnownEffort(chatgptModels[0], "ultra", "openai-chatgpt")).toBe(true)
    expect(isKnownEffort(chatgptModels[0], "presist", "openai-chatgpt")).toBe(true)
    expect(isKnownEffort(chatgptModels[0], "none", "openai-chatgpt")).toBe(false)
    expect(isKnownEffort(chatgptModels[1], "max", "openai-chatgpt")).toBe(false)
    expect(isKnownEffort(chatgptModels[1], "ultra", "openai-chatgpt")).toBe(false)
    expect(isKnownEffort(chatgptModels[1], "presist", "openai-chatgpt")).toBe(false)
    expect(invalidEffortSuffix("chatgpt/gpt-6.3-astra#presist", chatgptModels, chatgptProviders)).toBeUndefined()
    expect(invalidEffortSuffix("chatgpt/gpt-5.2#max", chatgptModels, chatgptProviders)).toBe("max")
    expect(invalidEffortSuffix("chatgpt/gpt-5.2#ultra", chatgptModels, chatgptProviders)).toBe("ultra")
    expect(invalidEffortSuffix("chatgpt/gpt-5.2#presist", chatgptModels, chatgptProviders)).toBe("presist")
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

  test("/effort and /model validate openai-chatgpt max, ultra, persistent/presist and reject unsupported combinations", async () => {
    const backend = new FakeBackend()
    const store = createAppStore()
    store.set("providers", [
      { id: "chatgpt", name: "ChatGPT", kind: "openai-chatgpt", auth: "AUTH_STATUS_CREDENTIALED", modelCount: 2 },
      { id: "grok", name: "Grok", kind: "grok-build", auth: "AUTH_STATUS_CREDENTIALED", modelCount: 1 },
      { id: "openai", name: "OpenAI", kind: "openai", auth: "AUTH_STATUS_CREDENTIALED", modelCount: 1 },
    ])
    store.set("models", [
      { id: "chatgpt/gpt-6.3-astra", providerId: "chatgpt", modelId: "gpt-6.3-astra", reasoning: true, reasoningVariants: ["low", "medium", "high", "xhigh", "max", "ultra", "persistent"] },
      { id: "chatgpt/gpt-5.2", providerId: "chatgpt", modelId: "gpt-5.2", reasoning: true, reasoningVariants: ["none", "low", "medium", "high", "xhigh"] },
      { id: "grok/grok-4.5", providerId: "grok", modelId: "grok-4.5", reasoning: true, reasoningVariants: ["low", "medium", "high"] },
      { id: "openai/gpt-5", providerId: "openai", modelId: "gpt-5", reasoning: true, reasoningVariants: ["low", "medium", "high"] },
    ])
    store.set("pendingModel", "chatgpt/gpt-6.3-astra")
    const client = new HyaClient("http://127.0.0.1:9999", backend.directory, backend.fetcher)
    const actions = { refresh: async () => {} } as unknown as AppActions
    const reg = createCommandRegistry()

    await reg.dispatch("/effort max", { store, client, actions })
    expect(store.state.status).toBe("Thinking effort → max")
    await reg.dispatch("/effort ultra", { store, client, actions })
    expect(store.state.status).toBe("Thinking effort → ultra")
    await reg.dispatch("/effort presist", { store, client, actions })
    expect(store.state.status).toBe("Thinking effort → persistent")

    await reg.dispatch("/model chatgpt/gpt-6.3-astra#presist", { store, client, actions })
    expect(store.state.pendingModel).toBe("chatgpt/gpt-6.3-astra#persistent")

    store.set("pendingModel", "chatgpt/gpt-5.2")
    await expect(reg.dispatch("/effort max", { store, client, actions })).rejects.toThrow("Unknown thinking effort max for chatgpt/gpt-5.2")
    await expect(reg.dispatch("/effort ultra", { store, client, actions })).rejects.toThrow("Unknown thinking effort ultra for chatgpt/gpt-5.2")
    await expect(reg.dispatch("/effort presist", { store, client, actions })).rejects.toThrow("Unknown thinking effort presist for chatgpt/gpt-5.2")
    await expect(reg.dispatch("/model chatgpt/gpt-5.2#ultra", { store, client, actions })).rejects.toThrow("Unknown thinking effort ultra for chatgpt/gpt-5.2")
    await expect(reg.dispatch("/model openai/gpt-5#ultra", { store, client, actions })).rejects.toThrow("Unknown thinking effort ultra for openai/gpt-5")

    store.set("pendingModel", "grok/grok-4.5")
    await reg.dispatch("/effort high", { store, client, actions })
    expect(store.state.status).toBe("Thinking effort → high")
    await expect(reg.dispatch("/effort none", { store, client, actions })).rejects.toThrow("Unknown thinking effort none for grok/grok-4.5")
    await expect(reg.dispatch("/effort max", { store, client, actions })).rejects.toThrow("Unknown thinking effort max for grok/grok-4.5")
    await expect(reg.dispatch("/model grok/grok-4.5#xhigh", { store, client, actions })).rejects.toThrow("Unknown thinking effort xhigh for grok/grok-4.5")
  })
})
