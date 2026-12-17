import { afterEach, expect, spyOn, test } from "bun:test"
import { readFile, writeFile } from "node:fs/promises"
import path from "node:path"
import { hookRegistrationsFrom, runChatParamsHooks, runToolExecuteAfterHooks, runToolExecuteBeforeHooks } from "../src/hooks"
import { loadExtensionContributions, type ExtensionHooks } from "../src/loader"
import { cleanupTempDirs, initializeRequest, makeTempDir, runAdapterInProcess, shutdownRequest } from "./helpers"

afterEach(cleanupTempDirs)
const writeExt = async (name: string, body: string) => { const r = await makeTempDir(), f = path.join(r, `${name}.ts`); await writeFile(f, body); return f }
const beforeBase = { session: "s1", message: "m1", call: "c1", tool: "bash" }
const afterBase = { session: "s1", message: "m1", call: "c1", tool: "read", input: { filePath: "README.md" } }

test("initialize declares wire hooks and event notifications deliver raw envelopes", async () => {
  const root = await makeTempDir(), marker = path.join(root, "ev.json"), ext = path.join(root, "ext.ts")
  await writeFile(ext, `import { writeFile } from "node:fs/promises"\nexport default { id: "ev", server: async () => ({
    event: async (env) => { await writeFile(${JSON.stringify(marker)}, JSON.stringify(env)) },
    "tool.execute.before": async () => {}, "permission.ask": async () => "defer",
  }) }`)
  const envelope = { seq: 9, ts_millis: 12, event: { type: "session_unarchived", session: "session-1" } }
  const res = await runAdapterInProcess([initializeRequest(1), { jsonrpc: "2.0", method: "event", params: { envelope } }, shutdownRequest(2)], { argv: ["--bundle-extension", ext] })
  expect(res[0]?.result).toMatchObject({ hooks: [{ name: "event" }, { name: "tool.execute.before" }, { name: "permission.ask" }] })
  expect(JSON.parse(await readFile(marker, "utf8"))).toEqual(envelope)
})

test("text rewrite and chat.params hooks dispatch over adapter stdio", async () => {
  const ext = await writeExt("wired", `export default { id: "w", server: async () => ({
    "message.user.before": async (p) => p.text + " (checked)",
    "experimental.text.complete": async (p) => p.text + "!",
    "command.execute.before": async () => "rewritten",
    "chat.params": async (p) => ({ ...p.request, temperature: 0, extra: { ...p.request.extra, "x-plugin": "live" } }),
  }) }`)
  const res = await runAdapterInProcess([
    initializeRequest(1),
    { jsonrpc: "2.0", id: 2, method: "hook/message.user.before", params: { session: "s", text: "hello" } },
    { jsonrpc: "2.0", id: 3, method: "hook/experimental.text.complete", params: { session: "s", message: "m", part: "p", text: "done" } },
    { jsonrpc: "2.0", id: 4, method: "hook/command.execute.before", params: { session: "s", command: "review", arguments: "commit", text: "original" } },
    { jsonrpc: "2.0", id: 5, method: "hook/chat.params", params: { session: "s", message: "m", request: { model: "m", temperature: 1, extra: { "x-host": "kept" } } } },
    shutdownRequest(6),
  ], { argv: ["--bundle-extension", ext] })
  expect(res[1]?.result).toEqual({ outcome: "continue", text: "hello (checked)" })
  expect(res[2]?.result).toEqual({ outcome: "continue", text: "done!" })
  expect(res[3]?.result).toEqual({ outcome: "continue", text: "rewritten" })
  expect(res[4]?.result).toEqual({ outcome: "continue", patch: { temperature: 0, extra: { "x-host": "kept", "x-plugin": "live" } } })
})

