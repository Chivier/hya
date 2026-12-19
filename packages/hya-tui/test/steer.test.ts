import { describe, expect, spyOn, test } from "bun:test"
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
      // The receipt ends `Steering…` but records nothing for the ended turn.
      expect(app.store.state.status).toBe("Steer accepted · message U2")
      expect(app.store.state.running).toBe(false)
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

  // /steer as a table. Rows: the steps of the command that await (finding the
  // target turn, which pages back when no user row is loaded; the health
  // probe; SteerTurn), what each returns, and whether the user left s1 for s2
  // before it returned. A row exits at its step; `found` and `steering` go on
  // to a steer the daemon accepts unless the user left. Columns: was SteerTurn
  // sent, what the composer holds, what the status says and whether it is
  // shown as a notice in the session now shown. The expected cell comes from
  // the rules alone:
  // - no exit leaves `Steering…`; every exit but an accepted steer restores
  //   the draft into the empty composer, also after the user left;
  // - after the user left, SteerTurn is not sent, the status says the steer
  //   for the other session was not applied (or that its delivery is unknown),
  //   and an accepted steer only ends `Steering…`: it records and shows
  //   nothing in the session now shown;
  // - only 405, 501 or a 404 without an API code from the health probe or
  //   SteerTurn mean the server lacks steering; a 404 session_not_found means
  //   the session is gone; only a sent steer can have an unknown delivery.
  // A second dimension is the state of the transcript reads when /steer runs.
  // /steer waits only until the steered session's transcript has been read
  // once since it was opened: a read of another session does not count, and
  // later reads are not waited for. So s1 loaded, also with a read of it in
  // flight (held until SteerTurn, or with a durable event asking for another
  // read during each) or after a later read of it failed, goes on at once. s1 just opened from s2 with its read in
  // flight, or queued behind a read of s2 that loads or fails, goes on once
  // s1's read loads. A read of s1 that loads an empty session, fails (also
  // before /steer runs, or because a server switch that reopens s1 aborts it),
  // or during which the user opens s2 exits as finding the target does when it
  // reaches the start, fails, or the user left; a session /new created has no
  // rows to read and exits as reaching the start.
  // Every other writer of the selection or the session rows acts while s1's
  // read is held. One that selects another session or none (/new, closing,
  // deleting s1 here or elsewhere) ends /steer as the user leaving does; a
  // server handoff aborts the read as a server switch does; the rest (opening
  // s1 again, reconnecting, a session list refresh, renaming s1, quitting)
  // keep s1 selected, and /steer goes on once its read loads.
  type SteerStep = "target" | "health" | "steer"
  const leavingWriters = ["/new", "closed", "deleted in the picker", "deleted in the picker, no session left", "deleted elsewhere"] as const
  const stayingWriters = ["reopened", "a reconnect", "the session list refreshes", "renamed", "the TUI quits", "a handoff"] as const
  type Writer = typeof leavingWriters[number] | typeof stayingWriters[number]
  type Load = "loaded" | "loading then loaded" | "loading then loaded empty" | "loading then failed" | "loading then selection changed" | "loaded, events arrive during reads"
    | "loaded, a read in flight" | "loaded, a later read failed" | "created by /new, never read" | "failed to load before /steer" | "queued behind s2's read" | "queued behind s2's failed read" | "loading then a server switch"
    | `loading then ${Writer}`
  // Writers that post their own status after /steer has ended; its notice stays in the transcript.
  const writerStatus: Partial<Record<Load, string>> = { "loading then deleted in the picker": "Deleted session s1", "loading then deleted elsewhere": "Session s1 was deleted elsewhere; opened a new session" }
  const clientErrors = ["400 invalid_argument", "404 session_not_found", "404 without code", "405", "501", "409 session_busy", "500", "network failure", "timeout"]
  const stepResults: Record<SteerStep, string[]> = {
    target: ["found", "start reached", ...clientErrors],
    health: ["steering", "no steering", ...clientErrors],
    steer: ["injected", "noActiveTurn", "turnMismatch", "notSteerable", "unknown outcome", ...clientErrors],
  }
  const expectedSteerCell = (load: Load, step: SteerStep, result: string, left: boolean): { sent: boolean; draft: string; status: string[]; shown: boolean; steers: string[] } => {
    if (load === "loading then loaded empty" || load === "created by /new, never read") return expectedSteerCell("loaded", "target", "start reached", false)
    if (load === "loading then failed" || load === "failed to load before /steer" || load === "loading then a server switch" || load === "loading then a handoff") return expectedSteerCell("loaded", "target", result, false)
    if (load === "loading then selection changed" || leavingWriters.some((w) => load === `loading then ${w}`)) return expectedSteerCell("loaded", "target", "found", true)
    // Each other state but `loaded` has s1's read load the target, or had it loaded.
    if (load !== "loaded" && load !== "loading then loaded") return expectedSteerCell("loaded", "target", "found", false)
    const goesOn = result === "found" || result === "steering"
    const sent = step === "steer" || (goesOn && !left)
    const accepted = sent && (result === "injected" || goesOn)
    const unknown = sent && ["500", "network failure", "timeout", "unknown outcome"].includes(result)
    const status = left ? ["other session", accepted ? "accepted" : unknown ? "delivery unknown" : "not applied"]
      : accepted ? ["Steer accepted"]
      : result === "start reached" ? ["No turn to steer yet"]
      : result === "noActiveTurn" ? ["No active turn to steer"]
      : result === "turnMismatch" ? ["is no longer active"]
      : result === "notSteerable" ? ["cannot accept a steer"]
      : result === "unknown outcome" ? ["delivery not confirmed"]
      : result === "404 session_not_found" ? ["the session no longer exists"]
      : result === "409 session_busy" ? ["the session is being deleted or the server is shutting down"]
      : result === "no steering" || (step !== "target" && ["404 without code", "405", "501"].includes(result)) ? ["does not support native steering"]
      : !sent ? ["Steer failed", "message not sent"]
      : unknown ? ["Steer failed", "delivery unknown"]
      : ["Steer rejected", "message not applied"]
    return { sent, draft: accepted ? "" : "use a shorter timeout", status, shown: !(accepted && left), steers: accepted && !left ? ["accepted"] : [] }
  }
  const stepReply = (result: string): Response | undefined => {
    if (result === "network failure") throw new TypeError("fetch failed")
    if (result === "timeout") throw new DOMException("The operation timed out.", "TimeoutError")
    const [code, api] = result.split(" ")
    if (!/^\d{3}$/.test(code!)) return undefined
    return api === "without" || !api ? new Response(null, { status: Number(code) }) : errorResponse(Number(code), api, `${api} from the server`)
  }
  const stepRows = (Object.keys(stepResults) as SteerStep[]).flatMap((step) => stepResults[step]!.flatMap((result) => [false, true].map((left) => ({ step, result, left }))))
  const tableRows: { load: Load; step: SteerStep; result: string; left: boolean }[] = [
    ...(["loaded", "loading then loaded"] as const).flatMap((load) => stepRows.map((row) => ({ load, ...row }))),
    { load: "loading then loaded empty", step: "target", result: "", left: false },
    ...clientErrors.map((result) => ({ load: "loading then failed" as const, step: "target" as const, result, left: false })),
    { load: "loading then selection changed", step: "target", result: "", left: true },
    { load: "loaded, events arrive during reads", step: "target", result: "", left: false },
    ...(["loaded, a read in flight", "loaded, a later read failed", "created by /new, never read", "queued behind s2's read", "queued behind s2's failed read"] as const).map((load) => ({ load, step: "target" as const, result: "", left: false })),
    { load: "failed to load before /steer", step: "target", result: "500", left: false },
    { load: "loading then a server switch", step: "target", result: "its read aborted", left: false },
    ...leavingWriters.map((w) => ({ load: `loading then ${w}` as const, step: "target" as const, result: "", left: true })),
    ...stayingWriters.map((w) => ({ load: `loading then ${w}` as const, step: "target" as const, result: w === "a handoff" ? "its read aborted" : "", left: false })),
  ]
  for (const { load, step, result, left } of tableRows) {
    const steps = load === "loaded" || load === "loading then loaded"
    test(`/steer table · ${load === "created by /new, never read" ? "" : "s1 "}${load}${steps ? ` · ${step} returns ${result}${left ? " after the user left s1" : ""}` : result ? ` · ${result}` : ""}`, async () => {
      const want = expectedSteerCell(load, step, result, left)
      const gate = Promise.withResolvers<void>(), entered = Promise.withResolvers<void>(), read = Promise.withResolvers<void>(), reading = Promise.withResolvers<void>(), steered = Promise.withResolvers<void>()
      const events = load === "loaded, events arrive during reads", inFlight = events || load === "loaded, a read in flight", queued = load.startsWith("queued"), reads = { started: 0, answered: 0 }
      let armed = false, readsAtSteer: typeof reads | undefined
      const user = (id: string): MessageInfo => ({ id, role: "ROLE_USER", parts: [{ id: `${id}p`, text: { text: "first" } }], finish: "FINISH_REASON_STOP" })
      const loop = Array.from({ length: 120 }, (_, i): MessageInfo => ({ id: `A${i}`, role: "ROLE_ASSISTANT", parts: [], finish: "FINISH_REASON_TOOL_CALLS" }))
      // Finding the target awaits only when no user row is in the loaded tail.
      const s1 = load === "loading then loaded empty" ? [] : inFlight || load === "loaded, a later read failed" ? [user("U1"), ...loop] : !steps || step !== "target" ? [user("U1")] : result === "start reached" ? loop : [user("U1"), ...loop]
      const held = async (reply: () => Response | undefined) => { entered.resolve(); if (left) await gate.promise; return reply() }
      const app = await renderApp({
        startup: { continue: false, session: load.startsWith("loaded") ? "s1" : "s2" },
        ...(load === "loading then a server switch" ? { reconnect: async () => ({ url: "http://127.0.0.1:9998", pid: 9998, started: true }) } : {}),
        seed: {
          sessions: ["s1", "s2"].map((id) => ({ id, agent: "hya-main", workdir: "/workspace", projectId: "prj_work", busy: true, lastSeq: "5" })),
          messages: { s1, s2: [user("B1")] },
          onRequest: async (method, path) => {
            if (!armed) return undefined
            // The switch aborts s1's read from the old server; its own read of
            // s1 is held until /steer has answered, since its notice ends the switch.
            if (load === "loading then a server switch" && path.startsWith("/v2/sessions/s1/messages?tail=")) { reading.resolve(); await (++reads.started === 1 ? read.promise : steered.promise); return undefined }
            if (load.startsWith("loading") && path.startsWith("/v2/sessions/s1/messages?tail=")) { reading.resolve(); await read.promise; return load === "loading then failed" ? stepReply(result) : undefined }
            if ((load === "failed to load before /steer" || load === "loaded, a later read failed") && path.startsWith("/v2/sessions/s1/messages?tail=")) return stepReply("500")
            // s2's read is held while s1 is opened, so s1's read queues behind it.
            if (queued && path.startsWith("/v2/sessions/s2/messages?tail=")) { reading.resolve(); await read.promise; return load === "queued behind s2's failed read" ? stepReply("500") : undefined }
            if (inFlight && path.startsWith("/v2/sessions/s1/messages?tail=")) {
              // With events, a durable event arrives during each of the first
              // reads and asks for another; the first is held until /steer
              // starts. Every other read is held until SteerTurn is sent.
              const n = ++reads.started
              await Bun.sleep(0)
              if (events && n <= 4) void app.controller.refreshMessages()
              if (n === 1) reading.resolve()
              await (events && n === 1 ? read.promise : steered.promise)
              reads.answered++
              return undefined
            }
            if (step === "target" && path.startsWith("/v2/sessions/s1/messages?before=")) return held(() => stepReply(result))
            if (path === "/v2/health") return step === "health" ? held(() => stepReply(result) ?? jsonResponse({ ok: true, capabilities: result === "steering" ? ["steering"] : [] })) : jsonResponse({ ok: true, capabilities: ["steering"] })
            if (method === "POST" && path === "/v2/sessions/s1/turns/U1/steer") {
              if (inFlight) { readsAtSteer = { ...reads }; steered.resolve() }
              if (step !== "steer") return jsonResponse({ outcome: "injected", turnId: "U1", messageId: "U2" })
              return held(() => stepReply(result) ?? jsonResponse(result === "unknown outcome" ? {} : { outcome: result, turnId: "U1", ...(result === "injected" ? { messageId: "U2" } : {}) }))
            }
            if (path.includes("/cancel")) throw new Error("steer must not cancel")
            return undefined
          },
        },
      })
      try {
        armed = true
        // Bring the reads to the row's state; /steer then runs while the held read is pending.
        let opening: Promise<boolean> | undefined, serverSwitch: Promise<void> | undefined
        if (load === "created by /new, never read") await app.controller.newSession()
        else if (load === "failed to load before /steer") expect(await app.controller.openSession("s1").catch(() => false)).toBe(false)
        else if (load === "loaded, a later read failed") expect(await app.controller.refreshMessages().then(() => "read", () => "failed")).toBe("failed")
        else if (inFlight || queued) { void app.controller.refreshMessages(); await reading.promise }
        if (queued) { opening = app.controller.openSession("s1").catch(() => false); await app.waitFor(() => app.store.state.selected?.id === "s1", "s1 opened behind s2's read") }
        else if (load.startsWith("loading")) { opening = app.controller.openSession("s1").catch(() => false); await reading.promise }
        const pending = app.controller.submit("/steer use a shorter timeout", "command")
        if (load === "loading then a server switch") {
          const reopened = spyOn(app.store, "openSession")
          serverSwitch = app.controller.reconnect()
          await app.waitFor(() => reopened.mock.calls.length > 0, "the server switch reopens s1")
        }
        if (load === "loading then selection changed") {
          const switching = app.controller.openSession("s2")
          await app.waitFor(() => app.store.state.selected?.id === "s2")
          read.resolve()
          expect(await switching).toBe(true)
        }
        let writer: Promise<unknown> | undefined
        const sessionsPicker = async () => { await app.controller.submit("/sessions", "command"); const picker = app.store.state.picker!; return { picker, s1: picker.rows.find((r) => r.id === "s1")! } }
        if (load === "loading then /new") writer = app.controller.newSession()
        else if (load === "loading then closed") app.store.closeSession()
        else if (load === "loading then deleted in the picker" || load === "loading then deleted in the picker, no session left") {
          if (load.endsWith("no session left")) await app.controller.deleteSession("s2")
          const { picker, s1 } = await sessionsPicker()
          writer = Promise.resolve(picker.onAction!("delete", s1))
        } else if (load === "loading then deleted elsewhere") app.backend.emitGlobal({ session: "s1", sessionDeleted: {} })
        else if (load === "loading then reopened") writer = app.controller.openSession("s1")
        else if (load === "loading then a reconnect") writer = app.controller.reconnect()
        else if (load === "loading then the session list refreshes") writer = app.controller.refresh()
        else if (load === "loading then renamed") { const { picker, s1 } = await sessionsPicker(); writer = Promise.resolve(picker.onAction!("rename", s1, "Renamed")) }
        else if (load === "loading then the TUI quits") app.controller.dispose()
        else if (load === "loading then a handoff") {
          const synced = spyOn(app.store, "syncSession")
          app.backend.emitGlobal({ serverStopping: { reason: "handoff" } })
          await app.waitFor(() => synced.mock.calls.length > 0, "the handoff reads s1 from the new server")
        }
        if (leavingWriters.some((w) => load === `loading then ${w}`)) await app.waitFor(() => app.store.state.selected?.id !== "s1", "the writer leaves s1")
        read.resolve()
        // The read the server switch reopens s1 with holds the first opening
        // until /steer has answered.
        if (!serverSwitch) await opening
        // A /steer that exits before its step never reaches it.
        if (steps && left && await Promise.race([entered.promise.then(() => true), pending.then(() => false)])) {
          expect(await app.controller.openSession("s2")).toBe(true)
          gate.resolve()
        }
        // SteerTurn goes out while the reads held until it are still pending;
        // with events, the read pending at /steer was released when it started.
        if (inFlight) await app.waitFor(() => readsAtSteer !== undefined, "SteerTurn while later reads are pending")
        expect(await Promise.race([pending.then(() => "ended"), Bun.sleep(2_000).then(() => "still waiting")])).toBe("ended")
        await writer
        if (inFlight) {
          await app.waitFor(() => reads.answered >= (events ? 5 : 1), "the reads events asked for")
          expect(readsAtSteer?.answered).toBe(events ? 1 : 0)
        }
        if (want.draft) await app.waitFor(() => app.controller.ui.composerInput?.text === want.draft, "draft restored").catch(() => undefined)
        const notice = app.store.state.dividers.filter((d) => d.id.startsWith("notice-")).at(-1)?.text, after = writerStatus[load]
        if (after) expect(app.store.state.status).toBe(after)
        const status = after ? notice ?? "" : app.store.state.status
        const got = {
          sent: app.backend.calls.some((c) => c.method === "POST" && c.path.endsWith("/steer")),
          draft: app.controller.ui.composerInput?.text ?? "",
          status,
          shown: notice === status,
          steers: app.store.state.steers.map((r): string => r.phase),
        }
        expect({ ...got, status: want.status.every((s) => got.status.includes(s)) && got.status !== "Steering…" ? want.status : got.status }).toEqual(want)
        expect(app.backend.calls.some((c) => c.path.includes("/cancel"))).toBe(false)
        steered.resolve()
        await Promise.all([opening, serverSwitch])
      } finally {
        gate.resolve(); read.resolve(); steered.resolve()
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
