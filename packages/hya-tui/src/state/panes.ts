import type { KeyLike } from "../keyBindings"
import type { ActiveView } from "./view"

export type SidebarMode = "auto" | "open" | "closed"
export const layoutBreakpoints = { sidebar: 150, projectsSidebar: 150 } as const, sidebarMinColumns = 29
export const sidebarVisible = (m: SidebarMode, cols: number) => cols >= layoutBreakpoints.sidebar && m !== "closed"
export const toggledSidebar = (m: SidebarMode, cols: number): SidebarMode => cols < layoutBreakpoints.sidebar ? m : sidebarVisible(m, cols) ? "closed" : "auto"
export const sidebarTooNarrowNotice = `Sidebar needs ${layoutBreakpoints.sidebar}+ columns · the status line shows its Context`
export const projectsSidebarVisible = (m: SidebarMode, cols: number) => m === "auto" ? cols >= layoutBreakpoints.projectsSidebar : m === "open"
export const toggledProjectsSidebar = (m: SidebarMode, cols: number): SidebarMode => projectsSidebarVisible(m, cols) ? "closed" : "open"
export const wrapLineCount = (text: string, width: number): number => { const ws = width > 0 ? text.split(/\s+/).filter(Boolean) : []; if (!ws.length) return 1; let lines = 1, col = 0; for (const w of ws) if (!col) col = w.length; else if (col + 1 + w.length > width) { lines++; col = w.length } else col += 1 + w.length; return lines }
export const parseSwitch = (arg: string | undefined, cur: boolean, usage = "Usage: [on|off]") => { const a = (arg ?? "").toLowerCase(); if (!a) return !cur; if (a === "on" || a === "show" || a === "open") return true; if (a === "off" || a === "hide" || a === "close") return false; throw new Error(usage) }

export const corePaneKinds = ["conversation", "composer", "activity", "status", "layout"] as const
export const bundledPaneKinds = ["projects", "sessions", "todos", "context", "jobs"] as const
export const paneKinds = [...corePaneKinds, ...bundledPaneKinds, "extension"] as const
export type BundledPaneKind = typeof bundledPaneKinds[number]
export type PaneKind = typeof paneKinds[number]
export interface PaneDefinition { title: string; selectable: boolean; minColumns: number; minRows: number }
export const paneDefinitions: Record<PaneKind, PaneDefinition> = {
  conversation: { title: "Conversation", selectable: false, minColumns: 12, minRows: 3 }, composer: { title: "Message editor", selectable: true, minColumns: 12, minRows: 3 },
  activity: { title: "Agent activity", selectable: false, minColumns: 8, minRows: 1 }, status: { title: "Status", selectable: false, minColumns: 8, minRows: 2 },
  layout: { title: "Layout tree", selectable: true, minColumns: 24, minRows: 10 }, projects: { title: "Projects", selectable: true, minColumns: 8, minRows: 3 },
  sessions: { title: "Sessions", selectable: true, minColumns: 8, minRows: 3 }, todos: { title: "Todos", selectable: false, minColumns: 8, minRows: 2 },
  context: { title: "Context", selectable: false, minColumns: 8, minRows: 2 }, jobs: { title: "Jobs", selectable: true, minColumns: 8, minRows: 5 },
  extension: { title: "Extension", selectable: true, minColumns: 8, minRows: 3 },
}
export type PaneAxis = "horizontal" | "vertical"
export type PaneDirection = "left" | "right" | "up" | "down"
export type LayoutDirection = "row" | "column"
export interface PaneLeaf { type: "pane"; id: string; kind: PaneKind; panel?: string; instance?: string; title?: string; pinned?: boolean; params?: unknown }
export type PaneSize = { mode: "weight"; value: number } | { mode: "content" }
export interface PaneChild { node: PaneNode; size: PaneSize }
export interface PaneSplit { type: "split"; id: string; direction: LayoutDirection; children: PaneChild[] }
export type PaneNode = PaneLeaf | PaneSplit
export interface PaneLayout { version: 4; root: PaneNode; active: string }
export interface Rect { left: number; top: number; right: number; bottom: number }
export interface VisiblePaneOptions { hasSurface?: (kind: BundledPaneKind) => boolean; hasExtensionPanel?: (panel: string) => boolean }
export const maxPanes = 32, extensionPanelKey = /^[A-Za-z0-9][A-Za-z0-9._/-]{0,127}#[a-z0-9][a-z0-9._-]{0,63}$/

