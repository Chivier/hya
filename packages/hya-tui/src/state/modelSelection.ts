import type { AgentSummary, ModelSummary, SessionInfo } from "../client"
import { isKnownEffort, modelReference } from "./store"

export const invalidEffortSuffix = (ref: string, ms: readonly ModelSummary[]) => { const h = ref.indexOf("#"); if (h < 0) return undefined; const s = ref.slice(h + 1); if (!s.trim()) return ""; const r = ms.find((m) => m.id === ref.slice(0, h)); return r && !isKnownEffort(r, s) ? s : undefined }
export const defaultModelRef = (s: { selected?: SessionInfo; pendingModel?: string; pendingAgent?: string; agents: readonly AgentSummary[]; models: readonly ModelSummary[] }) => s.selected ? modelReference(s.selected) : (() => { const a = s.pendingAgent ?? s.agents.find((x) => !x.hidden)?.name ?? "hya-main", p = s.agents.find((x) => x.name === a)?.model; return s.pendingModel ?? (p?.providerId && p.modelId ? `${p.providerId}/${p.modelId}${p.variant ? `#${p.variant}` : ""}` : undefined) ?? s.models[0]?.id ?? "" })()
