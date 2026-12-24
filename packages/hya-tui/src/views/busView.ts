import type { BusDiagnostic, BusMountCandidate, BusMountConflict, BusMountEntry } from "../client"
import { matchesFilter, plural, viewCell } from "./model"

export const busTopologyLabel = (topology?: string): string => {
  const short = (topology ?? "").replace(/^BUS_MOUNT_TOPOLOGY_/, "")
  return ({
    EXCLUSIVE_STACK: "exclusive",
    ORDERED_PIPELINE: "pipeline",
    FAN_OUT: "fan-out",
  }[short]) ?? (short ? short.toLowerCase().replace(/_/g, "-") : "—")
}

export const busStatusLabel = (status?: string): string => {
  const short = (status ?? "").replace(/^BUS_MOUNT_STATUS_/, "")
  return ({
    ACTIVE: "active",
    FALLBACK: "fallback",
    CONFLICT: "CONFLICT",
    EMPTY: "empty",
  }[short]) ?? (short ? short.toLowerCase() : "active")
}

export const busTierLabel = (tier?: string): string => {
  const short = (tier ?? "").replace(/^BUS_SCOPE_TIER_/, "")
  return ({
    BUILTIN: "builtin",
    GLOBAL: "global",
    PROFILE: "profile",
    PROJECT: "project",
    SESSION: "session",
  }[short]) ?? (short ? short.toLowerCase().replace(/_/g, "-") : "—")
}

export const busModeLabel = (mode?: string): string => {
  const short = (mode ?? "").replace(/^BUS_EXECUTION_MODE_/, "")
  return ({
    PURE: "pure",
    SCOPED: "scoped",
  }[short]) ?? (short ? short.toLowerCase() : "—")
}

export const busDomainOf = (mount: BusMountEntry): string => {
  if (mount.domain) return mount.domain
  const slash = mount.point.indexOf("/")
  return slash > 0 ? mount.point.slice(0, slash) : "other"
}

export const busTargetOf = (mount: BusMountEntry): string => {
  const slash = mount.point.indexOf("/")
  return slash >= 0 ? mount.point.slice(slash + 1) : mount.point
}

export const isBusMountConflicted = (mount: BusMountEntry): boolean => {
  const status = busStatusLabel(mount.status)
  return status === "CONFLICT" || status === "fallback" || (mount.conflictingProviders?.length ?? 0) > 0
}

/** A tool with several providers has an order, not a conflict. */
export const isBusToolShared = (mount: BusMountEntry): boolean =>
  busDomainOf(mount) === "hya.tool" && (mount.candidates?.length ?? 0) > 1

export const busConflictBanner = (conflicts: readonly BusMountConflict[]): string | undefined => {
  if (!conflicts.length) return undefined
  const frozen = conflicts.filter((c) => busStatusLabel(c.status) === "CONFLICT").length
  const fallback = conflicts.length - frozen
  const detail = [
    frozen ? `${frozen} frozen` : "",
    fallback ? `${fallback} fallback` : "",
  ].filter(Boolean).join(", ")
  return `⚠ ${plural(conflicts.length, "mount conflict")}${detail ? ` (${detail})` : ""} · c filters conflicts · Enter inspects`
}

export type BusTreeLine =
  | { kind: "divider"; domain: string; title: string }
  | { kind: "mount"; mount: BusMountEntry }

