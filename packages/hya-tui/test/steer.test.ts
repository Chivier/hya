import { describe, expect, test } from "bun:test"
import { HyaClient, type MessageInfo, type SessionInfo } from "../src/client"
import { createCommandRegistry } from "../src/commands"
import { resolveGrpcOperation } from "../src/grpc_client"
import { createTurnRunner, steerOutcomeStatus, steerUnavailableStatus } from "../src/app/controller"
import { createAppStore, parseSteerExtensions, shellMarker, TranscriptOverlay, transcriptViews, workingLineText } from "../src/state/store"
import { renderApp } from "./support/appHarness"
import { errorResponse, jsonResponse } from "./support/mockBackend"

describe("Native steer", () => {
  test("HyaClient.steerTurn posts the prompt and clientMessageId to the turn steer route", async () => {
    const seen: { url: string; method?: string; body?: string }[] = []
    const client = new HyaClient("http://127.0.0.1:4096", "/work", async (url, init) => {
      seen.push({ url, ...(init?.method ? { method: init.method } : {}), ...(typeof init?.body === "string" ? { body: init.body } : {}) })
      return Response.json({ outcome: "injected", turnId: "U1", messageId: "U2" })
    })
    const res = await client.steerTurn("s 1", "U1/x", "look at the pool", [{ name: "a.png", mime: "image/png", data: "AA==" }], "C2")
    expect(seen[0]).toEqual({
      url: "http://127.0.0.1:4096/v2/sessions/s%201/turns/U1%2Fx/steer",
      method: "POST",
      body: JSON.stringify({ prompt: { text: "look at the pool", attachments: [{ name: "a.png", mime: "image/png", data: "AA==" }] }, clientMessageId: "C2" }),
    })
    expect(res).toEqual({ outcome: "injected", turnId: "U1", messageId: "U2" })
    expect(createCommandRegistry().get("/steer")).toBeDefined()
    expect(resolveGrpcOperation("POST", "/v2/sessions/s1/turns/U1/steer", { prompt: { text: "look" }, clientMessageId: "C2" }, "/work")).toEqual({
      service: "Turn", method: "SteerTurn", streaming: false,
      request: { directory: "/work", prompt: { text: "look" }, clientMessageId: "C2", session: "s1", turn: "U1" },
    })
  })

  test("turnEnd continues through a steered user message and ignores superseded segments", () => {
    const ov = new TranscriptOverlay("0")
    const rows: MessageInfo[] = [
      { id: "U1", role: "ROLE_USER", parts: [] },
      { id: "A1", role: "ROLE_ASSISTANT", finish: "FINISH_REASON_TOOL_CALLS", parts: [] },
      { id: "U2", role: "ROLE_USER", parts: [] },
      { id: "A2", role: "ROLE_ASSISTANT", finish: "FINISH_REASON_STOP", parts: [] },
    ]
    expect(ov.turnEnd("U1", rows)).toBeUndefined()
    expect(ov.turnEnd("U1", rows, { steeredMessageIds: new Set(["U2"]) })).toMatchObject({ message: "A2", finish: "FINISH_REASON_STOP" })
    const superseded: MessageInfo[] = [...rows.slice(0, 2), { id: "A1b", role: "ROLE_ASSISTANT", finish: "FINISH_REASON_STOP", parts: [] }, ...rows.slice(2)]
    expect(ov.turnEnd("U1", superseded, { steeredMessageIds: new Set(["U2"]) })).toMatchObject({ message: "A2" })
  })

  test("projection and live events restore applied steers without duplicating receipts", () => {
    const store = createAppStore()
    const session: SessionInfo = {
      id: "s1", agent: "hya-main", workdir: "/w", lastSeq: "10",
      extensions: { "hya.steer": [{ kind: "applied", payload: { turnId: "U1", messageId: "U2", assistantId: "A2", clientMessageId: "C2", digest: "d" } }] },
    }
    store.openSession(session)
    expect(store.state.steers).toEqual([{ id: "applied:U2", session: "s1", turnId: "U1", messageId: "U2", assistantId: "A2", clientMessageId: "C2", digest: "d", phase: "applied" }])
    expect(parseSteerExtensions("s1", undefined)).toEqual([])
    expect([...store.steerMessageIds("U1")]).toEqual(["U2"])
    expect(store.steerSupersedes("U1", "A1")).toBe(true)
    expect(store.steerSupersedes("U1", "A2")).toBe(false)

    store.openSession({ id: "s1", agent: "hya-main", workdir: "/w", lastSeq: "10" })
    store.set("turnId", "U1"); store.set("running", true)
    store.noteSteerAccepted({ session: "s1", turnId: "U1", messageId: "U3", clientMessageId: "C3" })
    expect(store.state.steers.map((r) => [r.messageId, r.phase])).toEqual([["U3", "accepted"]])
    expect(workingLineText(store.state, Date.now())).toContain("Steer accepted")
    store.applyEvent({ seq: "11", session: "s1", extensionEvent: { sessionId: "s1", bundle: "hya.steer", kind: "applied", payload: { turnId: "U1", messageId: "U3", assistantId: "A3", clientMessageId: "C3" } } })
    expect(store.state.steers).toEqual([{ id: "applied:U3", session: "s1", turnId: "U1", messageId: "U3", clientMessageId: "C3", phase: "applied", assistantId: "A3" }])
    // A late HTTP receipt must not downgrade an already applied steer.
    store.noteSteerAccepted({ session: "s1", turnId: "U1", messageId: "U3", clientMessageId: "C3" })
    expect(store.state.steers[0]!.phase).toBe("applied")
    expect([...store.steerMessageIds("U1")]).toEqual(["U3"])
    // The projection is authoritative for applied entries, while an unapplied receipt is dropped at turn end.
    store.noteSteerAccepted({ session: "s1", turnId: "U1", messageId: "U4", clientMessageId: "C4" })
    store.syncSession({ ...session, extensions: { "hya.steer": [{ kind: "applied", payload: { turnId: "U1", messageId: "U2", assistantId: "A2" } }, { kind: "applied", payload: { turnId: "U1", messageId: "U3", assistantId: "A3" } }] } })
    expect(store.state.steers.map((r) => [r.messageId, r.phase])).toEqual([["U2", "applied"], ["U3", "applied"], ["U4", "accepted"]])
    store.endTurn()
    expect(store.state.steers.map((r) => r.messageId)).toEqual(["U2", "U3"])
  })

  test("coalescing two corrections into one sample preserves both message identities", () => {
    const store = createAppStore()
    store.openSession({ id: "s", agent: "main", workdir: "/work", lastSeq: "0" })
    for (const seq of ["1", "2"]) {
      store.applyEvent({ seq, session: "s", extensionEvent: { sessionId: "s", bundle: "hya.steer", kind: "applied", payload: { turnId: "U0", messageId: `U${seq}`, assistantId: "A1" } } })
    }
    expect([...store.steerMessageIds("U0")]).toEqual(["U1", "U2"])
  })

  test("a later execution update can finish the steered turn live and on replay", () => {
    for (const live of [true, false]) {
      const store = createAppStore()
      const applied = { kind: "applied", payload: { turnId: "U1", messageId: "U2", assistantId: "A2" } }
      const delivered = { kind: "delivered", payload: { turnId: "U1", executionId: "exec-1", assistantId: "A3" } }
      store.openSession({ id: "s", agent: "main", workdir: "/w", lastSeq: "0", ...(!live ? { extensions: { "hya.steer": [applied, delivered] } } : {}) })
      const runner = createTurnRunner({ store, client: {
        cancelTurn: async () => {},
        createTurn: async () => { throw new Error("unexpected turn") },
        createShellTurn: async () => { throw new Error("unexpected shell") },
      } })
      store.beginTurn(); store.set("turnId", "U1")
      const rows: MessageInfo[] = [
        { id: "U1", role: "ROLE_USER", parts: [] },
        { id: "A1", role: "ROLE_ASSISTANT", finish: "FINISH_REASON_TOOL_CALLS", parts: [] },
        { id: "U2", role: "ROLE_USER", parts: [] },
        { id: "A2", role: "ROLE_ASSISTANT", finish: "FINISH_REASON_TOOL_CALLS", parts: [] },
        { id: "S1", role: "ROLE_SYSTEM", parts: [] },
        { id: "A3", role: "ROLE_ASSISTANT", finish: "FINISH_REASON_STOP", parts: [] },
      ]
      if (live) {
        let seq = 0
        for (const row of rows) {
          const receipt = row.id === "U2" ? applied : row.id === "S1" ? delivered : undefined
          if (receipt) store.applyEvent({ session: "s", seq: String(++seq), extensionEvent: { sessionId: "s", bundle: "hya.steer", ...receipt } })
          store.applyEvent({ session: "s", seq: String(++seq), messageStarted: { message: row.id, role: row.role } })
          if (row.finish) runner.observe(store.applyEvent({ session: "s", seq: String(++seq), messageFinished: { message: row.id, finish: row.finish } }))
        }
      } else {
        store.setMessages("s", rows)
        runner.reconcileTurn()
      }
      expect(store.state.running).toBe(false)
      expect(store.state.status).toBe("Ready")
    }
  })

  test("transcriptViews marks only applied steer messages as steered", () => {
    const store = createAppStore()
    const opened = { turnId: "N1", clientMessageId: "C3", digest: "d" }
    store.openSession({ id: "s1", agent: "hya-main", workdir: "/w", lastSeq: "3", extensions: { "hya.steer": [{ kind: "applied", payload: { turnId: "U1", messageId: "U2", assistantId: "A2" } }, { kind: "opened", payload: opened }] } })
    store.setMessages("s1", [
      { id: "U1", role: "ROLE_USER", parts: [{ id: "p1", text: { text: "first" } }] },
      { id: "A1", role: "ROLE_ASSISTANT", parts: [] },
      { id: "U2", role: "ROLE_USER", parts: [{ id: "p2", text: { text: "correction" } }] },
      { id: "N1", role: "ROLE_USER", parts: [{ id: "p3", text: { text: "keyed prompt" } }] },
    ])
    store.applyEvent({ seq: "4", session: "s1", extensionEvent: { sessionId: "s1", bundle: "hya.steer", kind: "opened", payload: opened } })
    const views = transcriptViews(store.state)
    expect(views.find((v) => v.id === "U2")?.steered).toBe(true)
    expect(views.find((v) => v.id === "U1")?.steered).toBeUndefined()
    // A prompt recorded under a clientMessageId opens its own turn.
    expect(views.find((v) => v.id === "N1")?.steered).toBeUndefined()
  })

  test("outcome messages distinguish unapplied, mismatched, unsupported, and unknown results", () => {
    expect(steerOutcomeStatus("noActiveTurn", "U1")).toContain("No active turn to steer")
    expect(steerOutcomeStatus("turnMismatch", "U1")).toContain("Turn U1 is no longer active")
    expect(steerOutcomeStatus("notSteerable", "U1")).toContain("cannot accept a steer")
    expect(steerOutcomeStatus("somethingElse", "U1")).toContain("delivery not confirmed")
    expect(steerOutcomeStatus("somethingElse", "U1")).not.toContain("not applied")
    expect(steerUnavailableStatus).toContain("does not support native steering")
  })
})

