import { describe, expect, test } from "bun:test"
import type { BusMountConflict, BusMountEntry } from "../src/client"
import {
  busCandidateRows,
  busConflictBanner,
  busDetailHeaderLines,
  busMountLinesGrouped,
  busMountSummary,
  busMovedOrder,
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

  test("moves a provider past the next loaded one and keeps the others in place", () => {
    const peek: BusMountEntry = {
      ...sampleMounts[3]!,
      setBy: "BUS_ORDER_SET_BY_USER",
      providerOrder: ["acme/peek", "acme/off", "other/fast-peek", "builtin"],
    }
    expect(busProviderOrder(peek)[1]).toBe("acme/off (not loaded)")
    expect(busDetailHeaderLines(peek, [], [])[1]).toStartWith("Provider order (user): acme/peek (unavailable) → acme/off (not loaded)")
    expect(busMovedOrder(peek, "other/fast-peek", -1)).toEqual(["other/fast-peek", "acme/peek", "acme/off", "builtin"])
    expect(busMovedOrder(peek, "acme/peek", 1)).toEqual(["acme/off", "other/fast-peek", "acme/peek", "builtin"])
    expect(busMovedOrder(peek, "acme/peek", -1)).toBeUndefined()
    expect(busMovedOrder(peek, "builtin", 1)).toBeUndefined()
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

  test("moves a tool provider and returns the tool to the default order", async () => {
    const app = await renderApp({ seed: { busMounts: sampleMounts } })
    const sent = () => app.backend.calls.filter((c) => c.path === "/v2/bus/priority").map((c) => c.body)
    try {
      await app.submit("/bus peek")
      await app.waitForText("hya.tool")
      await app.press("RETURN")
      await app.waitForText("u/d move up/down")
      await app.press("u")
      await app.waitForText("acme/peek is already first")
      await app.press("ARROW_DOWN")
      await app.press("d")
      await app.waitForText("builtin serves peek")
      expect(app.frame()).toContain("Provider order (user): acme/peek (unavailable) → builtin → other/fast-peek")
      expect(app.store.state.activeView?.busCandidate).toBe("other/fast-peek")
      await app.press("a")
      await app.waitForText("other/fast-peek serves peek · default order")
      expect(app.frame()).toContain("Provider order (auto): ")
      expect(sent()).toEqual([
        { tool: "peek", providers: ["acme/peek", "builtin", "other/fast-peek"] },
        { tool: "peek", auto: true },
      ])
    } finally {
      await app.dispose()
    }
  })

  test("saves an order for the project only when it is fully trusted", async () => {
    const app = await renderApp({ seed: { busMounts: sampleMounts, busProject: "/work/app" } })
    const sent = () => app.backend.calls.filter((c) => c.path === "/v2/bus/priority").map((c) => c.body)
    try {
      await app.submit("/bus peek")
      await app.waitForText("hya.tool")
      await app.press("RETURN")
      await app.waitForText("Changes are saved for: you")
      expect(app.frame()).toContain("p you/project")
      await app.press("p")
      await app.waitForText("Changes are saved for: the project (/work/app)")
      await app.press("d")
      await app.waitForText("other/fast-peek serves peek · saved in the project")
      expect(app.frame()).toContain("Provider order (project): other/fast-peek → acme/peek (unavailable) → builtin")
      expect(sent()).toEqual([{ tool: "peek", providers: ["other/fast-peek", "acme/peek", "builtin"], project: true, directory: "/work/app" }])

      // The order of the project is not taken over as the user's.
      await app.press("p")
      await app.waitForText("Changes are saved for you")
      await app.press("u")
      await app.waitForText("The project sets the order of peek here")
      expect(sent()).toHaveLength(1)

      await app.press("p")
      await app.waitForText("Changes are saved for: the project")
      await app.press("a")
      await app.waitForText("no order of the project")
      expect(sent()[1]).toEqual({ tool: "peek", auto: true, project: true, directory: "/work/app" })

      // Another root of the project can still set the order.
      app.backend.busOtherRootSets = true
      await app.press("a")
      await app.waitForText("another root of the project sets the order")

      // The choice goes away with the trust.
      app.backend.busProject = ""
      await app.press("r")
      await app.waitForText("Refreshed")
      expect(app.frame()).not.toContain("Changes are saved for")
      expect(app.frame()).not.toContain("p you/project")
      await app.press("p")
      await app.waitForText("Only a fully trusted project can have its own order")
      await app.press("u")
      await app.waitForText("The project sets the order of peek here")
      expect(app.frame()).not.toContain("p to change it there")
    } finally {
      await app.dispose()
    }
  })

  test("names the provider of the open session, and tells a saved order from a failed refresh", async () => {
    const app = await renderApp({ seed: { busMounts: sampleMounts } })
    try {
      await app.submit("/bus peek")
      await app.waitForText("hya.tool")
      await app.press("RETURN")
      await app.waitForText("u/d move up/down")
      app.backend.busGlobalOwner = "acme/global"
      await app.press("a")
      await app.waitForText("other/fast-peek serves peek · default order")
      expect(app.frame()).not.toContain("next turn")
      app.backend.busReadError = "read failed"
      await app.press("a")
      await app.waitForText("Order saved, but the refresh failed: ")
      expect(app.frame()).not.toContain("Order not changed")
    } finally {
      await app.dispose()
    }
  })

  test("reports a refused order and leaves other mounts alone", async () => {
    const app = await renderApp({ seed: { busMounts: sampleMounts } })
    try {
      await app.submit("/bus workspace-files")
      await app.waitForText("hya.api")
      await app.press("RETURN")
      await app.waitForText("Bus › hya.api/workspace-files")
      await app.press("u")
      await app.waitForText("Only a tool with several providers")
      // Back to the list, clear the filter, close.
      for (let i = 0; i < 3 && app.store.state.activeView; i++) await app.press("ESCAPE")
      expect(app.store.state.activeView).toBeUndefined()
      await app.submit("/bus peek")
      await app.waitForText("hya.tool")
      await app.press("RETURN")
      await app.waitForText("u/d move up/down")
      app.backend.busMounts = []
      await app.press("d")
      await app.waitForText("Order not changed: ")
    } finally {
      await app.dispose()
    }
  })
})
