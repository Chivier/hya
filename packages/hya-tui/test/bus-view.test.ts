import { describe, expect, test } from "bun:test"
import type { BusMountConflict, BusMountEntry, BusRouteRule } from "../src/client"
import {
  busCandidateRows,
  busConflictBanner,
  busDetailHeaderLines,
  busMountLinesGrouped,
  busMountSummary,
  busPinTarget,
  busRouteCovers,
} from "../src/views/busView"
import { renderApp } from "./support/appHarness"

const sampleMounts: BusMountEntry[] = [
  {
    point: "hya.tool/read",
    domain: "hya.tool",
    kind: "tool",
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
]

const sampleConflicts: BusMountConflict[] = [
  {
    point: "hya.tool/read",
    topology: "BUS_MOUNT_TOPOLOGY_EXCLUSIVE_STACK",
    status: "BUS_MOUNT_STATUS_FALLBACK",
    tier: "BUS_SCOPE_TIER_GLOBAL",
    candidates: ["acme/semantic-read", "other/fast-read"],
    fallbackOwner: "builtin",
    reason: "undeclared same-tier tie at global tier; falling back to builtin",
  },
]

const sampleRoutes: BusRouteRule[] = [
  {
    caller: "acme/inspector",
    target: "hya.api/workspace-files",
    action: "BUS_ROUTE_ACTION_ALLOW",
    source: "config",
  },
]

describe("busView pure helpers", () => {
  test("groups mounts by domain with system domains first and formats summaries", () => {
    const lines = busMountLinesGrouped(sampleMounts, "")
    const dividers = lines.filter((l) => l.kind === "divider").map((l) => l.title)
    expect(dividers).toEqual([
      "hya.api (1)",
      "hya.hook (1)",
      "hya.tool (1 · 1 conflict)",
    ])
    expect(busMountSummary(sampleMounts[0]!)).toContain("builtin")
    expect(busMountSummary(sampleMounts[0]!)).toContain("tie: acme/semantic-read vs other/fast-read")
    expect(busMountSummary(sampleMounts[1]!)).toBe("hya/direct-shell → acme/audit-guard")
    expect(busConflictBanner(sampleConflicts)).toContain("1 mount conflict")
    expect(busConflictBanner([])).toBeUndefined()
  })

  test("filters conflicts-only and resolves candidate rows and pin targets", () => {
    const conflictsOnly = busMountLinesGrouped(sampleMounts, "", true)
    const points = conflictsOnly.filter((l) => l.kind === "mount").map((l) => l.mount.point)
    expect(points).toEqual(["hya.tool/read"])

    const rows = busCandidateRows(sampleMounts[0])
    expect(rows.map((r) => [r.id, r.role])).toEqual([
      ["acme/semantic-read", "CONFLICT"],
      ["other/fast-read", "CONFLICT"],
      ["builtin", "ACTIVE"],
    ])
    expect(busPinTarget(sampleMounts[0])).toEqual({
      point: "hya.tool/read",
      owner: "acme/semantic-read",
    })
    expect(busPinTarget(sampleMounts[0], "other/fast-read")).toEqual({
      point: "hya.tool/read",
      owner: "other/fast-read",
    })
    expect(busPinTarget(sampleMounts[1])).toBeUndefined()

    const header = busDetailHeaderLines(sampleMounts[2]!, sampleConflicts, [], sampleRoutes)
    expect(header.some((l) => l.includes("acme/inspector → allow"))).toBe(true)
  })

  test("shows a diagnostic once when the server lists it twice", () => {
    const point = "hya.hook/turn.admit"
    const message = "multiple mutable interceptors at global tier without explicit order: hya/agent-channels, hya/multi-agent"
    const line = `unlocked_pipeline_order: ${message}`
    const mount: BusMountEntry = { point, topology: "BUS_MOUNT_TOPOLOGY_ORDERED_PIPELINE", diagnostics: [line, "only here"] }
    const lines = busDetailHeaderLines(mount, [], [{ point, code: "unlocked_pipeline_order", message }], [])
    expect(lines.filter((l) => l.startsWith("!"))).toEqual([`! ${line}`, "! only here"])
  })

  test("matches route targets like the host and keeps its order", () => {
    // The same cases as `matches_route_targets_like_the_host` in hya-server.
    for (const [target, point, covers] of [
      ["hya.api/files", "hya.api/files", true],
      ["*", "hya.api/files", true],
      ["hya.api/*", "hya.api/files", true],
      ["*/files", "hya.api/files", true],
      ["demo/*/normalize", "demo/text/v2/normalize", true],
      ["hya.api/*", "hya.apix/files", false],
      ["hya.api/file?", "hya.api/files", false],
      ["hya-api/files", "hya.api/files", false],
      ["hya.api", "hya.api/files", false],
    ] as const) {
      expect([target, point, busRouteCovers({ caller: "*", target }, point)]).toEqual([target, point, covers])
    }
    const read = sampleMounts[0]!
    const routes: BusRouteRule[] = [
      { caller: "*", target: "hya.too/*", action: "BUS_ROUTE_ACTION_DENY", source: "config_limit" },
      { caller: "acme/*", target: "*/read", action: "BUS_ROUTE_ACTION_ALLOW", source: "admin_env" },
      { caller: "*", target: "*", action: "BUS_ROUTE_ACTION_DENY", source: "admin_env" },
    ]
    expect(busDetailHeaderLines(read, [], [], routes)).toContain("Routes: acme/* → allow (admin_env) · * → deny (admin_env)")
  })
})

describe("TUI /bus interactive view", () => {
  test("opens /bus domain tree with conflict banner, inspects stack, pins and unpins live", async () => {
    const app = await renderApp({
      seed: {
        busMounts: sampleMounts,
        busConflicts: sampleConflicts,
        busRoutes: sampleRoutes,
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

      // Toggle conflicts-only filter (`c`) to isolate hya.tool/read
      await app.press("c")
      await app.waitForText("conflicts only")
      expect(app.store.state.activeView?.selected).toBe("hya.tool/read")

      // Inspect hya.tool/read stack detail
      await app.press("RETURN")
      await app.waitForText("Bus › hya.tool/read")
      const detailFrame = app.frame()
      expect(detailFrame).toContain("acme/semantic-read")
      expect(detailFrame).toContain("other/fast-read")
      expect(detailFrame).toContain("builtin")

      // Select second candidate (`other/fast-read`) and pin with `p`
      await app.press("ARROW_DOWN")
      expect(app.store.state.activeView?.busCandidate).toBe("other/fast-read")
      await app.press("p")
      await app.waitForText("Pinned hya.tool/read → other/fast-read")

      // Conflict banner clears and store reloads live
      expect(app.store.state.busConflicts).toHaveLength(0)
      expect(app.store.state.busMounts.find((m) => m.point === "hya.tool/read")?.pinnedOwner).toBe("other/fast-read")
      expect(app.store.state.busGeneration).toBe("gen-2")

      // Unpin with `u` and verify policy POST + reload
      await app.press("u")
      await app.waitForText("Unpinned hya.tool/read")
      expect(app.store.state.busMounts.find((m) => m.point === "hya.tool/read")?.pinnedOwner).toBe("")
      expect(app.backend.calls.some((c) => c.method === "POST" && c.path === "/v2/bus/policy")).toBe(true)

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