describe("Steering from the TUI", () => {
  test("a late steer receipt leaves the completed turn idle", async () => {
    const started = Promise.withResolvers<void>(), release = Promise.withResolvers<void>()
    const app = await renderApp({
      seed: {
        sessions: [{ id: "s1", agent: "hya-main", workdir: "/workspace", projectId: "prj_work", lastSeq: "5" }],
        onRequest: async (_method, path) => {
          if (path === "/v2/health") return jsonResponse({ ok: true, capabilities: ["steering"] })
          if (path.endsWith("/steer")) {
            started.resolve()
            await release.promise
            return jsonResponse({ outcome: "injected", turnId: "U1", messageId: "U2" })
          }
          return undefined
        },
      },
    })
    try {
      app.store.beginTurn(); app.store.set("turnId", "U1")
      const pending = app.controller.submit("/steer change course", "command")
      await started.promise
      app.store.endTurn(); app.store.set("status", "Ready")
      release.resolve()
      await pending
      expect(app.store.state.status).toBe("Ready")
      expect(app.store.state.steers).toEqual([])
    } finally {
      release.resolve()
      await app.dispose()
    }
  })
  test("/steer stays bound to the original turn while probing capabilities", async () => {
    let startProbe = false
    const probe = Promise.withResolvers<void>(), release = Promise.withResolvers<void>()
    const app = await renderApp({
      seed: {
        sessions: [{ id: "s1", agent: "hya-main", workdir: "/workspace", projectId: "prj_work", busy: true, lastSeq: "5" }],
        onRequest: async (method, path) => {
          if (startProbe && method === "GET" && path === "/v2/health") {
            probe.resolve()
            await release.promise
            return jsonResponse({ ok: true, capabilities: ["steering"] })
          }
          if (path.endsWith("/steer")) return jsonResponse({ outcome: "turnMismatch" })
          return undefined
        },
      },
    })
    try {
      app.store.set("turnId", "U1")
      startProbe = true
      const pending = app.controller.submit("/steer change course", "command")
      await probe.promise
      app.store.set("turnId", "U3")
      release.resolve()
      await pending
      expect(app.backend.calls.find((c) => c.path.endsWith("/steer"))?.path).toBe("/v2/sessions/s1/turns/U1/steer")
    } finally {
      release.resolve()
      await app.dispose()
    }
  })
  test("/steer uses the dedicated endpoint, reports acceptance, and marks the applied history segment", async () => {
    const app = await renderApp({
      seed: {
        sessions: [{ id: "s1", agent: "hya-main", workdir: "/workspace", projectId: "prj_work", busy: true, lastSeq: "5" }],
        messages: { s1: [{ id: "U1", role: "ROLE_USER", parts: [{ id: "u1p", text: { text: "first" } }], finish: "FINISH_REASON_STOP" }] },
        onRequest: (method, path, body) => {
          if (path === "/v2/health") return jsonResponse({ ok: true, capabilities: ["steering"] })
          if (method === "POST" && path === "/v2/sessions/s1/turns/U1/steer") return jsonResponse({ outcome: "injected", turnId: "U1", messageId: "U2" })
          if (path.includes("/cancel")) throw new Error("steer must not cancel")
          return undefined
        },
      },
    })
    try {
      await app.controller.submit("/steer look at the pool", "command")
      await app.waitFor(() => app.store.state.steers.some((r) => r.phase === "accepted" && r.messageId === "U2"))
      const call = app.backend.calls.find((c) => c.path === "/v2/sessions/s1/turns/U1/steer")
      expect(call?.method).toBe("POST")
      expect(call?.body).toMatchObject({ prompt: { text: "look at the pool" }, clientMessageId: expect.any(String) })
      expect(app.store.state.status).toContain("Steer accepted")
      expect(app.store.state.selected?.busy).toBe(true)
      expect(app.backend.calls.some((c) => c.path.includes("/cancel"))).toBe(false)

      const clientMessageId = (call!.body as { clientMessageId: string }).clientMessageId
      app.backend.emitSession("s1", { extensionEvent: { sessionId: "s1", bundle: "hya.steer", kind: "applied", payload: { turnId: "U1", messageId: "U2", assistantId: "A2", clientMessageId } } })
      app.backend.emitSession("s1", { messageStarted: { message: "U2", role: "ROLE_USER" } })
      app.backend.emitSession("s1", { messageStarted: { message: "A2", role: "ROLE_ASSISTANT" } })
      app.backend.emitSession("s1", { messageFinished: { message: "A2", finish: "FINISH_REASON_STOP" } })
      await app.waitForText("steered · mid-turn correction")
      expect(app.store.state.steers.find((r) => r.messageId === "U2")?.phase).toBe("applied")
      expect(app.store.state.status).not.toContain("Cancelled")
    } finally {
      await app.dispose()
    }
  })

  test("an old server without steer support is reported without cancelling, and the draft is restored", async () => {
    const app = await renderApp({
      seed: {
        sessions: [{ id: "s1", agent: "hya-main", workdir: "/workspace", projectId: "prj_work", busy: true, lastSeq: "5" }],
        messages: { s1: [{ id: "U1", role: "ROLE_USER", parts: [{ id: "u1p", text: { text: "first" } }], finish: "FINISH_REASON_STOP" }] },
        onRequest: (method, path) => {
          if (method === "POST" && path === "/v2/sessions/s1/turns/U1/steer") throw new Error("old daemons omit capabilities")
          if (path.includes("/cancel")) throw new Error("steer must not cancel")
          return undefined
        },
      },
    })
    try {
      await app.controller.submit("/steer keep going", "command")
      await app.waitFor(() => app.controller.ui.composerInput?.text === "keep going")
      expect(app.store.state.status).toContain("does not support native steering")
      expect(app.backend.calls.some((c) => c.path.endsWith("/steer"))).toBe(false)
      expect(app.store.state.steers).toEqual([])
      expect(app.store.state.selected?.busy).toBe(true)
      expect(app.backend.calls.some((c) => c.path.includes("/cancel"))).toBe(false)
    } finally {
      await app.dispose()
    }
  })

  test("a daemon that advertises capabilities without steering is not called and restores the draft", async () => {
    const app = await renderApp({
      seed: {
        sessions: [{ id: "s1", agent: "hya-main", workdir: "/workspace", projectId: "prj_work", busy: true, lastSeq: "5" }],
        messages: { s1: [{ id: "U1", role: "ROLE_USER", parts: [{ id: "u1p", text: { text: "first" } }], finish: "FINISH_REASON_STOP" }] },
        onRequest: (method, path) => {
          if (method === "GET" && path === "/v2/health") return jsonResponse({ ok: true, capabilities: [] })
          if (path.endsWith("/steer")) throw new Error("must not call steer without the capability")
          return undefined
        },
      },
    })
    try {
      await app.controller.submit("/steer no capability", "command")
      await app.waitFor(() => app.controller.ui.composerInput?.text === "no capability")
      expect(app.store.state.status).toContain("does not support native steering")
      expect(app.backend.calls.some((c) => c.path.endsWith("/steer"))).toBe(false)
      expect(app.store.state.selected?.busy).toBe(true)
    } finally {
      await app.dispose()
    }
  })

  // What /steer answers by what the session runs. /steer names no turn: the TUI
  // targets its own turn, else the last turn the transcript shows (for a `!`
  // shell, the row after its note). It answers without the daemon only for
  // work it owns (its shell, its manual compaction, or its prompt until
  // CreateTurn returns the id) and for two cases the transcript shows: no turn
  // yet, and another client's shell whose row has not arrived. The mirrored
  // busy flag decides nothing. Every answer but an accepted steer leaves the
  // turn running, records no receipt, and restores the draft.
  const steerRows: { state: string; reply?: string; target?: string; want: string }[] = [
    { state: "empty session", want: "No turn to steer yet" },
    { state: "idle session", reply: "noActiveTurn", target: "U1", want: "No active turn to steer" },
    { state: "own prompt", reply: "injected", target: "U1", want: "Steer accepted" },
    { state: "own prompt", reply: "noActiveTurn", target: "U1", want: "No active turn to steer" },
    { state: "own prompt", reply: "turnMismatch", target: "U1", want: "Turn U1 is no longer active" },
    { state: "own prompt", reply: "notSteerable", target: "U1", want: "cannot accept a steer" },
    { state: "other prompt", reply: "injected", target: "U1", want: "Steer accepted" },
    { state: "other prompt", reply: "turnMismatch", target: "U1", want: "Turn U1 is no longer active" },
    // The daemon answers 409 session_busy while it deletes the session or shuts down.
    { state: "own prompt", reply: "session_busy", target: "U1", want: "the session is being deleted or the server is shutting down" },
    { state: "other prompt", reply: "session_busy", target: "U1", want: "the session is being deleted or the server is shutting down" },
    // A follow prompt waiting for background work is not busy, but it still runs and takes steers.
    { state: "follow prompt settling", reply: "injected", target: "U1", want: "Steer accepted" },
    { state: "own shell", want: "cannot accept a steer" },
    { state: "other shell", reply: "notSteerable", target: "M1", want: "cannot accept a steer" },
    // The shell's own row has not arrived, so its id is unknown; a shell never takes a steer.
    { state: "other shell starting", want: "cannot accept a steer" },
    { state: "other shell ended", reply: "noActiveTurn", target: "M1", want: "No active turn to steer" },
    { state: "own manual compaction", want: "cannot accept a steer" },
    { state: "other manual compaction", reply: "turnMismatch", target: "U1", want: "Turn U1 is no longer active" },
    // CreateTurn has not answered, so the TUI does not know its prompt's id.
    { state: "own prompt being sent", want: "your prompt is still being sent" },
    { state: "own prompt busy retry", want: "your prompt is still being sent" },
  ]
  for (const row of steerRows) {
    test(`/steer during ${row.state}${row.reply ? ` · ${row.reply}` : ""}`, async () => {
      const held = Promise.withResolvers<void>()
      const first: MessageInfo = { id: "U1", role: "ROLE_USER", parts: [{ id: "u1p", text: { text: "first" } }], finish: "FINISH_REASON_STOP" }
      const note: MessageInfo = { id: "N1", role: "ROLE_USER", parts: [{ id: "n1p", text: { text: shellMarker } }] }
      const shellRow: MessageInfo = { id: "M1", role: "ROLE_ASSISTANT", parts: [], ...(row.state === "other shell ended" ? { finish: "FINISH_REASON_STOP" } : {}) }
      const messages = row.state === "empty session" ? [] : row.state === "other shell starting" ? [first, note] : row.state.startsWith("other shell") ? [first, note, shellRow] : [first]
      const idle = ["empty session", "idle session", "follow prompt settling", "other shell ended", "own shell", "own manual compaction", "own prompt being sent"]
      const app = await renderApp({
        seed: {
          sessions: [{ id: "s1", agent: "hya-main", workdir: "/workspace", projectId: "prj_work", busy: !idle.includes(row.state), lastSeq: "5" }],
          messages: { s1: messages },
          onRequest: async (method, path) => {
            if (path === "/v2/health") return jsonResponse({ ok: true, capabilities: ["steering"] })
            if (path.endsWith("/steer") && row.reply === "session_busy") return errorResponse(409, "session_busy", "session busy")
            if (path.endsWith("/steer")) return jsonResponse({ outcome: row.reply ?? "turnMismatch", turnId: row.target ?? "U1", ...(row.reply === "injected" ? { messageId: "U2" } : {}) })
            if (method === "POST" && path === "/v2/sessions/s1/turns") {
              if (row.state === "own prompt busy retry") return errorResponse(409, "session_busy", "session_busy: turn W1 is running")
              await held.promise; return jsonResponse({ turn: { id: "M1", session: "s1" } })
            }
            if (method === "POST" && path === "/v2/sessions/s1/compact") { await held.promise; return jsonResponse({}) }
            if (path.includes("/cancel")) throw new Error("steer must not cancel")
            return undefined
          },
        },
      })
      try {
        if (row.state === "own prompt") { app.store.beginTurn(); app.store.set("turnId", "U1") }
        if (row.state === "other manual compaction") app.store.set("compacting", { manual: true })
        if (row.state === "own manual compaction") {
          void app.controller.submit("/compact", "command")
          await app.waitFor(() => app.store.state.ownCompaction.includes("s1"))
        }
        if (row.state === "own shell") {
          void app.controller.submit("!sleep 30", "message")
          await app.waitFor(() => app.store.state.pendingShell !== undefined)
          app.backend.emitSession("s1", { messageStarted: { message: "N1", role: "ROLE_USER" } })
        }
        if (row.state === "own prompt being sent") {
          void app.controller.submit("second prompt", "message")
          await app.waitFor(() => app.store.state.queued.some((i) => i.state === "sending"))
        }
        if (row.state === "own prompt busy retry") {
          void app.controller.submit("second prompt", "message")
          // The pause between attempts, where the prompt is queued again.
          await app.waitFor(() => app.store.state.status.startsWith("Session busy · retrying") && app.store.state.queued.some((i) => i.state === "queued"))
        }
        await app.controller.submit("/steer use a shorter timeout", "command")
        if (row.reply !== "injected") await app.waitFor(() => app.controller.ui.composerInput?.text === "use a shorter timeout")
        expect(app.store.state.status).toContain(row.want)
        expect(app.backend.calls.filter((c) => c.path.endsWith("/steer")).map((c) => c.path)).toEqual(row.target ? [`/v2/sessions/s1/turns/${row.target}/steer`] : [])
        expect(app.store.state.steers.map((r) => r.phase)).toEqual(row.reply === "injected" ? ["accepted"] : [])
        expect(app.backend.calls.some((c) => c.path.includes("/cancel"))).toBe(false)
      } finally {
        held.resolve()
        await app.dispose()
      }
    })
  }

  // Work the TUI owns answers /steer only in the session it runs in, also
  // after a switch away and back while it runs, and only until it ends. The
  // work starts in s1 and the user switches to s2; /steer then runs in s2, or
  // in s1 again, while the work runs or after it ended. The daemon answers
  // every steer it gets with `injected`.
  const ownWork = { shell: "!sleep 30", compaction: "/compact", prompt: "second prompt", "two compactions": "/compact" } as const
  const local = { shell: "cannot accept a steer", compaction: "cannot accept a steer", prompt: "your prompt is still being sent", "two compactions": "cannot accept a steer" } as const
  // With two compactions, s2 runs its own, so only /steer in s1 is shown.
  const switchRows = (["shell", "compaction", "prompt", "two compactions"] as const).flatMap((work) =>
    (work === "two compactions" ? ["s1"] as const : ["s2", "s1"] as const).flatMap((steerIn) => [false, true].map((ended) => ({ work, steerIn, ended }))))
  for (const { work, steerIn, ended } of switchRows) {
    const daemon = steerIn === "s2" || ended
    test(`/steer in ${steerIn} ${ended ? "after" : "while"} s1's own ${work} ${ended ? "ended" : "runs"}`, async () => {
      const held = Promise.withResolvers<void>(), other = Promise.withResolvers<void>()
      const user = (id: string): MessageInfo => ({ id, role: "ROLE_USER", parts: [{ id: `${id}p`, text: { text: "first" } }], finish: "FINISH_REASON_STOP" })
      const app = await renderApp({
        startup: { continue: false, session: "s1" },
        seed: {
          sessions: ["s1", "s2"].map((id) => ({ id, agent: "hya-main", workdir: "/workspace", projectId: "prj_work", lastSeq: "5" })),
          messages: { s1: [user("A1")], s2: [user("B1")] },
          onRequest: async (method, path) => {
            if (path === "/v2/health") return jsonResponse({ ok: true, capabilities: ["steering"] })
            const steered = /^\/v2\/sessions\/\w+\/turns\/(\w+)\/steer$/.exec(path)
            if (steered) return jsonResponse({ outcome: "injected", turnId: steered[1], messageId: "X1" })
            if (method === "POST" && path === "/v2/sessions/s1/turns") { await held.promise; return jsonResponse({ turn: { id: "M1", session: "s1" } }) }
            if (method === "POST" && path === "/v2/sessions/s1/compact") { await held.promise; return jsonResponse({}) }
            if (method === "POST" && path === "/v2/sessions/s2/compact") { await other.promise; return jsonResponse({}) }
            return undefined
          },
        },
      })
      try {
        const route = work === "shell" || work === "prompt" ? "/v2/sessions/s1/turns" : "/v2/sessions/s1/compact"
        const pending = app.controller.submit(ownWork[work], work.includes("compaction") ? "command" : "message")
        await app.waitFor(() => app.backend.calls.some((c) => c.method === "POST" && c.path === route))
        expect(await app.controller.openSession("s2")).toBe(true)
        if (work === "two compactions") {
          // A second /compact in s2 runs past the end of the first.
          void app.controller.submit("/compact", "command")
          await app.waitFor(() => app.backend.calls.some((c) => c.path === "/v2/sessions/s2/compact"))
        }
        if (ended) { held.resolve(); await pending }
        if (steerIn === "s1") expect(await app.controller.openSession("s1")).toBe(true)
        await app.controller.submit("/steer use a shorter timeout", "command")
        if (!daemon) await app.waitFor(() => app.controller.ui.composerInput?.text === "use a shorter timeout")
        expect(app.store.state.status).toContain(daemon ? "Steer accepted" : local[work])
        const target = steerIn === "s1" ? "A1" : "B1"
        expect(app.backend.calls.filter((c) => c.path.endsWith("/steer")).map((c) => c.path)).toEqual(daemon ? [`/v2/sessions/${steerIn}/turns/${target}/steer`] : [])
      } finally {
        held.resolve(); other.resolve()
        await app.dispose()
      }
    })
  }
})
