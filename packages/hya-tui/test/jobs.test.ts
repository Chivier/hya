import { describe, expect, test } from "bun:test"
import { createAppStore, jobsText, mainContent, mergeJob, runningJobs, statusLine, statusLineText, toolCard } from "../src/state/store"
import { defaultSegments } from "../src/config/tuiConfig"
import { renderApp } from "./support/appHarness"

describe("background jobs", () => {
  test("session jobs seed the store and job events merge by id", () => {
    const store = createAppStore()
    store.set("ready", true)
    store.openSession({ id: "s1", agent: "a", workdir: "/w", jobs: [{ id: "j1", command: "npm run dev", status: "running", startedAt: "2026-01-01T00:00:00Z", outputPath: "/w/.hya/jobs/j1.log" }] })
    expect(store.state.jobs.map((j) => j.id)).toEqual(["j1"])
    expect(statusLineText(statusLine(store.state, defaultSegments, 120), 120)).toContain("1 bg job")

    store.applyEvent({ seq: "5", session: "s1", jobUpdated: { job: { id: "j2", command: "cargo test", status: "running", startedAt: "2026-01-01T00:00:10Z", outputPath: "/w/.hya/jobs/j2.log" } } })
    expect(runningJobs(store.state.jobs)).toBe(2)
    expect(statusLineText(statusLine(store.state, defaultSegments, 120), 120)).toContain("2 bg jobs")

    store.applyEvent({ seq: "6", session: "s1", jobUpdated: { job: { id: "j2", status: "exited", exitCode: 0, finishedAt: "2026-01-01T00:01:15Z" } } })
    store.applyEvent({ seq: "7", session: "s1", jobUpdated: { job: { id: "j2", notified: true } } })
    store.applyEvent({ seq: "8", session: "other", jobUpdated: { job: { id: "j9", status: "running" } } })
    const j2 = store.state.jobs.find((j) => j.id === "j2")!
    expect(j2).toMatchObject({ command: "cargo test", status: "exited", exitCode: 0, notified: true })
    expect(store.state.jobs).toHaveLength(2)
    expect(runningJobs(store.state.jobs)).toBe(1)

    store.set("view", "jobs")
    const text = mainContent(store.state)
    expect(text).toContain("● j1  running")
    expect(text).toContain("○ j2  exited 0  1m05s  cargo test")
    expect(text).toContain("/w/.hya/jobs/j2.log")
    store.applyEvent({ seq: "9", session: "s1", jobUpdated: { job: { id: "j3", command: "npm run dev", status: "running", tty: true, notify: "ready", startedAt: "2026-01-01T00:02:00Z", outputPath: "/w/.hya/jobs/j3.log" } } })
    expect(mainContent(store.state)).toContain("/w/.hya/jobs/j3.log  [tty · notify /ready/]")
  })

  test("no status segment without running jobs; merge keeps unchanged fields", () => {
    const store = createAppStore()
    store.openSession({ id: "s1", agent: "a", workdir: "/w" })
    expect(statusLineText(statusLine(store.state, ["jobs"], 120), 120)).toBe("")
    expect(jobsText([])).toBe("No background jobs in this session.")
    expect(mergeJob([{ id: "a", command: "x", status: "running" }], { id: "a", status: "stopped" })).toEqual([{ id: "a", command: "x", status: "stopped" }])
  })

  test("the jobs view keeps the service tag after completion and notification", async () => {
    const app = await renderApp({
      seed: { sessions: [{ id: "s1", agent: "a", workdir: "/w" }] },
      startup: { continue: false, session: "s1" },
    })
    try {
      app.backend.emitSession("s1", { jobUpdated: { job: { id: "j1", command: "npm run dev", status: "running", service: true } } })
      app.backend.emitSession("s1", { jobUpdated: { job: { id: "j1", status: "exited", exitCode: 0 } } })
      app.backend.emitSession("s1", { jobUpdated: { job: { id: "j1", notified: true } } })
      await app.controller.submit("/jobs")
      await app.waitForText("[service]")
      expect(app.frame()).toContain("j1  exited 0")
      expect(app.store.state.jobs[0]).toMatchObject({ service: true, status: "exited", notified: true })
    } finally {
      await app.dispose()
    }
  })

  test("bash card names a background job", () => {
    const card = toolCard({ tool: "bash", state: "TOOL_STATE_COMPLETED", inputJson: JSON.stringify({ command: "npm run dev", background: true }), outputJson: JSON.stringify({ output: "[background job j1 started]", metadata: { background: true, jobId: "j1" } }) })
    expect(card.summary).toBe("npm run dev · background j1")
  })

  test("oom kill and residual processes render and survive JobNotified defaults", async () => {
    const app = await renderApp({
      seed: { sessions: [{ id: "s1", agent: "a", workdir: "/w" }] },
      startup: { continue: false, session: "s1" },
    })
    try {
      app.backend.emitSession("s1", { jobUpdated: { job: { id: "j-oom", command: "python heavy.py", status: "running", startedAt: "2026-01-01T00:00:00Z", outputPath: "/w/.hya/jobs/j-oom.log" } } })
      app.backend.emitSession("s1", { jobUpdated: { job: { id: "j-oom", status: "exited", exitCode: 137, signal: 9, oomKilled: true, finishedAt: "2026-01-01T00:00:12Z", residualProcesses: [{ pid: 4242, command: "sleep 30" }] } } })
      // Subsequent JobNotified emits proto3 defaults (false / []); they must not wipe OOM or residual metadata.
      app.backend.emitSession("s1", { jobUpdated: { job: { id: "j-oom", notified: true, oomKilled: false, residualProcesses: [] } } })
      await app.controller.submit("/jobs")
      await app.waitForText("likely out of memory")
      const frame = app.frame()
      expect(frame).toContain("j-oom  exited 137 (likely out of memory)")
      expect(frame).toContain("left running when the shell exited:")
      expect(frame).toContain("pid 4242: sleep 30")
      expect(app.store.state.jobs[0]).toMatchObject({
        oomKilled: true,
        signal: 9,
        notified: true,
        residualProcesses: [{ pid: 4242, command: "sleep 30" }],
      })
    } finally {
      await app.dispose()
    }
  })

  test("jobsText formats Case B OOM (exit 137 without signal) and OOM without exit code", () => {
    const text = jobsText([
      { id: "j1", command: "bash -c 'python heavy.py'", status: "exited", exitCode: 137, oomKilled: true, outputPath: "/w/j1.log" },
      { id: "j2", command: "heavy", status: "exited", oomKilled: true, outputPath: "/w/j2.log" },
      { id: "j3", command: "exit 137", status: "exited", exitCode: 137, outputPath: "/w/j3.log" },
    ])
    expect(text).toContain("○ j1  exited 137 (likely out of memory)")
    expect(text).toContain("○ j2  killed: likely out of memory")
    expect(text).toContain("○ j3  exited 137  ")
    expect(text).not.toContain("j3  exited 137 (likely out of memory)")
  })
})