test("tool.execute.before folds inputs, vetoes on outcome or throw, routes matchers/grants, and preserves overlapping order", async () => {
  const fold: ExtensionHooks[] = [
    { "tool.execute.before": function (p: { input: number }, _u: unknown) { expect(arguments.length).toBe(1); return { input: p.input + 1 } } },
    { "tool.execute.before": (p: { input: number }) => ({ input: p.input * 2 }) },
  ]
  expect(await runToolExecuteBeforeHooks(fold, { ...beforeBase, input: 3 })).toEqual({ outcome: "continue", input: 8 })
  expect(await runToolExecuteBeforeHooks([{ "tool.execute.before": () => ({ outcome: "veto", reason: "blocked" }) }], { ...beforeBase, input: {} })).toEqual({ outcome: "veto", reason: "blocked" })
  expect(await runToolExecuteBeforeHooks([{ "tool.execute.before": () => { throw new Error("boom") } }], { ...beforeBase, input: {} })).toEqual({ outcome: "veto", reason: "boom" })

  const routed: ExtensionHooks[] = [
    { "tool.execute.before.registration": { matcher: "read", cache_grants: true }, "tool.execute.before": () => ({ outcome: "grant", directory: "docs" }) },
    { "tool.execute.before.registration": { matcher: "edit|write" }, "tool.execute.before": () => ({ outcome: "veto", reason: "read-only" }) },
  ]
  expect(await runToolExecuteBeforeHooks(routed, { ...beforeBase, tool: "read", matcher: "read", input: {} })).toEqual({ outcome: "grant", directory: "docs" })
  expect(await runToolExecuteBeforeHooks(routed, { ...beforeBase, tool: "write", matcher: "edit|write", input: {} })).toEqual({ outcome: "veto", reason: "read-only" })

  const calls: string[] = []
  const overlap: ExtensionHooks[] = [
    { "tool.execute.before.registration": { matcher: "r*" }, "tool.execute.before": () => { calls.push("A"); return { input: "A" } } },
    { "tool.execute.before.registration": { matcher: "*" }, "tool.execute.before": ({ input }: { input: unknown }) => { calls.push("B"); expect(input).toBe("A"); return { outcome: "veto", reason: "B" } } },
    { "tool.execute.before.registration": { matcher: "r*" }, "tool.execute.before": () => { calls.push("C"); return { outcome: "veto", reason: "C" } } },
  ]
  const regs = hookRegistrationsFrom(overlap)
  expect(regs.map(({ matcher, registration_id }) => [matcher, registration_id])).toEqual([["r*", "0"], ["*", "1"], ["r*", "2"]])
  let input: unknown = {}, veto: string | undefined
  for (const { matcher, registration_id } of regs) {
    const out = await runToolExecuteBeforeHooks(overlap, { ...beforeBase, tool: "read", input, matcher, registration_id })
    if (out.outcome === "veto") { veto = out.reason; break }
    if (out.outcome === "continue") input = out.input
  }
  expect(veto).toBe("B"); expect(calls).toEqual(["A", "B"])
})

test("tool.execute.after folds ok results, preserves err results, handles null matchers, and logs invalid returns", async () => {
  const okChain: ExtensionHooks[] = [
    { "tool.execute.after": function (p: { result: { output: number } }, _u: unknown) { expect(arguments.length).toBe(1); return { status: "ok", output: p.result.output + 1 } } },
    { "tool.execute.after": (p: { result: { output: number } }) => ({ status: "ok", output: p.result.output * 2 }) },
  ]
  expect(await runToolExecuteAfterHooks(okChain, { ...afterBase, result: { status: "ok", output: 3 } })).toEqual({ outcome: "continue", result: { status: "ok", output: 8 } })
  const errRes = { status: "err" as const, message: "denied" }
  expect(await runToolExecuteAfterHooks([{ "tool.execute.after": () => ({ status: "ok", output: "masked" }) }], { ...afterBase, result: errRes })).toEqual({ outcome: "continue", result: errRes })

  const nullHooks: ExtensionHooks[] = [{ "tool.execute.before.registration": { matcher: null }, "tool.execute.before": () => ({ outcome: "veto", reason: "wc" }), "tool.execute.after.registration": { matcher: null }, "tool.execute.after": () => ({ status: "ok", output: "wc", time_ms: 0 }) }]
  expect(hookRegistrationsFrom(nullHooks)).toEqual([{ name: "tool.execute.before", registration_id: "0" }, { name: "tool.execute.after", registration_id: "0" }])
  expect(await runToolExecuteAfterHooks(nullHooks, { ...afterBase, matcher: null, result: { status: "ok", output: "orig", time_ms: 0 } })).toEqual({ outcome: "continue", result: { status: "ok", output: "wc", time_ms: 0 } })

  const spec = new URL("./fixtures/invalid-returns.ts", import.meta.url).pathname
  const loaded = await loadExtensionContributions([spec], {})
  const fixtures = await Bun.file(new URL("../../../../tests/fixtures/hook-wire.json", import.meta.url)).json()
  const spy = spyOn(console, "error").mockImplementation(() => {})
  try {
    await runChatParamsHooks(loaded.hooks, fixtures["chat.params"].params)
    await runToolExecuteAfterHooks(loaded.hooks, fixtures["tool.execute.after"].params)
    expect(spy).toHaveBeenCalledTimes(2)
    expect(spy.mock.calls[0]?.[0]).toContain("chat.params")
    expect(spy.mock.calls[1]?.[0]).toContain("tool.execute.after")
    for (const c of spy.mock.calls) expect(c[0]).toContain(spec)
  } finally { spy.mockRestore() }
})