const weighted = (node: PaneNode, value = 1): PaneChild => ({ node, size: { mode: "weight", value: Math.max(Number.MIN_VALUE, value) } }), content = (node: PaneNode): PaneChild => ({ node, size: { mode: "content" } })
export const paneNodes = (n: PaneNode): PaneNode[] => n.type === "pane" ? [n] : [n, ...n.children.flatMap((c) => paneNodes(c.node))]
export const paneLeaves = (n: PaneNode): PaneLeaf[] => paneNodes(n).filter((x): x is PaneLeaf => x.type === "pane")
export const isSelectablePane = (p: PaneLeaf) => paneDefinitions[p.kind].selectable
export const selectablePanes = (r: PaneNode) => paneLeaves(r).filter(isSelectablePane)
export const normalizePaneFocus = (l: PaneLayout): PaneLayout => { const ps = selectablePanes(l.root), a = ps.find((p) => p.id === l.active)?.id ?? ps.find((p) => p.kind === "composer")?.id ?? ps[0]?.id; return !a || a === l.active ? l : { ...l, active: a } }
export function normalizePaneNode(node: PaneNode): PaneNode {
  if (node.type === "pane") return node; const children: PaneChild[] = []
  for (const child of node.children) {
    const nested = normalizePaneNode(child.node); if (nested.type === "split" && !nested.children.length) continue
    if (nested.type === "split" && nested.direction === node.direction) {
      if (child.size.mode === "weight" && nested.children.every((i) => i.size.mode === "weight")) { const tot = nested.children.reduce((s, i) => s + (i.size.mode === "weight" ? i.size.value : 0), 0); children.push(...nested.children.map((i) => weighted(i.node, child.size.mode === "weight" && i.size.mode === "weight" ? child.size.value * (i.size.value / tot) : 1))); continue }
      if (child.size.mode === "content") { children.push(...nested.children.map((i) => content(i.node))); continue }
    }
    children.push(nested === child.node ? child : { ...child, node: nested })
  }
  return children.length === 1 ? children[0]!.node : children.length === node.children.length && children.every((c, i) => c === node.children[i]) ? node : { ...node, children }
}
const finish = (l: PaneLayout, root: PaneNode, active = l.active): PaneLayout => normalizePaneFocus({ version: 4, root: normalizePaneNode(root), active }), mkLeaf = (id: number, kind: PaneKind): PaneLeaf => ({ type: "pane", id: `pane-${id}`, kind })
export const chatPaneLayout = (): PaneLayout => ({ version: 4, active: "pane-1", root: { type: "split", id: "group-2", direction: "column", children: [weighted(mkLeaf(6, "conversation")), content(mkLeaf(7, "activity")), content(mkLeaf(1, "composer"))] } })
export const defaultPaneLayout = (): PaneLayout => ({ version: 4, active: "pane-1", root: { type: "split", id: "group-1", direction: "row", children: [weighted(mkLeaf(2, "projects"), .1), weighted(chatPaneLayout().root, .792), weighted({ type: "split", id: "group-3", direction: "column", children: [weighted(mkLeaf(3, "sessions"), .62), weighted(mkLeaf(4, "todos"), .1368), weighted(mkLeaf(5, "context"), .2432)] }, .108)] } })
export function visiblePaneRoot(root: PaneNode, cols: number, sidebar: SidebarMode, projectsSidebar: SidebarMode, opts: VisiblePaneOptions = {}): PaneNode {
  const right = sidebarVisible(sidebar, cols), left = projectsSidebarVisible(projectsSidebar, cols)
  const keep = (n: PaneNode): PaneNode | undefined => n.type === "pane" ? ((n.kind === "projects" && (!left || opts.hasSurface?.("projects") === false)) || ((n.kind === "sessions" || n.kind === "todos" || n.kind === "context") && (!right || opts.hasSurface?.(n.kind) === false)) || (n.kind === "jobs" && opts.hasSurface?.("jobs") === false) || (n.kind === "extension" && n.panel && opts.hasExtensionPanel?.(n.panel) === false) ? undefined : n) : (() => { const ch = n.children.flatMap((c) => { const k = keep(c.node); return k ? [k === c.node ? c : { ...c, node: k }] : [] }); return !ch.length ? undefined : ch.length === 1 ? ch[0]!.node : ch.length === n.children.length && ch.every((c, i) => c === n.children[i]) ? n : { ...n, children: ch } })()
  return keep(root) ?? { type: "pane", id: "pane-1", kind: "composer" }
}
export const visiblePaneLayout = (l: PaneLayout, cols: number, sb: SidebarMode, psb: SidebarMode, o: VisiblePaneOptions = {}) => normalizePaneFocus({ ...l, root: visiblePaneRoot(l.root, cols, sb, psb, o) })
const mapNode = (n: PaneNode, id: string, fn: (x: PaneNode) => PaneNode): PaneNode => n.id === id ? fn(n) : n.type === "pane" ? n : (() => { const ch = n.children.map((c) => { const x = mapNode(c.node, id, fn); return x === c.node ? c : { ...c, node: x } }); return ch.every((c, i) => c === n.children[i]) ? n : { ...n, children: ch } })()
const editSplit = (r: PaneNode, id: string, fn: (n: PaneSplit) => PaneChild[]) => mapNode(r, id, (n) => n.type === "split" ? { ...n, children: fn(n) } : n)
const parentOf = (r: PaneNode, id: string) => paneNodes(r).find((n): n is PaneSplit => n.type === "split" && n.children.some((c) => c.node.id === id))
export function resolvePaneNode(layout: PaneLayout, target: string): PaneNode {
  if (target === "root") return layout.root
  const ms = paneNodes(layout.root).filter((n) => n.id === target || (n.type === "pane" && n.kind === target))
  if (!ms.length) throw new Error(`Unknown pane or container: ${target}`)
  if (ms.length > 1) throw new Error(`Pane ${target} is ambiguous; use a pane id: ${ms.map((n) => n.id).join(", ")}`)
  return ms[0]!
}
const nextId = (r: PaneNode, pfx: "pane" | "group") => { const max = Math.max(0, ...paneNodes(r).map((n) => n.id.startsWith(`${pfx}-`) ? Number(n.id.slice(pfx.length + 1)) : 0)); if (max >= Number.MAX_SAFE_INTEGER) throw new Error(`${pfx} id space exhausted`); return `${pfx}-${max + 1}` }
const paneJob = (kind: PaneKind, panel?: string): { kind: PaneKind; panel?: string } => { if (kind !== "extension") return { kind }; if (!panel || !extensionPanelKey.test(panel)) throw new Error("Extension panes require a <bundle>#<panel> key"); return { kind, panel } }
const newPane = (l: PaneLayout, kind: PaneKind, panel?: string): PaneLeaf => { if (paneLeaves(l.root).length >= maxPanes) throw new Error(`A layout supports at most ${maxPanes} panes`); if (kind === "conversation" || kind === "composer") throw new Error(`Use /layout assign ${kind} to move the ${kind} pane`); return { type: "pane", id: nextId(l.root, "pane"), ...paneJob(kind, panel) } }
const checkIndex = (i: number, n: number) => { if (!Number.isInteger(i) || i < 0 || i > n) throw new Error(`Insertion index must be an integer from 0 to ${n}`) }
const detach = (n: PaneNode, id: string): PaneNode | undefined => n.id === id ? undefined : n.type === "pane" ? n : { ...n, children: n.children.flatMap((c) => { const x = detach(c.node, id); return x ? [{ ...c, node: x }] : [] }) }

