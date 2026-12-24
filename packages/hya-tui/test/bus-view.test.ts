import { describe, expect, test } from "bun:test"
import type { BusMountConflict, BusMountEntry } from "../src/client"
import {
  busCandidateRows,
  busConflictBanner,
  busDetailHeaderLines,
  busMountLinesGrouped,
  busMountSummary,
  busProviderOrder,
} from "../src/views/busView"
import { renderApp } from "./support/appHarness"

const sampleMounts: BusMountEntry[] = [
  {
    point: "hya.uri/read",
    domain: "hya.uri",
    kind: "uri",
    topology: "BUS_MOUNT_TOPOLOGY_EXCLUSIVE_STACK",
    status: "BUS_MOUNT_STATUS_FALLBACK",
    activeOwner: "builtin",
    conflictingProviders: ["acme/semantic-read", "other/fast-read"],
    conflictReason: "undeclared same-tier tie at global tier; falling back to builtin",
    candidates: [
      {
        providerId: "acme/semantic-read",
        runtimeKind: "native",
        tier: "BUS_SCOPE_TIER_GLOBAL",
        mode: "BUS_EXECUTION_MODE_SCOPED",
        effectClass: "read_only",
        active: false,
        shadowed: false,
      },
      {
        providerId: "other/fast-read",
        runtimeKind: "native",
        tier: "BUS_SCOPE_TIER_GLOBAL",
        mode: "BUS_EXECUTION_MODE_PURE",
        effectClass: "read_only",
        active: false,
        shadowed: false,
      },
      {
        providerId: "builtin",
        runtimeKind: "builtin",
        tier: "BUS_SCOPE_TIER_BUILTIN",
        mode: "BUS_EXECUTION_MODE_SCOPED",
        effectClass: "read_only",
        active: true,
        shadowed: false,
      },
    ],
  },
  {
    point: "hya.hook/tool.execute.before",
    domain: "hya.hook",
    kind: "hook",
    topology: "BUS_MOUNT_TOPOLOGY_ORDERED_PIPELINE",
    status: "BUS_MOUNT_STATUS_ACTIVE",
    pipelineOrder: ["hya/direct-shell", "acme/audit-guard"],
    candidates: [
      {
        providerId: "hya/direct-shell",
        runtimeKind: "native",
        tier: "BUS_SCOPE_TIER_GLOBAL",
        mode: "BUS_EXECUTION_MODE_SCOPED",
        active: true,
      },
      {
        providerId: "acme/audit-guard",
        runtimeKind: "process",
        tier: "BUS_SCOPE_TIER_PROJECT",
        mode: "BUS_EXECUTION_MODE_SCOPED",
        active: true,
        after: ["hya/direct-shell"],
      },
    ],
  },
  {
    point: "hya.api/workspace-files",
    domain: "hya.api",
    kind: "api",
    topology: "BUS_MOUNT_TOPOLOGY_EXCLUSIVE_STACK",
    status: "BUS_MOUNT_STATUS_ACTIVE",
    activeOwner: "hya/workspace-files",
    candidates: [
      {
        providerId: "hya/workspace-files",
        runtimeKind: "native",
        tier: "BUS_SCOPE_TIER_GLOBAL",
        mode: "BUS_EXECUTION_MODE_SCOPED",
        active: true,
      },
    ],
  },
  {
    point: "hya.tool/peek",
    domain: "hya.tool",
    kind: "tool",
    topology: "BUS_MOUNT_TOPOLOGY_EXCLUSIVE_STACK",
    status: "BUS_MOUNT_STATUS_ACTIVE",
    activeOwner: "other/fast-peek",
    candidates: [
      { providerId: "acme/peek", tier: "BUS_SCOPE_TIER_PROJECT", unavailable: true },
      { providerId: "other/fast-peek", tier: "BUS_SCOPE_TIER_GLOBAL", active: true },
      { providerId: "builtin", tier: "BUS_SCOPE_TIER_BUILTIN", shadowed: true },
    ],
  },
]

const sampleConflicts: BusMountConflict[] = [
  {
    point: "hya.uri/read",
    topology: "BUS_MOUNT_TOPOLOGY_EXCLUSIVE_STACK",
    status: "BUS_MOUNT_STATUS_FALLBACK",
    tier: "BUS_SCOPE_TIER_GLOBAL",
    candidates: ["acme/semantic-read", "other/fast-read"],
    fallbackOwner: "builtin",
    reason: "undeclared same-tier tie at global tier; falling back to builtin",
  },
]