test("chat.params handles lineage, legacy headers/wrapped requests, frozen shared history, and throwing isolation", async () => {
  const ext = await writeExt("lineage", `export default { id: "l", server: async () => ({ "chat.params": async (p) => ({ ...p.request, model: (p.agent ?? "none") + "@" + (p.root_session ?? "none") }) }) }`)
  const res = await runAdapterInProcess([
    initializeRequest(1),
    { jsonrpc: "2.0", id: 2, method: "hook/chat.params", params: { session: "child", root_session: "root", agent: "explore", message: "m", request: { model: "x" } } },
    { jsonrpc: "2.0", id: 3, method: "hook/chat.params", params: { session: "legacy", message: "m", request: { model: "x" } } },
    { jsonrpc: "2.0", id: 4, method: "hook/chat.params", params: { session: "s", root_session: 7, message: "m", request: { model: "x" } } },
    shutdownRequest(5),
  ], { argv: ["--bundle-extension", ext] })
  expect(res.find((r) => r.id === 2)?.result).toEqual({ outcome: "continue", patch: { model: "explore@root" } })
  expect(res.find((r) => r.id === 3)?.result).toEqual({ outcome: "continue", patch: { model: "none@none" } })
  expect(res.find((r) => r.id === 4)?.error?.message).toBe("invalid chat.params params")

  for (const [ret, extra] of [
    [{ system: "edited", headers: { "x-legacy": "yes" } }, { "x-legacy": "yes" }],
    [{ outcome: "continue", request: { system: "wrapped", messages: [], tools: [], headers: { "x-legacy": "yes" } }, system: "edited" }, { "x-legacy": "yes" }],
    [{ request: { headers: { "x-legacy": "yes" } }, system: "edited", extra: { "x-explicit": "yes" } }, { "x-explicit": "yes" }],
  ] as const) {
    expect(await runChatParamsHooks([{ "chat.params": () => ret }], { session: "s", message: "m", request: { model: "m" } })).toEqual({ outcome: "continue", patch: { system: "edited", extra } })
  }

  const first = { role: "user", id: "first", parts: [{ type: "text", id: "p1", text: "first" }] } as const
  const last = { role: "user", id: "last", parts: [{ type: "text", id: "p2", text: "original" }] } as const
  const tools = [{ name: "lookup", description: "Lookup", input_schema: { type: "object" } }]
  const extra = { "x-test": "original" }
  const messages = [first, last]
  let seen: { messages: unknown; tools: unknown; extra: Record<string, string> } | undefined
  const reply = await runChatParamsHooks([
    { "chat.params.scope": "last_message", "chat.params": ({ request }: { request: { messages: { parts: { text: string }[] }[] } }) => { request.messages[0]!.parts[0]!.text = "leaked"; throw new Error("discard") } },
    { "chat.params.scope": "full_history", "chat.params": ({ request }: { request: { messages: (typeof first | typeof last)[]; tools: typeof tools; extra: Record<string, string> } }) => { seen = request; request.extra["x-test"] = "local"; return { system: request.messages.map((m) => m.parts[0].text).join(", ") } } },
  ], { session: "s", message: "m", scope: "full_history", request: { model: "m", tools, messages, extra } })
  expect(seen?.messages).toBe(messages); expect(seen?.tools).toBe(tools)
  expect(Object.isFrozen(last.parts[0])).toBe(true); expect(Object.isFrozen(tools[0]?.input_schema)).toBe(true)
  expect(extra["x-test"]).toBe("original"); expect(last.parts[0].text).toBe("original")
  expect(reply).toEqual({ outcome: "continue", patch: { system: "first, original" } })
})