export function busMountLinesGrouped(
  mounts: readonly BusMountEntry[],
  filter: string,
  conflictsOnly = false,
): BusTreeLine[] {
  const kept = mounts.filter((m) => {
    if (conflictsOnly && !isBusMountConflicted(m) && !isBusToolShared(m)) return false
    if (!filter) return true
    const candidates = (m.candidates ?? []).map((c) => `${c.providerId} ${c.runtimeKind ?? ""} ${c.effectClass ?? ""}`).join("\n")
    return matchesFilter(
      `${m.point}\n${busDomainOf(m)}\n${m.kind ?? ""}\n${busTopologyLabel(m.topology)}\n${busStatusLabel(m.status)}\n${m.activeOwner ?? ""}\n${(m.pipelineOrder ?? []).join(" ")}\n${candidates}`,
      filter,
    )
  })
  const groups = new Map<string, BusMountEntry[]>()
  for (const mount of kept) {
    const domain = busDomainOf(mount)
    const list = groups.get(domain) ?? []
    list.push(mount)
    groups.set(domain, list)
  }
  const domains = [...groups.keys()].sort((a, b) => {
    const aSys = a.startsWith("hya.") ? 0 : 1
    const bSys = b.startsWith("hya.") ? 0 : 1
    return aSys - bSys || a.localeCompare(b)
  })
  const out: BusTreeLine[] = []
  for (const domain of domains) {
    const rows = groups.get(domain)!.sort((a, b) => a.point.localeCompare(b.point))
    const conflictCount = rows.filter(isBusMountConflicted).length
    const shared = rows.filter(isBusToolShared).length
    const title = `${domain} (${[rows.length, conflictCount ? plural(conflictCount, "conflict") : "", shared ? `${shared} shared` : ""].filter(Boolean).join(" · ")})`
    out.push({ kind: "divider", domain, title })
    for (const mount of rows) out.push({ kind: "mount", mount })
  }
  return out
}

/** The ranked providers of an exclusive mount, without tied ones. */
export const busProviderOrder = (mount: BusMountEntry): string[] =>
  busProviderIds(mount)
    .filter((id) => !mount.conflictingProviders?.includes(id))
    .map((id) => {
      const candidate = mount.candidates?.find((c) => c.providerId === id)
      return !candidate ? `${id} (not loaded)` : candidate.unavailable ? `${id} (unavailable)` : id
    })

/** All providers in order. For a tool, this includes those that are not loaded. */
const busProviderIds = (mount: BusMountEntry): string[] =>
  mount.providerOrder?.length ? mount.providerOrder : (mount.candidates ?? []).map((c) => c.providerId)

export const busSetBy = (mount: BusMountEntry): string | undefined =>
  ({ BUS_ORDER_SET_BY_AUTO: "auto", BUS_ORDER_SET_BY_USER: "user", BUS_ORDER_SET_BY_PROJECT: "project" })[mount.setBy ?? ""]

/** The project whose order a change goes to, or undefined for the user's own. */
export const busSaveProject = (view: { busSaveToProject?: boolean }, project: string): string | undefined =>
  view.busSaveToProject && project ? project : undefined

/** The order with `id` moved past the next loaded provider, if there is one. */
export function busMovedOrder(mount: BusMountEntry, id: string, step: -1 | 1): string[] | undefined {
  const loaded = (mount.candidates ?? []).map((c) => c.providerId)
  const at = loaded.indexOf(id), other = loaded[at + step]
  if (at < 0 || other === undefined) return undefined
  const order = busProviderIds(mount).filter((x) => x !== id)
  order.splice(order.indexOf(other) + (step > 0 ? 1 : 0), 0, id)
  return order
}

export function busMountSummary(mount: BusMountEntry): string {
  const topology = busTopologyLabel(mount.topology)
  const candidates = mount.candidates ?? []
  if (topology === "pipeline") {
    const chain = mount.pipelineOrder?.length
      ? mount.pipelineOrder
      : candidates.filter((c) => !c.isolated).map((c) => c.providerId)
    return chain.length ? chain.join(" → ") : "—"
  }
  if (topology === "fan-out") {
    const subs = candidates.filter((c) => !c.isolated).map((c) => c.providerId)
    return subs.length ? `${plural(subs.length, "subscriber")}: ${subs.join(", ")}` : "0 subscribers"
  }
  const owner = mount.activeOwner || candidates.find((c) => c.active)?.providerId || "—"
  const parts = [owner]
  const others = busProviderOrder(mount)
  if (others.length > 1) parts.push(`· order: ${others.join(" → ")}`)
  if (mount.conflictingProviders?.length) parts.push(`tie: ${mount.conflictingProviders.join(" vs ")}`)
  return parts.join(" ")
}

