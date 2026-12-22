import { describe, expect, test } from "bun:test"
import { HyaClient, type SessionInfo } from "../src/client"
import { createCommandRegistry, type AppActions } from "../src/commands"
import type { KeyLike } from "../src/keys"
import { canonicalEffort, createAppStore, effortChoices, effortPickWarning, isKnownEffort } from "../src/state/store"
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
    // The backend steps a known effort down, whatever the model lists. Only an unknown one is refused.
    for (const effort of ["ultra", "presist", "minimal", "none"]) expect(invalidEffortSuffix(`openai/gpt-5#${effort}`, models)).toBeUndefined()
    expect(invalidEffortSuffix("openai/gpt-5#bogus", models)).toBe("bogus")
    expect(isKnownEffort({ id: "openai/gpt-4o", reasoning: false }, "high")).toBe(true)
    expect(invalidEffortSuffix("openai/gpt-5#", models)).toBe("")
    expect(canonicalEffort("presist")).toBe("persistent")
    expect(canonicalEffort("persist")).toBe("persistent")

    expect(effortChoices({ id: "chatgpt/gpt-6.3-astra", reasoning: true, reasoningVariants: ["low", "max", "ultra"] })).toEqual(["none", "low", "max", "ultra"])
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

  test("/effort and /model send every known effort, warn when the backend lowers it, and refuse unknown ones", async () => {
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
    let lowered: string | undefined
    const sent: string[] = []
    const client = new HyaClient("http://127.0.0.1:9999", backend.directory, async (url, request) => {
      if (lowered === undefined || request?.method !== "PUT") return backend.fetcher(url, request)
      sent.push(JSON.parse(String(request.body)).effort)
      return Response.json({ effort: lowered })
    })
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
    // `#default` names no effort, so it is neither sent nor reported as lowered.
    await reg.dispatch("/model chatgpt/gpt-6.3-astra#default", { store, client, actions })
    expect(store.state.pendingModel).toBe("chatgpt/gpt-6.3-astra")
    expect(effortPickWarning("chatgpt/gpt-6.3-astra#default", { id: "s", effectiveEffort: "high" } as SessionInfo)).toBeUndefined()

    // Every provider kind takes the same path.
    for (const [base, effort, effective] of [
      ["chatgpt/gpt-5.2", "max", "xhigh"], ["chatgpt/gpt-5.2", "ultra", "xhigh"], ["chatgpt/gpt-5.2", "persistent", "xhigh"],
      ["grok/grok-4.5", "max", "high"], ["grok/grok-4.5", "minimal", "low"], ["openai/gpt-5", "ultra", "high"],
    ] as const) {
      store.set("pendingModel", base)
      lowered = effective
      await reg.dispatch(`/effort ${effort}`, { store, client, actions })
      expect(sent.pop()).toBe(effort)
      expect(store.state.status).toBe(`⚠ Thinking effort "${effort}" is not supported by ${base}; downgraded to "${effective}"`)
      await reg.dispatch(`/model ${base}#${effort}`, { store, client, actions })
      expect(store.state.pendingModel).toBe(`${base}#${effort}`)
      await expect(reg.dispatch("/effort bogus", { store, client, actions })).rejects.toThrow(`Unknown thinking effort bogus for ${base}`)
      await expect(reg.dispatch(`/model ${base}#bogus`, { store, client, actions })).rejects.toThrow(`Unknown thinking effort bogus for ${base}`)
    }

    // An agent effort is stored as given. The session says what its model gets.
    const session = { id: "s", agent: "a", workdir: "/w", lastSeq: "1", model: { providerId: "openai", modelId: "gpt-5" }, effortSource: "EFFORT_SOURCE_AGENT" as const }
    store.openSession(session)
    const agentClient = new HyaClient("http://127.0.0.1:9999", "", async (_url, request) => Response.json(request?.method === "PUT" ? { agentId: "a", effort: "ultra" } : { ...session, effectiveEffort: "high" }))
    await reg.dispatch("/effort ultra", { store, client: agentClient, actions })
    expect(store.state.status).toBe('⚠ Thinking effort "ultra" is not supported by openai/gpt-5; downgraded to "high"')

    // The model lists `max`, but its provider refused it earlier in this session.
    const refused = { ...session, effortSource: "EFFORT_SOURCE_PREFERENCE" as const, effectiveEffort: "high" }
    store.syncSession(refused)
    const refusedClient = new HyaClient("http://127.0.0.1:9999", "", async (_url, request) => Response.json(request?.method === "PUT" ? { effort: "max" } : refused))
    await reg.dispatch("/effort max", { store, client: refusedClient, actions })
    expect(store.state.status).toBe('⚠ Thinking effort "max" is not supported by openai/gpt-5; downgraded to "high"')
    await reg.dispatch("/effort high", { store, client: refusedClient, actions })
    expect(store.state.status).toBe("Thinking effort → high")
  })
})