test("chat.params rejects a legacy top_p reply without applying its temperature edit", async () => {
  const params = { session: "s", message: "m", request: { model: "m", temperature: 0.2 } }
  const spy = spyOn(console, "error").mockImplementation(() => {})
  try {
    const reply = await runChatParamsHooks([
      { "chat.params": () => ({ outcome: "continue", request: { top_p: 0.25, temperature: 0.5 } }) },
    ], params)
    expect(reply).toEqual({ outcome: "continue", patch: {} })
    expect(spy).toHaveBeenCalledTimes(1)
    expect(spy.mock.calls[0]?.[0]).toContain("chat.params: invalid return")
  } finally { spy.mockRestore() }
})

test("chat.params accepts a legacy null top_p placeholder", async () => {
  const reply = await runChatParamsHooks([
    { "chat.params": () => ({ outcome: "continue", request: { top_p: null, temperature: 0.5 } }) },
  ], { session: "s", message: "m", request: { model: "m", temperature: 0.2 } })
  expect(reply).toEqual({ outcome: "continue", patch: { temperature: 0.5 } })
})

test("chat.params full_history negotiates a 2.41 MB rewrite over adapter stdio", async () => {
  const ext = await writeExt("history", `export default { id: "h", server: async () => ({
    "chat.params.scope": "full_history",
    "chat.params": ({ request }) => ({ ...request, messages: request.messages.map((m) => ({ ...m, parts: m.parts.map((p) => ({ ...p, text: p.text + " rewritten" })) })) }),
  }) }`)
  const text = "x".repeat(2_410_000)
  const replies = await runAdapterInProcess([
    initializeRequest(1),
    { jsonrpc: "2.0", id: 2, method: "hook/chat.params", params: { session: "s", message: "m", scope: "full_history", request: { model: "m", tools: [], messages: [{ id: "u", role: "user", parts: [{ id: "p", type: "text", text }] }] } } },
    shutdownRequest(3),
  ], { argv: ["--bundle-extension", ext] })
  expect(replies[0]?.result).toMatchObject({ hooks: [{ name: "chat.params", scope: "full_history" }] })
  expect(replies[1]?.result).toEqual({ outcome: "continue", patch: { messages: [{ id: "u", role: "user", parts: [{ id: "p", type: "text", text: text + " rewritten" }] }] } })
})