export function busMountRowText(mount: BusMountEntry, width: number): string {
  const nameWidth = Math.max(16, Math.min(30, Math.floor(width * 0.3)))
  const target = busTargetOf(mount)
  const topology = busTopologyLabel(mount.topology)
  const status = busStatusLabel(mount.status)
  const summary = busMountSummary(mount)
  return `${viewCell(target, nameWidth)} ${viewCell(topology, 10)} ${viewCell(status, 9)} ${summary}`.trimEnd()
}

export interface BusCandidateRow {
  id: string
  index: number
  candidate: BusMountCandidate
  role: "ACTIVE" | "SHADOWED" | "CONFLICT" | "ISOLATED" | "UNAVAILABLE" | "MEMBER"
}

export function busCandidateRows(mount: BusMountEntry | undefined): BusCandidateRow[] {
  if (!mount) return []
  const topology = busTopologyLabel(mount.topology)
  const conflictSet = new Set(mount.conflictingProviders ?? [])
  return (mount.candidates ?? []).map((candidate, index) => {
    const role: BusCandidateRow["role"] = candidate.isolated
      ? "ISOLATED"
      : conflictSet.has(candidate.providerId) && !candidate.active
        ? "CONFLICT"
        : candidate.active
          ? (topology === "exclusive" ? "ACTIVE" : "MEMBER")
          : candidate.shadowed
            ? "SHADOWED"
            : candidate.unavailable ? "UNAVAILABLE" : "MEMBER"
    return { id: candidate.providerId, index, candidate, role }
  })
}

export function busCandidateRowText(row: BusCandidateRow, width: number): string {
  const c = row.candidate
  const rank = `#${row.index + 1}`
  const roleTag = `[${row.role}]`
  const meta = [
    c.runtimeKind || "—",
    busTierLabel(c.tier),
    c.unavailable && row.role !== "UNAVAILABLE" ? "unavailable" : "",
    busModeLabel(c.mode),
    c.effectClass || "",
    c.lazy ? "lazy" : (c.instanceId ? `inst:${c.instanceId.slice(0, 8)}` : "ready"),
    c.replaces?.length ? `replaces:${c.replaces.join(",")}` : "",
    c.before?.length ? `before:${c.before.join(",")}` : "",
    c.after?.length ? `after:${c.after.join(",")}` : "",
  ].filter(Boolean).join(" · ")
  const providerWidth = Math.max(18, Math.min(28, Math.floor(width * 0.28)))
  return `${viewCell(rank, 3)}   ${viewCell(c.providerId, providerWidth)} ${viewCell(roleTag, 13)} ${meta}`.trimEnd()
}

export function busDetailHeaderLines(
  mount: BusMountEntry,
  conflicts: readonly BusMountConflict[],
  diagnostics: readonly BusDiagnostic[],
): string[] {
  const lines: string[] = [
    `${mount.point} · ${busTopologyLabel(mount.topology)} · ${busStatusLabel(mount.status)}${mount.activeOwner ? ` · owner ${mount.activeOwner}` : ""}`,
  ]
  const order = busTopologyLabel(mount.topology) === "exclusive" ? busProviderOrder(mount) : []
  if (order.length > 1) lines.push(`Provider order${busSetBy(mount) ? ` (${busSetBy(mount)})` : ""}: ${order.join(" → ")}`)
  if (mount.pipelineOrder?.length) {
    lines.push(`Pipeline order: ${mount.pipelineOrder.join(" → ")}`)
  }
  const matchedConflicts = conflicts.filter((c) => c.point === mount.point)
  if (mount.conflictReason) {
    lines.push(`⚠ Conflict: ${mount.conflictReason}`)
  } else if (matchedConflicts.length) {
    for (const c of matchedConflicts) {
      lines.push(`⚠ Conflict (${busTierLabel(c.tier)}): ${(c.candidates ?? []).join(" vs ")}${c.fallbackOwner ? ` · fallback ${c.fallbackOwner}` : " · frozen"}${c.reason ? ` · ${c.reason}` : ""}`)
    }
  }
  // The server repeats a mount's own diagnostics in the list for the whole scope.
  const notes = diagnostics.filter((x) => x.point === mount.point).map((d) => `${d.code || "diagnostic"}: ${d.message || ""}`)
  for (const note of new Set([...notes, ...(mount.diagnostics ?? [])])) lines.push(`! ${note}`)
  return lines
}
