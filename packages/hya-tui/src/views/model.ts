import type { AgentModelState, BundleSummary, McpServerStatus, ModelSummary, ProviderSummary, ProjectInfo, SavedRule, SessionGrant, SkillSummary } from "../client"
import type { ExtensionInfo } from "../extensions/manager"
import { skillGroup, truncate } from "../state/store"
import type { ActiveView } from "../state/view"

export type * from "../state/view"
export const plural = (n: number, w: string) => `${n} ${w}${n === 1 ? "" : "s"}`, viewCell = (t: string, w: number) => { const c = truncate(t, w); return c + " ".repeat(Math.max(0, w - Bun.stringWidth(c))) }
export const matchesFilter = (hay: string, f: string) => { const l = hay.toLowerCase(); return f.toLowerCase().split(/\s+/).filter(Boolean).every((w) => l.includes(w)) }
export const offlineProviderId = "hya"
export const serverStateText = (s?: string) => ({ DESIRED: "not connected", CONNECTED: "connected", DISCONNECTED: "disconnected", FAILED: "failed" }[(s ?? "").replace(/^MCP_SERVER_STATE_/, "")] ?? "—")
export const localModelId = (m: ModelSummary) => m.modelId || (m.id.includes("/") ? m.id.slice(m.id.indexOf("/") + 1) : m.id)
export const shownProviders = (ps: readonly ProviderSummary[], f: string) => { const ord = [...ps.filter((r) => r.id !== offlineProviderId), ...ps.filter((r) => r.id === offlineProviderId)]; return f ? ord.filter((r) => matchesFilter(`${r.id}\n${r.kind ?? ""}\n${r.baseUrl ?? ""}\n${r.keySource ?? ""}`, f)) : ord }
export const shownModels = (ms: readonly ModelSummary[], p: string | undefined, f: string) => p ? ms.filter((m) => (m.providerId || m.id.split("/")[0] || "") === p && (!f || matchesFilter(`${m.id}\n${m.displayName ?? ""}\n${m.source ?? ""}`, f))) : []
export const shownServers = (ss: readonly McpServerStatus[], f: string) => f ? ss.filter((r) => matchesFilter(`${r.name}\n${serverStateText(r.state)}`, f)) : [...ss]
export const skillLinesGrouped = (ss: readonly SkillSummary[], f: string) => { const gs = new Map<string, SkillSummary[]>(); for (const s of (f ? ss.filter((x) => matchesFilter(`${x.name}\n${x.description ?? ""}\n${skillGroup(x)}`, f)) : ss)) { const g = skillGroup(s); gs.set(g, [...(gs.get(g) ?? []), s]) }; return [...gs].flatMap(([t, ms]) => [{ kind: "divider" as const, title: t }, ...ms.map((skill) => ({ kind: "skill" as const, skill }))]) }
export function wrapBody(content: string, w: number) { const cols = Math.max(1, w), out: string[] = []; for (const line of content.replace(/\s+$/, "").split("\n")) { if (Bun.stringWidth(line) <= cols) { out.push(line); continue }; let cur = ""; for (const part of line.split(/(\s+)/)) { if (!part) continue; if (Bun.stringWidth(cur + part) <= cols) { cur += part; continue }; if (cur.trim()) out.push(cur.trimEnd()); cur = part.trimStart(); while (Bun.stringWidth(cur) > cols) { out.push(cur.slice(0, cols)); cur = cur.slice(cols) } }; out.push(cur.trimEnd()) }; return out }
export type BundleRow = { key: string; bundle: BundleSummary; ext?: ExtensionInfo }
export const bundleRows = (bs: readonly BundleSummary[], exts: readonly ExtensionInfo[]): BundleRow[] => bs.map((b) => ({ key: `${b.scope ?? ""}:${b.id}`, bundle: b, ext: b.state === "active" ? exts.find((e) => e.id === b.id) : undefined }))
export const shownBundles = (rs: readonly BundleRow[], f: string) => f ? rs.filter((r) => matchesFilter(`${r.bundle.id}\n${r.bundle.scope ?? ""}\n${r.bundle.state ?? ""}\n${bundleContents(r.bundle)}`, f)) : [...rs]
export const agentRef = (r: AgentModelState) => r.effective?.providerId && r.effective.modelId ? `${r.effective.providerId}/${r.effective.modelId}` : "—"
export const agentLinesGrouped = (rs: readonly AgentModelState[], f: string) => { const kept = f ? rs.filter((r) => matchesFilter(`${r.agentId}\n${agentSec(r)}\n${agentRef(r)}`, f)) : rs; return ([["primary", "Primary agents"], ["child", "Child agents"], ["system", "System agents"]] as const).flatMap(([s, t]) => { const ms = kept.filter((r) => agentSec(r) === s); return ms.length ? [{ kind: "divider" as const, title: t }, ...ms.map((row) => ({ kind: "agent" as const, row }))] : [] }) }
export type RuleRow = SavedRule | SessionGrant
export const ruleRowId = (r: RuleRow) => "session" in r ? `grant:${r.id}` : r.id
export const shownRules = (v: Pick<ActiveView, "filter" | "grants">, rs: readonly SavedRule[]): RuleRow[] => { const all: RuleRow[] = [...(v.grants ?? []), ...rs]; return v.filter ? all.filter((r) => matchesFilter("session" in r ? grantLine(r) : `${ruleText(r)}\n${ruleBucket(r)}\n${ruleProj(r)}\n${r.projectPath ?? ""}`, v.filter)) : all }
export const agentSec = (r: AgentModelState) => r.hidden ? "system" : r.mode === "subagent" ? "child" : "primary"
export const bundleContents = (b: BundleSummary) => { const c = b.components ?? {}; return [c.agents?.length ? plural(c.agents.length, "agent") : "", c.skills?.length ? plural(c.skills.length, "skill") : "", c.tools?.length ? plural(c.tools.length, "tool") : "", c.mcpServers?.length ? `${c.mcpServers.length} MCP` : "", c.apis?.length ? plural(c.apis.length, "API") : "", c.hooks ? plural(c.hooks, "hook") : "", c.tui ? "TUI" : ""].filter(Boolean).join(" · ") || "—" }
export const grantLine = (g: SessionGrant) => `${g.scope?.slice(15).toLowerCase() ?? "session"} · ${g.remainingBudget === undefined ? "unlimited" : `${g.remainingBudget} left`} · ${g.toolOrEffect}${g.pattern ? `(${g.pattern})` : ""}`
export const ruleProj = (r: SavedRule, ps: readonly ProjectInfo[] = []) => r.projectPath ? (r.projectPath.split(/[\\/]/).filter(Boolean).at(-1) ?? r.projectPath) : !r.projectId || r.projectId === "global" ? "global" : (ps.find((p) => p.id === r.projectId)?.name ?? r.projectId)
export const ruleText = (r: SavedRule) => r.rule || (r.pattern ? `${r.tool || "*"}(${r.pattern})` : (r.tool || "*"))
export const ruleBucket = (r: SavedRule) => r.bucket || ({ ALLOW: "allow", ASK: "ask", DENY: "deny" }[(r.permission ?? "").replace(/^RULE_PERMISSION_/, "")] ?? "—")