test("permission.ask and permission.approve pass params verbatim, pick first non-defer, defer on fallback, and reject bad params", async () => {
  const askExt = await writeExt("ask", `export default { id: "ask", server: async () => ({
    "permission.ask": async (p) => p.action === "bash" && p.resource.value === "git status" ? { outcome: "reject", feedback: "not today" } : p.action === "edit" ? "allow_once" : p.action === "glob" ? "allow_always" : "defer",
  }) }`)
  const askRes = await runAdapterInProcess([
    initializeRequest(1),
    { jsonrpc: "2.0", id: 2, method: "hook/permission.ask", params: { session: "s1", action: "bash", resource: { type: "command", value: "git status" } } },
    { jsonrpc: "2.0", id: 3, method: "hook/permission.ask", params: { session: "s1", action: "edit", resource: { type: "path", value: "README.md" } } },
    { jsonrpc: "2.0", id: 4, method: "hook/permission.ask", params: { session: "s1", action: "glob", resource: { type: "path", value: "README.md" } } },
    { jsonrpc: "2.0", id: 5, method: "hook/permission.ask", params: { session: "s1", action: "read", resource: { type: "path", value: "README.md" } } },
    shutdownRequest(6),
  ], { argv: ["--bundle-extension", askExt] })
  expect(askRes.slice(1, 5).map((r) => r.result)).toEqual([{ outcome: "reject", feedback: "not today" }, { outcome: "allow_once" }, { outcome: "allow_always" }, { outcome: "defer" }])
  expect((await runAdapterInProcess([initializeRequest(1), { jsonrpc: "2.0", id: 2, method: "hook/permission.ask", params: { session: "s1", action: "bash", resource: { type: "command", value: "ls" } } }, shutdownRequest(3)]))[1]?.result).toEqual({ outcome: "defer" })

  const pParams = { session: "child", root_session: "root", agent: "build", mode: "careful", action: "bash", resource: { type: "command", value: "git status" } }
  const defers = await writeExt("d", `export default { id: "d", server: async () => ({ "permission.approve": async () => "defer" }) }`)
  const throws = await writeExt("t", `export default { id: "t", server: async () => ({ "permission.approve": async () => { throw new Error("boom") } }) }`)
  const rejects = await writeExt("r", `export default { id: "r", server: async () => ({ "permission.approve": async () => ({ outcome: "reject", feedback: "not in careful mode" }) }) }`)
  const allows = await writeExt("a", `export default { id: "a", server: async () => ({ "permission.approve": async () => "allow_always" }) }`)
  const chain = await runAdapterInProcess([initializeRequest(1), { jsonrpc: "2.0", id: 2, method: "hook/permission.approve", params: pParams }, shutdownRequest(3)], { argv: [defers, throws, rejects, allows].flatMap((f) => ["--bundle-extension", f]) })
  expect(chain[0]?.result).toMatchObject({ hooks: [{ name: "permission.approve" }] })
  expect(chain[1]?.result).toEqual({ outcome: "reject", feedback: "not in careful mode" })
  const { mode: _, ...missingMode } = pParams
  const bad = await runAdapterInProcess([initializeRequest(1), { jsonrpc: "2.0", id: 2, method: "hook/permission.approve", params: pParams }, { jsonrpc: "2.0", id: 3, method: "hook/permission.approve", params: missingMode }, shutdownRequest(4)], { argv: ["--bundle-extension", defers] })
  expect(bad.find((r) => r.id === 2)?.result).toEqual({ outcome: "defer" }); expect(bad.find((r) => r.id === 3)?.error?.code).toBe(-32602)
})

test("model.fallback registers, picks first retry/bare string, gives up on fallback, and rejects malformed params", async () => {
  const params = { session: "child", root_session: "root", agent: "explore", message: "m", model: "a/b", error: { class: "retryable", message: "529" }, attempt: 1, tried: ["a/b"] }
  const mk = (n: string, h: string) => writeExt(n, `export default { id: "${n}", server: async () => ({ "model.fallback": ${h} }) }`)
  const givesUp = await mk("g", 'async () => ({ outcome: "give_up" })')
  const throws = await mk("t", 'async () => { throw new Error("boom") }')
  const empty = await mk("e", 'async () => ({ outcome: "retry", model: "" })')
  const first = await mk("f", 'async () => "first/model"')
  const second = await mk("s", 'async () => ({ outcome: "retry", model: "second/model" })')
  const run = (exts: string[], p: unknown = params) => runAdapterInProcess([initializeRequest(1), { jsonrpc: "2.0", id: 2, method: "hook/model.fallback", params: p }, shutdownRequest(3)], { argv: exts.flatMap((f) => ["--bundle-extension", f]) })
  const r1 = await run([givesUp, throws, empty, first, second])
  expect(r1[0]?.result).toMatchObject({ hooks: [{ name: "model.fallback" }] })
  expect(r1[1]?.result).toEqual({ outcome: "retry", model: "first/model" })
  expect((await run([givesUp]))[1]?.result).toEqual({ outcome: "give_up" })
  expect((await run([first], { ...params, tried: "nope" }))[1]?.error?.message).toBe("invalid model.fallback params")
})