export function insertPane(l: PaneLayout, container: string, index: number, kind: PaneKind, panel?: string): PaneLayout {
  const parent = resolvePaneNode(l, container); if (parent.type !== "split") throw new Error(`Target ${container} is not a container`)
  checkIndex(index, parent.children.length); const added = newPane(l, kind, panel)
  return finish(l, editSplit(l.root, parent.id, (n) => [...n.children.slice(0, index), weighted(added), ...n.children.slice(index)]), isSelectablePane(added) ? added.id : l.active)
}
export function wrapPane(l: PaneLayout, target: string, direction: LayoutDirection, kind: PaneKind, before = true, panel?: string): PaneLayout {
  const sel = resolvePaneNode(l, target), added = newPane(l, kind, panel)
  return finish(l, mapNode(l.root, sel.id, () => ({ type: "split", id: nextId(l.root, "group"), direction, children: before ? [weighted(added), weighted(sel)] : [weighted(sel), weighted(added)] })), isSelectablePane(added) ? added.id : l.active)
}
export function splitPane(l: PaneLayout, axis: PaneAxis, kind: PaneKind = "status", before = false, panel?: string): PaneLayout {
  const dir = axis === "vertical" ? "row" : "column", parent = parentOf(l.root, l.active); if (parent?.direction !== dir) return wrapPane(l, l.active, dir, kind, before, panel)
  const i = parent.children.findIndex((c) => c.node.id === l.active), added = newPane(l, kind, panel), sel = parent.children[i]!, val = sel.size.mode === "weight" ? sel.size.value / 2 : .5
  return finish(l, editSplit(l.root, parent.id, (n) => [...n.children.slice(0, i), ...(before ? [weighted(added, val), weighted(sel.node, val)] : [weighted(sel.node, val), weighted(added, val)]), ...n.children.slice(i + 1)]), isSelectablePane(added) ? added.id : l.active)
}
export function setPaneKind(l: PaneLayout, kind: PaneKind, panel?: string): PaneLayout {
  const active = paneLeaves(l.root).find((p) => p.id === l.active), job = paneJob(kind, panel); if (!active || (active.kind === kind && active.panel === job.panel)) return l
  const singleton = kind === "conversation" || kind === "composer"; if (!singleton && (active.kind === "conversation" || active.kind === "composer")) throw new Error(`Move ${active.kind} to another pane before assigning this pane`)
  const existing = singleton ? paneLeaves(l.root).find((p) => p.kind === kind) : undefined
  const root = existing ? mapNode(l.root, existing.id, (n) => n.type === "pane" ? { type: "pane", id: n.id, ...paneJob(active.kind, active.panel) } : n) : l.root
  return finish(l, mapNode(root, active.id, (n) => n.type === "pane" ? { type: "pane", id: n.id, ...job } : n))
}
export const closePane = (l: PaneLayout, target = l.active): PaneLayout => { const sel = resolvePaneNode(l, target); if (paneLeaves(sel).some((p) => p.kind === "conversation" || p.kind === "composer")) throw new Error("Cannot close the conversation or composer pane; choose an auxiliary pane or container"); return finish(l, detach(l.root, sel.id)!) }
export function movePane(l: PaneLayout, target: string, container: string, index: number): PaneLayout {
  const sel = resolvePaneNode(l, target), parent = resolvePaneNode(l, container)
  if (parent.type !== "split") throw new Error(`Target ${container} is not a container`)
  if (paneNodes(sel).some((n) => n.id === parent.id)) throw new Error("Cannot move a node into itself or its descendant")
  const orig = parentOf(l.root, sel.id); if (!orig) throw new Error("Cannot move the root into another container")
  const slot = orig.children.find((c) => c.node.id === sel.id)!, without = detach(l.root, sel.id)!, rem = paneNodes(without).find((n) => n.id === parent.id) as PaneSplit
  checkIndex(index, rem.children.length); const moved = parent.direction === "row" && slot.size.mode === "content" ? weighted(slot.node) : slot
  return finish(l, editSplit(without, parent.id, (n) => [...n.children.slice(0, index), moved, ...n.children.slice(index)]))
}
export function bubblePane(l: PaneLayout, target: string, dir: "previous" | "next"): PaneLayout {
  const sel = resolvePaneNode(l, target), parent = parentOf(l.root, sel.id); if (!parent) return l
  const i = parent.children.findIndex((c) => c.node.id === sel.id), j = i + (dir === "previous" ? -1 : 1); if (j < 0 || j >= parent.children.length) return l
  const ch = [...parent.children]; [ch[i], ch[j]] = [ch[j]!, ch[i]!]; return { ...l, root: editSplit(l.root, parent.id, () => ch) }
}
export function resizePane(l: PaneLayout, delta: number): PaneLayout {
  if (!Number.isFinite(delta)) throw new Error("Resize must be a finite number")
  const parent = parentOf(l.root, l.active); if (!parent) throw new Error("Split the workspace before resizing a pane")
  const i = parent.children.findIndex((c) => c.node.id === l.active), sib = i === parent.children.length - 1 ? i - 1 : i + 1
  const vals = parent.children.map((c) => c.size.mode === "weight" ? c.size.value : 1), total = vals.reduce((a, b) => a + b, 0), pair = vals[i]! + vals[sib]!, chosen = Math.max(pair * .1, Math.min(pair * .9, vals[i]! + delta * total))
  return finish(l, editSplit(l.root, parent.id, (n) => n.children.map((c, k) => weighted(c.node, k === i ? chosen : k === sib ? pair - chosen : vals[k]!))))
}
export function setPaneSize(l: PaneLayout, target: string, size: PaneSize): PaneLayout {
  const sel = resolvePaneNode(l, target), parent = parentOf(l.root, sel.id); if (!parent) throw new Error("The root has no parent weight")
  if (size.mode === "content" && parent.direction !== "column") throw new Error("Content sizing is available only in a column")
  if (size.mode === "weight" && (!Number.isFinite(size.value) || size.value <= 0)) throw new Error("Weight must be a positive finite number")
  const ch = parent.children.map((c) => c.node.id === sel.id ? { ...c, size } : c)
  if (!Number.isFinite(ch.reduce((s, c) => s + (c.size.mode === "weight" ? c.size.value : 0), 0))) throw new Error("Total container weight must be finite")
  return finish(l, editSplit(l.root, parent.id, () => ch))
}
export const openLayoutPane = (l: PaneLayout) => { const e = paneLeaves(l.root).find((p) => p.kind === "layout"); return e ? { ...l, active: e.id } : wrapPane(l, "root", "row", "layout") }
export function setContainerBoundary(l: PaneLayout, container: string, index: number, ratio: number, secondIndex = index + 1): PaneLayout {
  if (!Number.isFinite(ratio)) throw new Error("Boundary ratio must be finite")
  const p = resolvePaneNode(l, container); if (p.type !== "split" || index < 0 || secondIndex <= index || secondIndex >= p.children.length || !Number.isInteger(index) || !Number.isInteger(secondIndex)) throw new Error("Unknown container boundary")
  const a = p.children[index]!, b = p.children[secondIndex]!, tot = (a.size.mode === "weight" ? a.size.value : 1) + (b.size.mode === "weight" ? b.size.value : 1), f = Math.max(.1, Math.min(.9, ratio))
  return { ...l, root: editSplit(l.root, p.id, (n) => n.children.map((c, i) => i === index ? weighted(c.node, tot * f) : i === secondIndex ? weighted(c.node, tot * (1 - f)) : c)) }
}
export function layoutRects(root: PaneNode, rect: Rect, minimum: (node: PaneNode, dir: LayoutDirection) => number = () => 0): Map<string, Rect> {
  const result = new Map<string, Rect>()
  const visit = (node: PaneNode, b: Rect): void => {
    result.set(node.id, b); if (node.type === "pane") return
    const row = node.direction === "row", len = row ? b.right - b.left : b.bottom - b.top, mins = node.children.map((c) => Math.max(0, minimum(c.node, node.direction)))
    const desired = node.children.map((c, i) => c.size.mode === "content" ? mins[i]! : 0), free = Math.max(0, len - desired.reduce((a, x) => a + x, 0)), total = node.children.reduce((s, c) => s + (c.size.mode === "weight" ? c.size.value : 0), 0)
    node.children.forEach((c, i) => { if (c.size.mode === "weight") desired[i] = total ? free * (c.size.value / total) : 0 })
    for (let i = 0; i < desired.length; i++) { let def = Math.max(0, mins[i]! - desired[i]!); for (const j of desired.map((_, k) => k).filter((k) => k !== i).sort((a, x) => (desired[x]! - mins[x]!) - (desired[a]! - mins[a]!))) { if (def <= 0) break; const take = Math.min(def, Math.max(0, desired[j]! - mins[j]!)); desired[j]! -= take; desired[i]! += take; def -= take } }
    const sum = desired.reduce((a, x) => a + x, 0); if (sum > len) desired.forEach((v, i) => desired[i] = v * len / sum)
    let off = row ? b.left : b.top, cum = 0; const start = off, end = row ? b.right : b.bottom
    node.children.forEach((c, i) => { cum += desired[i]!; const cut = i === node.children.length - 1 && (total > 0 || sum >= len) ? end : Math.max(off, Math.min(end, Math.round(start + cum))); visit(c.node, row ? { ...b, left: off, right: cut } : { ...b, top: off, bottom: cut }); off = cut })
  }
  visit(root, rect); return result
}
export const paneRects = (root: PaneNode, rect: Rect = { left: 0, top: 0, right: 1000, bottom: 1000 }) => { const min = (n: PaneNode, d: LayoutDirection): number => n.type === "pane" ? (d === "row" ? paneDefinitions[n.kind].minColumns : n.kind === "activity" ? 0 : paneDefinitions[n.kind].minRows) : n.direction === d ? n.children.reduce((s, c) => s + min(c.node, d), 0) : Math.max(...n.children.map((c) => min(c.node, d))); return layoutRects(root, rect, min) }
const orderedPanes = (l: PaneLayout, measured?: ReadonlyMap<string, Rect>) => { const b = measured ?? paneRects(l.root); return selectablePanes(l.root).flatMap((p) => { const r = b.get(p.id); return r && r.right > r.left && r.bottom > r.top ? [{ id: p.id, rect: r }] : [] }).sort((a, x) => a.rect.top - x.rect.top || a.rect.left - x.rect.left || a.id.localeCompare(x.id, undefined, { numeric: true })) }
export const rotatePaneFocus = (l: PaneLayout, dir: 1 | -1 = 1, measured?: ReadonlyMap<string, Rect>): PaneLayout => { const ps = orderedPanes(l, measured); if (!ps.length) return l; const i = ps.findIndex((p) => p.id === l.active), n = ps[i < 0 ? (dir === 1 ? 0 : ps.length - 1) : (i + dir + ps.length) % ps.length]!; return n.id === l.active ? l : { ...l, active: n.id } }
export function movePaneFocus(l: PaneLayout, dir: PaneDirection, measured?: ReadonlyMap<string, Rect>): PaneLayout {
  if (dir === "left" || dir === "right") return rotatePaneFocus(l, dir === "left" ? -1 : 1, measured)
  const ps = orderedPanes(l, measured), cur = ps.find((p) => p.id === l.active)?.rect; if (!cur) return l
  const cy = (cur.top + cur.bottom) / 2, cx = (cur.left + cur.right) / 2, score = (r: Rect) => [Math.min(cur.right, r.right) > Math.max(cur.left, r.left) ? 0 : 1, Math.max(0, dir === "up" ? cur.top - r.bottom : r.top - cur.bottom), Math.abs((r.left + r.right) / 2 - cx), Math.abs((r.top + r.bottom) / 2 - cy)]
  const hit = ps.filter((p) => p.id !== l.active && (dir === "up" ? p.rect.bottom <= cur.top : p.rect.top >= cur.bottom)).sort((a, b) => { const x = score(a.rect), y = score(b.rect); for (let i = 0; i < 4; i++) if (x[i] !== y[i]) return x[i]! - y[i]!; return a.id.localeCompare(b.id, undefined, { numeric: true }) })[0]
  return hit ? { ...l, active: hit.id } : l
}
export function parsePaneLayout(value: unknown): PaneLayout | undefined {
  if (typeof value !== "object" || value === null || Array.isArray(value)) return undefined
  const r = value as Record<string, unknown>; if (r.version !== 4 || typeof r.active !== "string") return undefined
  const ids = new Set<string>(); let leaves = 0, groups = 0, conv = 0, comp = 0
  const valid = (n: unknown, d: number): n is PaneNode => {
    if (d > 31 || typeof n !== "object" || n === null || Array.isArray(n)) return false
    const row = n as Record<string, unknown>; if (typeof row.id !== "string" || ids.has(row.id) || !Number.isSafeInteger(Number(row.id.split("-")[1]))) return false; ids.add(row.id)
    if (row.type === "pane") {
      if (!/^pane-[1-9]\d*$/.test(row.id) || !paneKinds.includes(row.kind as PaneKind) || ++leaves > maxPanes) return false
      if (row.kind === "extension" ? typeof row.panel !== "string" || !extensionPanelKey.test(row.panel) : row.panel !== undefined) return false
      if ((row.instance !== undefined && (row.kind !== "extension" || typeof row.instance !== "string" || !row.instance.trim())) || (row.title !== undefined && (row.kind !== "extension" || typeof row.title !== "string")) || (row.pinned !== undefined && (row.kind !== "extension" || typeof row.pinned !== "boolean"))) return false
      if (row.kind === "conversation") conv++; if (row.kind === "composer") comp++; return true
    }
    if (row.type !== "split" || !/^group-[1-9]\d*$/.test(row.id) || (row.direction !== "row" && row.direction !== "column") || ++groups > 31 || !Array.isArray(row.children) || row.children.length < 2 || row.children.length > maxPanes) return false
    return row.children.every((it: unknown) => { const c = it as Record<string, unknown> | null, sz = c?.size as Record<string, unknown> | undefined; return !!c && typeof c === "object" && !Array.isArray(c) && !!sz && typeof sz === "object" && !Array.isArray(sz) && (sz.mode === "content" ? row.direction === "column" : sz.mode === "weight" && typeof sz.value === "number" && Number.isFinite(sz.value) && sz.value > 0) && valid(c.node, d + 1) }) && Number.isFinite(row.children.reduce((s: number, it: unknown) => { const sz = (it as PaneChild).size; return s + (sz?.mode === "weight" ? sz.value : 0) }, 0))
  }
  return valid(r.root, 0) && conv === 1 && comp === 1 && paneLeaves(r.root).some((p) => p.id === r.active) ? finish({ version: 4, root: r.root, active: r.active }, r.root) : undefined
}
const findExtPane = (l: PaneLayout, panel: string, instance?: string) => { const c = paneLeaves(l.root).filter((p) => p.kind === "extension" && p.panel === panel); return !c.length ? undefined : instance !== undefined ? c.find((p) => p.instance === instance) : (c.find((p) => p.instance === undefined) ?? c[0]) }
export function openExtensionPane(l: PaneLayout, o: { readonly panel: string; readonly instance?: string; readonly title?: string; readonly slot?: "left" | "right" | "top" | "bottom" | "main"; readonly weight?: number; readonly params?: unknown; readonly focus?: boolean }): { layout: PaneLayout; id: string } {
  const existing = findExtPane(l, o.panel, o.instance), patch = { ...(o.title !== undefined ? { title: o.title } : {}), ...(o.params !== undefined ? { params: o.params } : {}) }
  if (existing) return { layout: finish(l, mapNode(l.root, existing.id, (n) => n.type === "pane" ? { ...n, ...patch } : n), o.focus === false ? l.active : existing.id), id: existing.id }
  const slot = o.slot ?? "right", beforeIds = new Set(paneLeaves(l.root).map((p) => p.id))
  let next = wrapPane(l, slot === "main" ? (paneLeaves(l.root).find((p) => p.kind === "conversation")?.id ?? "root") : "root", slot === "top" || slot === "bottom" ? "column" : "row", "extension", slot === "left" || slot === "top", o.panel)
  const added = paneLeaves(next.root).find((p) => !beforeIds.has(p.id)); if (!added) throw new Error("Cannot add pane: workspace pane limit reached")
  if (o.weight !== undefined && Number.isFinite(o.weight) && o.weight > 0) next = setPaneSize(next, added.id, { mode: "weight", value: o.weight })
  return { layout: finish(next, mapNode(next.root, added.id, (n) => n.type === "pane" ? { ...n, ...(o.instance !== undefined ? { instance: o.instance } : {}), ...patch } : n), o.focus === false ? l.active : added.id), id: added.id }
}
export function pinExtensionPane(l: PaneLayout, o: { readonly panel: string; readonly instance?: string; readonly pinned?: boolean }): PaneLayout {
  const pinned = o.pinned ?? true, target = (o.instance !== undefined ? findExtPane(l, o.panel, o.instance) : undefined) ?? paneLeaves(l.root).find((p) => p.kind === "extension" && p.panel === o.panel && !p.pinned) ?? paneLeaves(l.root).find((p) => p.kind === "extension" && p.panel === o.panel)
  return !target ? l : finish(l, mapNode(l.root, target.id, (n) => { if (n.type !== "pane") return n; const { instance: _i, pinned: _p, ...rest } = n; if (!pinned) return { ...rest, pinned: false }; const inst = o.instance ?? n.instance; return { ...rest, pinned: true, ...(inst !== undefined ? { instance: inst } : {}) } }))
}
export const closeExtensionPane = (l: PaneLayout, o: { readonly panel: string; readonly instance?: string }) => paneLeaves(l.root).filter((p) => p.kind === "extension" && p.panel === o.panel && (o.instance === undefined || p.instance === o.instance)).reduce((acc, leaf) => closePane(acc, leaf.id), l)
export const focusExtensionPane = (l: PaneLayout, o: { readonly panel: string; readonly instance?: string }) => { const t = findExtPane(l, o.panel, o.instance); return t ? { ...l, active: t.id } : l }
interface PaneFocus {
  readonly paneLayout: PaneLayout
  readonly secretEntry?: object
  readonly picker?: object
  readonly activeView?: Pick<ActiveView, "kind" | "form">
  readonly extensionOverlay?: string
}

