import { describe, expect, test } from "bun:test"
import { testRender } from "@opentui/solid"
import { createEffect, createMemo, createSignal } from "solid-js"
import type { MessageInfo } from "../src/client"
import { KeyedFor } from "../src/components/Transcript"
import {
  compactedMarker,
  createAppStore,
  sameRun,
  shellMarker,
  transcriptViews,
  transcriptWindow,
  type TranscriptWindow,
} from "../src/state/store"

function fullSliceReference(state: ReturnType<typeof createAppStore>["state"], windowSize: number) {
  const all = transcriptViews(state)
  const cap = Math.max(0, Math.floor(windowSize))
  const sliced = all.length <= cap ? all : all.slice(all.length - cap)
  const entries = sliced.map((view, i) => ({
    id: view.id,
    view,
    gap: i > 0 && !sameRun(sliced[i - 1]!, view),
    footer: i === sliced.length - 1 || !sameRun(view, sliced[i + 1]!),
  }))
  return {
    entries,
    total: all.length,
    hidden: Math.max(0, all.length - sliced.length),
  }
}

describe("transcriptWindow", () => {
  test("matches full transcriptViews slicing across shells, steers, compaction/handoff, dividers, reverts, and queued prompts", () => {
    const store = createAppStore()
    store.openSession({
      id: "s1",
      agent: "hya-main",
      workdir: "/workspace",
      model: { providerId: "fake", modelId: "model-a" },
      revert: { messageId: "m12" },
    })

    const messages: MessageInfo[] = [
      // 0: ordinary user
      { id: "m0", role: "ROLE_USER", finish: "FINISH_REASON_STOP", parts: [{ id: "p0", text: { text: "start" } }] },
      // 1: off-screen unanchored compaction marker
      { id: "m1", role: "ROLE_SYSTEM", finish: "FINISH_REASON_STOP", parts: [{ id: "p1", text: { text: `${compactedMarker}\nSummary 1` } }] },
      // 2: off-screen anchored handoff marker (covered by explicit divider beforeMessageId)
      { id: "m2", role: "ROLE_SYSTEM", finish: "FINISH_REASON_STOP", parts: [{ id: "p2", text: { text: `${compactedMarker}\nPRIOR HANDOFF (generation 2)\nBody` } }] },
      // 3: assistant run part 1
      { id: "m3", role: "ROLE_ASSISTANT", agent: "hya-main", model: "fake/model-a", finish: "FINISH_REASON_TOOL_CALLS", parts: [{ id: "p3", text: { text: "step 1" } }] },
      // 4: assistant run part 2 (same speaker)
      { id: "m4", role: "ROLE_ASSISTANT", agent: "hya-main", model: "fake/model-a", finish: "FINISH_REASON_STOP", parts: [{ id: "p4", text: { text: "step 2" } }] },
      // 5: user shellMarker right before boundary for several window sizes
      { id: "m5", role: "ROLE_USER", finish: "FINISH_REASON_STOP", parts: [{ id: "p5a", text: { text: shellMarker.slice(0, 12) } }, { id: "p5b", text: { text: shellMarker.slice(12) } }] },
      // 6: assistant shell reply whose shellTurn depends on m5 when m5 is just outside the window
      { id: "m6", role: "ROLE_ASSISTANT", agent: "hya-main", model: "fake/model-a", finish: "FINISH_REASON_STOP", parts: [{ id: "p6", toolCall: { callId: "c6", tool: "bash", state: "TOOL_EXECUTION_STATE_OK", inputJson: JSON.stringify({ command: "echo hi" }), outputJson: JSON.stringify({ output: "hi" }) } }] },
      // 7: user with commandDisplay override
      { id: "m7", role: "ROLE_USER", finish: "FINISH_REASON_STOP", parts: [{ id: "p7", text: { text: "expanded slash cmd" } }] },
      // 8: assistant with different model
      { id: "m8", role: "ROLE_ASSISTANT", agent: "hya-main", model: "fake/model-b", finish: "FINISH_REASON_STOP", parts: [{ id: "p8", text: { text: "other model" } }] },
      // 9: steered user message
      { id: "m9", role: "ROLE_USER", finish: "FINISH_REASON_STOP", parts: [{ id: "p9", text: { text: "steer this" } }] },
      // 10: in-window unanchored compaction marker
      { id: "m10", role: "ROLE_SYSTEM", finish: "FINISH_REASON_STOP", parts: [{ id: "p10", text: { text: `${compactedMarker}\nSummary 2` } }] },
      // 11: in-window unanchored handoff marker
      { id: "m11", role: "ROLE_SYSTEM", finish: "FINISH_REASON_STOP", parts: [{ id: "p11", text: { text: `${compactedMarker}\nPRIOR HANDOFF (generation 3)\nHandoff body` } }] },
      // 12: assistant run
      { id: "m12", role: "ROLE_ASSISTANT", agent: "hya-main", model: "fake/model-a", finish: "FINISH_REASON_TOOL_CALLS", parts: [{ id: "p12", text: { text: "working" } }] },
      // 13: pending shell user message
      { id: "m13", role: "ROLE_USER", finish: "FINISH_REASON_STOP", parts: [{ id: "p13", text: { text: shellMarker } }] },
      // 14: pending shell assistant reply
      { id: "m14", role: "ROLE_ASSISTANT", agent: "hya-main", model: "fake/model-a", parts: [{ id: "p14", toolCall: { callId: "c14", tool: "bash", state: "TOOL_EXECUTION_STATE_RUNNING", inputJson: "{}" } }] },
    ]

    store.set("messages", messages)
    store.rememberCommand("m7", "/check")
    store.set("pendingShell", { session: "s1", text: "pwd" })
    store.set("steers", [
      { id: "applied:m9", session: "s1", turnId: "t1", phase: "applied", messageId: "m9" },
      { id: "accepted:m0", session: "s1", turnId: "t1", phase: "accepted", messageId: "m0" },
      { id: "applied:other", session: "s2", turnId: "t2", phase: "applied", messageId: "m7" },
    ])
    store.set("dividers", [
      { id: "d-leading-1", text: "leading 1", afterMessageId: "" },
      { id: "d-leading-2", text: "leading 2", afterMessageId: "" },
      { id: "d-before-m2", text: "explicit handoff m2", beforeMessageId: "m2" },
      { id: "d-after-m3-a", text: "after m3 first", afterMessageId: "m3" },
      { id: "d-after-m3-b", text: "after m3 second", afterMessageId: "m3" },
      // Both beforeMessageId (off-screen m1) and afterMessageId (in-window m12): must anchor before m1, not after m12!
      { id: "d-both-offscreen-before", text: "before m1 wins", beforeMessageId: "m1", afterMessageId: "m12" },
      { id: "d-after-m9-a", text: "after m9 first", afterMessageId: "m9" },
      { id: "d-after-m9-b", text: "after m9 second", afterMessageId: "m9" },
      { id: "d-before-m12", text: "before m12", beforeMessageId: "m12" },
      { id: "d-unanchored", text: "trailing unanchored", afterMessageId: "nonexistent-msg" },
    ])
    const q1 = store.enqueue("queued prompt 1", "s1")
    const q2 = store.enqueue("sending prompt", "s1")
    store.setQueuedState(q2.id, "sending")
    const q3 = store.enqueue("ls -la", "s1", true)
    expect(q1.state).toBe("queued")
    expect(q3.shell).toBe(true)

    const fullTotal = transcriptViews(store.state).length
    for (let cap = 0; cap <= fullTotal + 3; cap++) {
      const expected = fullSliceReference(store.state, cap)
      const actual = transcriptWindow(store.state, cap)
      expect(actual.total, `cap=${cap} total`).toBe(expected.total)
      expect(actual.hidden, `cap=${cap} hidden`).toBe(expected.hidden)
      expect(actual.entries, `cap=${cap} entries`).toEqual(expected.entries)
    }

    // Verify leading boundary shellMarker detection specifically when m6 is the first visible message
    // (m5 is right outside the window at msgStart - 1).
    const full = transcriptViews(store.state)
    const m6Index = full.findIndex((v) => v.id === "m6")
    const capStartingAtM6 = full.length - m6Index
    const boundaryWin = transcriptWindow(store.state, capStartingAtM6)
    expect(boundaryWin.entries[0]!.id).toBe("m6")
    const m6Tool = boundaryWin.entries[0]!.view.blocks[0]
    expect(m6Tool?.kind === "tool" && m6Tool.shell).toBe(true)
  })

  test("tail streaming flushes reuse entry references and trigger zero gap/footer re-evaluations on earlier mounted items", async () => {
    const store = createAppStore()
    store.openSession({
      id: "s1",
      agent: "hya-main",
      workdir: "/workspace",
      model: { providerId: "fake", modelId: "model" },
    })

    const count = 200
    const messages: MessageInfo[] = Array.from({ length: count }, (_, i) => ({
      id: `m_${i}`,
      role: i % 2 === 0 ? "ROLE_USER" : "ROLE_ASSISTANT",
      agent: "hya-main",
      model: "fake/model",
      ...(i < count - 1 ? { finish: "FINISH_REASON_STOP" } : {}),
      parts: [{ id: `p_${i}`, text: { text: `Message body ${i}` } }],
    }))
    store.set("messages", messages)

    // Seed overlay for streaming tail message
    const tailId = `m_${count - 1}`
    const tailPart = `p_${count - 1}`
    store.applyEvent({ seq: "1", session: "s1", messageStarted: { message: tailId, role: "ROLE_ASSISTANT" } })
    store.applyEvent({ seq: "2", session: "s1", partStarted: { message: tailId, part: tailPart, kind: "text" } })
    store.flushOverlay()

    const gapReads = new Map<string, number>()
    const footerReads = new Map<string, number>()
    const [windowSize] = createSignal(40)
    let latestWin: TranscriptWindow | undefined

    const setup = await testRender(() => {
      const win = createMemo<TranscriptWindow>((prev) => {
        const next = transcriptWindow(store.state, windowSize(), prev?.entries)
        latestWin = next
        return next
      })
      return (
        <box width={80} height={45} flexDirection="column">
          <KeyedFor each={win().entries}>
            {(entry) => {
              createEffect(() => {
                const e = entry()
                gapReads.set(e.id, (gapReads.get(e.id) ?? 0) + 1)
                void e.gap
              })
              createEffect(() => {
                const e = entry()
                footerReads.set(e.id, (footerReads.get(e.id) ?? 0) + 1)
                void e.footer
              })
              return <text>{entry().id}</text>
            }}
          </KeyedFor>
        </box>
      )
    }, { width: 80, height: 45 })

    try {
      await setup.renderOnce()
      const initialWin = latestWin!
      expect(initialWin.total).toBe(200)
      expect(initialWin.hidden).toBe(160)
      expect(initialWin.entries).toHaveLength(40)
      const initialEntries = [...initialWin.entries]

      // Snapshot initial read counts (each mounted item evaluated once on mount)
      const beforeGap = new Map(gapReads)
      const beforeFooter = new Map(footerReads)
      for (const e of initialEntries) {
        expect(beforeGap.get(e.id)).toBe(1)
        expect(beforeFooter.get(e.id)).toBe(1)
      }

      // Stream 20 deltas on the tail message and flush overlay each tick
      for (let tick = 1; tick <= 20; tick++) {
        store.applyEvent({
          session: "s1",
          partAppended: { message: tailId, part: tailPart, textDelta: ` chunk-${tick}` },
        })
        store.flushOverlay()
      }
      await setup.renderOnce()

      const afterWin = latestWin!
      expect(afterWin.entries).toHaveLength(40)

      // Earlier 39 mounted items MUST keep identical object references and perform 0 gap/footer re-evaluations
      for (let i = 0; i < 39; i++) {
        const id = initialEntries[i]!.id
        expect(afterWin.entries[i]).toBe(initialEntries[i])
        expect(gapReads.get(id), `earlier item ${id} gap re-evaluations`).toBe(beforeGap.get(id))
        expect(footerReads.get(id), `earlier item ${id} footer re-evaluations`).toBe(beforeFooter.get(id))
      }

      // Only the tail item updated
      expect(afterWin.entries[39]).not.toBe(initialEntries[39])
      expect(gapReads.get(tailId)!).toBeGreaterThan(beforeGap.get(tailId)!)
      expect(footerReads.get(tailId)!).toBeGreaterThan(beforeFooter.get(tailId)!)
    } finally {
      setup.renderer.destroy()
    }
  })

  test("returns updated display order after message reorder even when every entry object is reused", () => {
    const store = createAppStore()
    store.openSession({
      id: "s",
      agent: "hya-main",
      workdir: "/workspace",
      model: { providerId: "fake", modelId: "model-a" },
    })

    const u: MessageInfo = { id: "u", role: "ROLE_USER", finish: "FINISH_REASON_STOP", parts: [{ id: "pu", text: { text: "hello" } }] }
    const a: MessageInfo = { id: "a", role: "ROLE_ASSISTANT", agent: "hya-main", model: "fake/model-a", finish: "FINISH_REASON_STOP", parts: [{ id: "pa", text: { text: "reply" } }] }
    const m: MessageInfo = { id: "m", role: "ROLE_SYSTEM", finish: "FINISH_REASON_STOP", parts: [{ id: "pm", text: { text: `${compactedMarker}\nSummary` } }] }

    store.setMessages("s", [u, a, m])
    const prev = transcriptWindow(store.state, 40).entries
    expect(prev.map((e) => e.id).join(",")).toBe("u,a,compaction-m,m")

    store.setMessages("s", structuredClone([u, m, a]))
    const fullIds = transcriptViews(store.state).map((v) => v.id).join(",")
    const next = transcriptWindow(store.state, 40, prev).entries
    expect(fullIds).toBe("u,compaction-m,m,a")
    expect(next.map((e) => e.id).join(",")).toBe(fullIds)
    expect(next).not.toBe(prev)
    // Individual unchanged entry objects are still reused at their new positions
    expect(next[0]).toBe(prev[0])
    expect(next[1]).toBe(prev[2])
    expect(next[2]).toBe(prev[3])
    expect(next[3]).toBe(prev[1])
  })

  test("the hidden count follows live changes to a system marker and its divider anchor", () => {
    const store = createAppStore()
    store.openSession({ id: "s1", agent: "a", workdir: "/" })
    store.setMessages("s1", [
      { id: "sys", role: "ROLE_SYSTEM", parts: [{ id: "summary", text: { text: "draft" } }] },
      { id: "a", role: "ROLE_ASSISTANT" },
    ])
    store.applyEvent({ seq: "1", partStarted: { message: "sys", part: "summary", kind: "text" } })
    for (const text of [compactedMarker, "draft"]) {
      store.applyEvent({ partReplaced: { message: "sys", part: "summary", text } })
      store.flushOverlay()
      for (const dividers of [[], [{ id: "d", text: "context", beforeMessageId: "sys" }]]) {
        store.set("dividers", dividers)
        expect(transcriptWindow(store.state, 1)).toEqual(fullSliceReference(store.state, 1))
      }
    }
  })

  test("streaming on the tail reads no row before the window and matches the full transcript across dividers", () => {
    const store = createAppStore()
    store.openSession({ id: "s1", agent: "hya-main", workdir: "/workspace", model: { providerId: "fake", modelId: "model" } })
    const count = 20_000, cap = 40
    let reads = 0
    const rows: MessageInfo[] = Array.from({ length: count }, (_, i) => {
      const m: MessageInfo = {
        id: `m_${i}`, role: i % 500 === 7 ? "ROLE_SYSTEM" : i % 2 === 0 ? "ROLE_USER" : "ROLE_ASSISTANT",
        ...(i < count - 1 ? { finish: "FINISH_REASON_STOP" } : {}),
        parts: [{ id: `p_${i}`, text: { text: i % 500 === 7 ? `${compactedMarker}\nSummary ${i}` : `Message ${i}` } }],
      }
      // Observe both the overlay merge and window derivation without replacing the store's snapshots.
      return i < count - cap ? new Proxy(m, { get(t, k, r) { reads++; return Reflect.get(t, k, r) } }) : m
    })
    store.setMessages("s1", rows)
    store.set("dividers", [
      { id: "d-leading", text: "leading", afterMessageId: "" },
      { id: "d-old", text: "old notice", afterMessageId: "m_10" },
      { id: "d-anchored", text: "anchored compaction", beforeMessageId: "m_507" },
      { id: "d-edge", text: "after the last hidden row", afterMessageId: `m_${count - cap - 1}` },
      { id: "d-recent", text: "recent notice", afterMessageId: `m_${count - 5}` },
      { id: "d-missing", text: "unanchored", afterMessageId: "gone" },
    ])
    const tailId = `m_${count - 1}`, tailPart = `p_${count - 1}`
    store.applyEvent({ seq: "1", session: "s1", messageStarted: { message: tailId, role: "ROLE_ASSISTANT" } })
    store.applyEvent({ seq: "2", session: "s1", partStarted: { message: tailId, part: tailPart, kind: "text" } })
    store.applyEvent({ seq: "3", session: "s1", messageStarted: { message: "live-only", role: "ROLE_ASSISTANT" } })
    store.flushOverlay()

    let prev = transcriptWindow(store.state, cap).entries
    for (let tick = 1; tick <= 5; tick++) {
      reads = 0
      store.applyEvent({ session: "s1", partAppended: { message: tailId, part: tailPart, textDelta: ` chunk-${tick}` } })
      store.flushOverlay()
      const win = transcriptWindow(store.state, cap, prev)
      expect(reads, `tick ${tick} reads before the window`).toBe(0)
      expect(win).toEqual(fullSliceReference(store.state, cap))
      expect(win.entries.map((e) => e.id)).toEqual(prev.map((e) => e.id))
      for (let i = 0; i < win.entries.length; i++) {
        if (win.entries[i]!.id === tailId) expect(win.entries[i]).not.toBe(prev[i])
        else expect(win.entries[i]).toBe(prev[i])
      }
      prev = win.entries
    }
    for (const size of [0, 1, 3, 25, 120, 2_000]) expect(transcriptWindow(store.state, size)).toEqual(fullSliceReference(store.state, size))
  })

  test("tail updates perform zero off-screen reads below length - 41 across 200, 2,000, and 20,000 rows (including with dividers)", () => {
    for (const count of [200, 2_000, 20_000]) {
      const store = createAppStore()
      store.openSession({
        id: "s1",
        agent: "hya-main",
        workdir: "/workspace",
        model: { providerId: "fake", modelId: "model" },
      })

      const rows: MessageInfo[] = Array.from({ length: count }, (_, i) => ({
        id: `m_${i}`,
        role: i % 2 === 0 ? "ROLE_USER" : "ROLE_ASSISTANT",
        agent: "hya-main",
        model: "fake/model",
        ...(i < count - 1 ? { finish: "FINISH_REASON_STOP" } : {}),
        parts: [{ id: `p_${i}`, text: { text: `row ${i}` } }],
      }))
      store.set("messages", rows)
      store.set("dividers", [
        { id: "d-offscreen", text: "old notice", afterMessageId: "m_5" },
        { id: "d-unanchored", text: "trailing notice", afterMessageId: "missing-id" },
      ])

      const tailId = `m_${count - 1}`
      const tailPart = `p_${count - 1}`
      store.applyEvent({ seq: "1", session: "s1", messageStarted: { message: tailId, role: "ROLE_ASSISTANT" } })
      store.applyEvent({ seq: "2", session: "s1", partStarted: { message: tailId, part: tailPart, kind: "text" } })
      store.flushOverlay()

      let offScreenReads = 0
      const proxiedState = new Proxy(store.state, {
        get(target, prop, receiver) {
          const val = Reflect.get(target, prop, receiver)
          if (prop === "mergedTranscript") {
            const arr = val as MessageInfo[]
            const cutoff = arr.length - 41
            return new Proxy(arr, {
              get(t, p, r) {
                if (typeof p === "string" && /^\d+$/.test(p) && Number(p) < cutoff) offScreenReads++
                return Reflect.get(t, p, r)
              },
            })
          }
          return val
        },
      })

      // Warm window
      const prev = transcriptWindow(proxiedState, 40)
      expect(prev.total).toBe(count + 2)
      expect(prev.entries).toHaveLength(40)
      expect(prev.entries.at(-1)?.id).toBe("d-unanchored")

      // Streaming tail delta via overlay flush
      store.applyEvent({ session: "s1", partAppended: { message: tailId, part: tailPart, textDelta: " updated" } })
      store.flushOverlay()
      offScreenReads = 0
      const next = transcriptWindow(proxiedState, 40, prev.entries)
      expect(offScreenReads, `count=${count} streaming tail flush off-screen reads`).toBe(0)
      expect(next.total).toBe(count + 2)
      expect(next.hidden).toBe(count + 2 - 40)
      expect(next.entries).toHaveLength(40)

      // Direct tail replacement via setMessages
      const replaced = [...rows]
      replaced[count - 1] = {
        ...replaced[count - 1]!,
        parts: [{ id: tailPart, text: { text: "replaced tail" } }],
      }
      store.setMessages("s1", replaced)
      offScreenReads = 0
      const afterSet = transcriptWindow(proxiedState, 40, next.entries)
      expect(offScreenReads, `count=${count} setMessages tail update off-screen reads`).toBe(0)
      expect(afterSet.total).toBe(count + 2)
    }
  })
})