describe("busView pure helpers", () => {
  test("groups mounts by domain with system domains first and formats summaries", () => {
    const lines = busMountLinesGrouped(sampleMounts, "")
    const dividers = lines.filter((l) => l.kind === "divider").map((l) => l.title)
    expect(dividers).toEqual([
      "hya.api (1)",
      "hya.hook (1)",
      "hya.tool (1 · 1 shared)",
      "hya.uri (1 · 1 conflict)",
    ])
    expect(busMountSummary(sampleMounts[0]!)).toContain("builtin")
    expect(busMountSummary(sampleMounts[0]!)).toContain("tie: acme/semantic-read vs other/fast-read")
    expect(busMountSummary(sampleMounts[1]!)).toBe("hya/direct-shell → acme/audit-guard")
    expect(busConflictBanner(sampleConflicts)).toContain("1 mount conflict")
    expect(busConflictBanner([])).toBeUndefined()
  })

  test("filters conflicts-only and resolves candidate rows", () => {
    const conflictsOnly = busMountLinesGrouped(sampleMounts, "", true)
    const points = conflictsOnly.filter((l) => l.kind === "mount").map((l) => l.mount.point)
    expect(points).toEqual(["hya.tool/peek", "hya.uri/read"])

    const rows = busCandidateRows(sampleMounts[0])
    expect(rows.map((r) => [r.id, r.role])).toEqual([
      ["acme/semantic-read", "CONFLICT"],
      ["other/fast-read", "CONFLICT"],
      ["builtin", "ACTIVE"],
    ])
  })

  test("a shared tool shows its full order, the active and the unavailable provider", () => {
    const peek = sampleMounts[3]!
    const order = "acme/peek (unavailable) → other/fast-peek → builtin"
    expect(busProviderOrder(peek).join(" → ")).toBe(order)
    expect(busMountSummary(peek)).toBe(`other/fast-peek · order: ${order}`)
    expect(busDetailHeaderLines(peek, sampleConflicts, [])).toEqual([
      "hya.tool/peek · exclusive · active · owner other/fast-peek",
      `Provider order: ${order}`,
    ])
    expect(busCandidateRows(peek).map((r) => r.role)).toEqual(["UNAVAILABLE", "ACTIVE", "SHADOWED"])
  })

  test("shows a diagnostic once when the server lists it twice", () => {
    const point = "hya.hook/turn.admit"
    const message = "multiple mutable interceptors at global tier without explicit order: hya/agent-channels, hya/multi-agent"
    const line = `unlocked_pipeline_order: ${message}`
    const mount: BusMountEntry = { point, topology: "BUS_MOUNT_TOPOLOGY_ORDERED_PIPELINE", diagnostics: [line, "only here"] }
    const lines = busDetailHeaderLines(mount, [], [{ point, code: "unlocked_pipeline_order", message }])
    expect(lines.filter((l) => l.startsWith("!"))).toEqual([`! ${line}`, "! only here"])
  })

})

describe("TUI /bus interactive view", () => {
  test("opens /bus domain tree with conflict banner, and inspects the provider order", async () => {
    const app = await renderApp({
      seed: {
        busMounts: sampleMounts,
        busConflicts: sampleConflicts,
      },
    })
    try {
      await app.submit("/bus")
      await app.waitForText("Bus Mounts")
      await app.waitForText("1 mount conflict")

      const listFrame = app.frame()
      expect(listFrame).toContain("hya.tool")
      expect(listFrame).toContain("hya.hook")
      expect(listFrame).toContain("hya/direct-shell → acme/audit-guard")

      // Toggle conflicts-only filter (`c`) to keep the tie and the shared tool
      await app.press("c")
      await app.waitForText("conflicts and shared tools")
      expect(app.store.state.activeView?.selected).toBe("hya.tool/peek")
      expect(app.frame()).not.toContain("hya.hook")

      await app.press("RETURN")
      await app.waitForText("Bus › hya.tool/peek")
      const detailFrame = app.frame()
      expect(detailFrame).toContain("Provider order: acme/peek (unavailable) → other/fast-peek → builtin")
      expect(detailFrame).toContain("[UNAVAILABLE]")
      await app.press("ARROW_DOWN")
      expect(app.store.state.activeView?.busCandidate).toBe("other/fast-peek")

      // Close back to list then close view
      await app.press("ESCAPE")
      await app.waitForText("Bus Mounts")
      await app.press("ESCAPE")
      expect(app.store.state.activeView).toBeUndefined()
    } finally {
      await app.dispose()
    }
  })
})