export const focusedPane = (s: Pick<PaneFocus, "paneLayout">) => paneLeaves(s.paneLayout.root).find((p) => p.id === s.paneLayout.active && isSelectablePane(p))
export const keyboardOwner = (s: PaneFocus, commandsOpen: boolean) => s.secretEntry ? "secret" : s.picker ? "picker" : s.activeView ? (s.activeView.kind === "providers" && s.activeView.form ? "providerForm" : s.activeView.kind) : s.extensionOverlay ?? (commandsOpen ? "commands" : focusedPane(s)?.id)

export interface LayoutTreeRow { id: string; node: PaneNode; depth: number; parent?: PaneSplit; index: number; size?: PaneSize }
export function layoutTreeRows(root: PaneNode): LayoutTreeRow[] { const rows: LayoutTreeRow[] = [], visit = (n: PaneNode, depth: number, index: number, parent?: PaneSplit, size?: PaneSize) => { rows.push({ id: n.id, node: n, depth, index, parent, size }); if (n.type === "split") n.children.forEach((c, at) => visit(c.node, depth + 1, at, n, c.size)) }; visit(root, 0, 0); return rows }
type KindAction = "before" | "after" | "child" | "assign" | "row" | "column" | "insert"
export type LayoutEditorStage = { type: "tree" | "actions" | "destination" } | { type: "remove"; target?: string; direct?: boolean } | { type: "wrap"; target: string } | { type: "insert-position"; destination: string } | { type: "kind"; action: KindAction; target?: string; direct?: boolean; before?: boolean; destination?: string; position?: number } | { type: "position"; destination: string } | { type: "weight"; value: string; replace: boolean }
export interface LayoutEditorState { selected: string; marked?: string; stage: LayoutEditorStage; index: number; error?: string }
export interface LayoutEditorOutcome { state: LayoutEditorState; layout?: PaneLayout }
export const createLayoutEditor = (selected: string): LayoutEditorState => ({ selected, stage: { type: "tree" }, index: 0 })
const protectedNode = (n: PaneNode) => paneLeaves(n).some((p) => p.kind === "conversation" || p.kind === "composer")
export const paneSizeText = (s?: PaneSize) => !s ? "root" : s.mode === "content" ? "content" : `weight ${Number(s.value.toPrecision(6))}`
export function reconcileLayoutEditor(l: PaneLayout, st: LayoutEditorState): LayoutEditorState {
  const nodes = paneNodes(l.root), has = (id: string) => nodes.some((n) => n.id === id), hasSplit = (id?: string) => nodes.some((n) => n.id === id && n.type === "split")
  if (st.marked && !has(st.marked)) st = { ...st, marked: undefined }
  if (!has(st.selected)) return { ...createLayoutEditor(l.root.id), marked: st.marked }
  const g = st.stage
  if ("target" in g && g.target && !has(g.target)) return { ...st, stage: { type: "tree" }, index: 0, error: "The target no longer exists" }
  if ((g.type === "insert-position" || (g.type === "kind" && g.destination)) && !hasSplit(g.destination)) return { ...st, stage: { type: "tree" }, index: 0, error: "The insertion container no longer exists" }
  return g.type === "position" && !hasSplit(g.destination) ? { ...st, stage: { type: "tree" }, index: 0 } : st
}
export function layoutEditorRows(l: PaneLayout, st: LayoutEditorState): { id: string; label: string; detail: string; depth?: number }[] {
  const tree = layoutTreeRows(l.root), sel = tree.find((r) => r.id === (("target" in st.stage ? st.stage.target : undefined) ?? st.selected)) ?? tree[0]!, { node, parent } = sel, g = st.stage
  if (g.type === "tree" || g.type === "wrap") return tree.map((r) => ({ id: r.id, depth: r.depth, label: `${r.node.type === "split" ? "▾" : "·"} ${r.id} ${r.node.type === "split" ? r.node.direction : r.node.kind}`, detail: `${paneSizeText(r.size)} · ${r.node.type === "split" ? `${r.node.children.length} children` : paneDefinitions[r.node.kind].selectable ? "selectable" : "passive"}` }))
  if (g.type === "actions") return [...(node.type === "split" ? [{ id: "child", label: "Add child", detail: "Append a pane to this container" }] : []), ...(parent ? [{ id: "before", label: "Insert before", detail: "Add a pane before this node" }, { id: "after", label: "Insert after", detail: "Add a pane after this node" }, { id: "weight", label: "Change weight", detail: `${paneSizeText(sel.size)}${parent.direction === "column" ? " · or content" : ""}` }, { id: "move", label: "Move", detail: "Choose a container and insertion position" }, { id: "bubble-previous", label: "Bubble previous", detail: parent.direction === "row" ? "Swap with the sibling to the left" : "Swap with the sibling above" }, { id: "bubble-next", label: "Bubble next", detail: parent.direction === "row" ? "Swap with the sibling to the right" : "Swap with the sibling below" }] : []), ...(node.type === "pane" && !protectedNode(node) ? [{ id: "assign", label: "Change job", detail: "Assign another auxiliary pane kind" }] : []), { id: "row", label: "Wrap in row", detail: "Add a pane to the left of this subtree" }, { id: "column", label: "Wrap in column", detail: "Add a pane above this subtree" }, { id: "remove", label: "Remove", detail: protectedNode(node) ? "Protected: contains the conversation or editor" : `Remove ${paneLeaves(node).length} pane(s) from the layout` }]
  if (g.type === "kind") return paneKinds.filter((k) => k !== "conversation" && k !== "composer" && k !== "extension").map((k) => ({ id: k, label: k, detail: paneDefinitions[k].title }))
  if (g.type === "destination") { const desc = new Set(paneNodes(node).map((i) => i.id)); return tree.filter((r) => r.node.type === "split" && !desc.has(r.id)).map((r) => ({ id: r.id, label: `${r.id} ${r.node.type === "split" ? r.node.direction : ""}`, detail: "Move into this container" })) }
  if (g.type === "position" || g.type === "insert-position") { const d = resolvePaneNode(l, g.destination); if (d.type !== "split") return []; const ch = d.children.filter((c) => g.type === "insert-position" || c.node.id !== node.id); return [...ch.map((c, i) => ({ id: String(i), label: `Before ${c.node.id}`, detail: c.node.type === "split" ? c.node.direction : c.node.kind })), { id: String(ch.length), label: "At end", detail: `Position ${ch.length}` }] }
  return g.type === "remove" ? [{ id: "cancel", label: "Cancel", detail: "Keep this node" }, { id: "remove", label: "Remove node", detail: `${node.id} and its ${paneLeaves(node).length} pane(s)` }] : []
}
export const layoutEditorHeading = ({ selected, stage: t }: LayoutEditorState) => t.type === "tree" ? "Layout tree" : t.type === "wrap" ? `Wrap ${t.target}` : t.type === "insert-position" ? `Insert in ${t.destination}` : t.type === "actions" ? `Edit ${selected}` : t.type === "kind" ? "Choose pane job" : t.type === "destination" ? "Move into container" : t.type === "position" ? `Position in ${t.destination}` : t.type === "remove" ? `Remove ${t.target ?? selected}?` : `Weight for ${selected}`
export const layoutEditorPreview = ({ selected, stage: t }: LayoutEditorState) => t.type === "wrap" ? `Wrap ${t.target} · r row / c column` : t.type === "kind" && t.direct ? (t.action === "before" ? `Insert here · before ${t.target ?? selected}` : t.action === "insert" ? `Insert here · ${t.destination} position ${t.position}` : (t.action === "row" || t.action === "column") ? `Wrap ${t.target ?? selected} in ${t.action} · new pane ${t.before ? "before" : "after"}` : undefined) : undefined
export const layoutEditorHint = ({ stage: t }: LayoutEditorState) => t.type === "tree" ? "↑↓ move · Shift+↑↓ bubble · Shift+Enter/Space mark · i insert · w wrap · Del/Backspace remove · Enter actions" : t.type === "wrap" ? "r row · c column · Esc cancel" : t.type === "kind" ? `↑↓ choose pane · Enter adds${t.direct && (t.action === "row" || t.action === "column") ? " · Tab before/after" : ""} · Esc cancel` : t.type === "insert-position" ? "↑↓ choose position · Enter continues · Esc cancel" : t.type === "weight" ? "Number or content · Enter saves · Esc back" : "↑↓ select · Enter choose · Esc back"
function removeTarget(l: PaneLayout, st: LayoutEditorState, target: string): LayoutEditorOutcome {
  const row = layoutTreeRows(l.root).find((r) => r.id === target)!; if (protectedNode(row.node)) throw new Error("Cannot remove the conversation or message editor")
  const next = closePane(l, target), surv = new Set(paneNodes(next.root).map((n) => n.id)), cands = [row.parent?.children[row.index + 1]?.node, row.parent?.children[row.index - 1]?.node].flatMap((n) => n ? paneNodes(n).map((i) => i.id) : []).concat(row.parent?.id ?? next.root.id, st.selected, next.root.id)
  return { layout: next, state: reconcileLayoutEditor(next, { ...createLayoutEditor(cands.find((id) => surv.has(id))!), marked: st.marked }) }
}
export function layoutEditorChoose(l: PaneLayout, orig: LayoutEditorState, id: string): LayoutEditorOutcome {
  const st = reconcileLayoutEditor(l, orig), target = "target" in st.stage ? st.stage.target ?? st.selected : st.selected, sel = layoutTreeRows(l.root).find((r) => r.id === target)!
  const go = (stage: LayoutEditorStage): LayoutEditorOutcome => ({ state: { ...st, stage, index: 0, error: undefined } }), done = (n: PaneLayout, sid = st.selected): LayoutEditorOutcome => ({ layout: n, state: reconcileLayoutEditor(n, { ...createLayoutEditor(sid), marked: st.marked }) }), added = (n: PaneLayout) => done(n, paneLeaves(n.root).find((p) => !paneLeaves(l.root).some((o) => o.id === p.id))!.id)
  try {
    if (!layoutEditorRows(l, st).some((r) => r.id === id)) return { state: st }; const g = st.stage
    if (g.type === "tree") return { state: { ...st, selected: id, error: undefined } }
    if (g.type === "actions") return id === "weight" ? go({ type: "weight", value: sel.size?.mode === "weight" ? String(sel.size.value) : "content", replace: true }) : id === "move" ? go({ type: "destination" }) : id === "bubble-previous" || id === "bubble-next" ? done(bubblePane(l, st.selected, id === "bubble-previous" ? "previous" : "next")) : id === "remove" ? (() => { if (protectedNode(sel.node)) throw new Error("Cannot remove the conversation or message editor"); return go({ type: "remove" }) })() : go({ type: "kind", action: id as KindAction })
    if (g.type === "kind") { const k = id as PaneKind, fin = g.direct ? added : done; if (g.action === "child") return done(insertPane(l, st.selected, sel.node.type === "split" ? sel.node.children.length : 0, k)); if (g.action === "before" || g.action === "after") { if (!sel.parent) throw new Error("The root has no sibling position"); return fin(insertPane(l, sel.parent.id, sel.index + (g.action === "after" ? 1 : 0), k)) }; if (g.action === "insert") return added(insertPane(l, g.destination!, g.position!, k)); return g.action === "assign" ? done(setPaneKind({ ...l, active: st.selected }, k)) : fin(wrapPane(l, target, g.action, k, g.before ?? true)) }
    if (g.type === "destination") return go({ type: "position", destination: id })
    if (g.type === "insert-position") return go({ type: "kind", action: "insert", direct: true, destination: g.destination, position: Number(id) })
    if (g.type === "position") return done(movePane(l, st.selected, g.destination, Number(id)))
    return g.type === "remove" ? (id === "cancel" ? go({ type: "tree" }) : removeTarget(l, st, target)) : { state: st }
  } catch (e) { return { state: { ...st, error: e instanceof Error ? e.message : String(e) } } }
}
export const layoutEditorBack = (s: LayoutEditorState): LayoutEditorState => ({ ...s, marked: s.stage.type === "tree" ? undefined : s.marked, error: undefined, index: 0, stage: { type: s.stage.type === "wrap" || s.stage.type === "insert-position" || ("direct" in s.stage && s.stage.direct) || s.stage.type === "actions" || s.stage.type === "tree" ? "tree" : "actions" } })
export const layoutEditorPaste = (s: LayoutEditorState, text: string): LayoutEditorOutcome => s.stage.type !== "weight" ? { state: s } : { state: { ...s, error: undefined, stage: { ...s.stage, replace: false, value: ((s.stage.replace ? "" : s.stage.value) + text.replace(/[\x00-\x1f\x7f]/g, "")).slice(0, 64) } } }
export function layoutEditorKey(l: PaneLayout, orig: LayoutEditorState, key: KeyLike): LayoutEditorOutcome {
  const st = reconcileLayoutEditor(l, orig), g = st.stage
  if (g.type === "tree" && !key.meta && !key.option && !key.super && ((!key.ctrl && ((key.shift && (key.name === "return" || key.name === "kpenter")) || (!key.shift && (key.name === "space" || key.name === "linefeed")))) || (key.ctrl && !key.shift && key.name === "j"))) return { state: { ...st, marked: st.marked === st.selected ? undefined : st.selected, error: undefined } }
  if (key.ctrl || key.meta || key.option || key.super) return { state: st }
  if (key.shift && g.type === "tree" && (key.name === "up" || key.name === "down")) { const n = bubblePane(l, st.selected, key.name === "up" ? "previous" : "next"); return { state: { ...st, error: undefined }, ...(n !== l ? { layout: n } : {}) } }
  if (key.shift && g.type !== "weight") return { state: st }
  if (key.name === "escape") return { state: layoutEditorBack(st) }
  if (g.type === "wrap") { const a = key.name === "r" ? "row" : key.name === "c" ? "column" : undefined; return a ? { state: { ...st, stage: { type: "kind", action: a, direct: true, target: g.target, before: false }, index: 0, error: undefined } } : { state: st } }
  if (g.type === "kind" && g.direct && (g.action === "row" || g.action === "column") && key.name === "tab") return { state: { ...st, stage: { ...g, before: !g.before } } }
  if (g.type === "tree") {
    const target = st.marked ?? st.selected
    if (key.name === "w") return { state: { ...st, stage: { type: "wrap", target }, error: undefined } }
    if (key.name === "i") { const row = layoutTreeRows(l.root).find((r) => r.id === st.selected)!; return { state: { ...st, stage: row.parent ? { type: "kind", action: "before", direct: true } : { type: "insert-position", destination: row.id }, index: 0, error: undefined } } }
    if (key.name === "backspace" || key.name === "delete") { try { const node = resolvePaneNode(l, target); if (protectedNode(node)) throw new Error("Cannot remove the conversation or message editor"); return node.type === "pane" ? removeTarget(l, st, target) : { state: { ...st, stage: { type: "remove", target, direct: true }, index: 0, error: undefined } } } catch (e) { return { state: { ...st, error: e instanceof Error ? e.message : String(e) } } } }
  }
  if (g.type === "weight") {
    if (key.name === "return" || key.name === "kpenter") { try { const v = g.value.trim(), next = setPaneSize(l, st.selected, v === "content" ? { mode: "content" } : { mode: "weight", value: v ? Number(v) : NaN }); return { layout: next, state: reconcileLayoutEditor(next, { ...createLayoutEditor(st.selected), marked: st.marked }) } } catch (e) { return { state: { ...st, error: e instanceof Error ? e.message : String(e) } } } }
    if (key.name === "backspace" || key.name === "delete") return { state: { ...st, error: undefined, stage: { ...g, replace: false, value: g.replace ? "" : g.value.slice(0, -1) } } }
    return key.sequence.length === 1 && /^[\x20-\x7e]$/.test(key.sequence) ? layoutEditorPaste(st, key.sequence) : { state: st }
  }
  const rows = layoutEditorRows(l, st), index = g.type === "tree" ? rows.findIndex((r) => r.id === st.selected) : Math.min(st.index, Math.max(0, rows.length - 1))
  const pick = (at: number): LayoutEditorOutcome => g.type === "tree" ? { state: { ...st, selected: rows[at]?.id ?? st.selected, error: undefined } } : { state: { ...st, index: at, error: undefined } }
  if (key.name === "up" || key.name === "down" || key.name === "home" || key.name === "end") return pick(key.name === "home" ? 0 : key.name === "end" ? rows.length - 1 : Math.max(0, Math.min(rows.length - 1, index + (key.name === "up" ? -1 : 1))))
  if ((key.name === "left" || key.name === "right") && g.type === "tree") { const row = layoutTreeRows(l.root).find((r) => r.id === st.selected)!, t = key.name === "left" ? row.parent?.id : row.node.type === "split" ? row.node.children[0]?.node.id : undefined; return t ? { state: { ...st, selected: t, error: undefined } } : { state: st } }
  return key.name === "return" || key.name === "kpenter" ? (g.type === "tree" ? { state: { ...st, stage: { type: "actions" }, index: 0, error: undefined } } : rows[index] ? layoutEditorChoose(l, st, rows[index]!.id) : { state: st }) : { state: st }
}
