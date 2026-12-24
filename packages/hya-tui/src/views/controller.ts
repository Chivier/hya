import { isAbsolute, resolve } from "node:path"
import type { AgentModelSelection, DiscoveryOutcome, HyaClient, ModelSummary, ProviderModelPatch, ProviderProtocol, SkillListing } from "../client"
import { SecretEntry } from "../composer/secretEntry"
import { setExtensionTrust } from "../extensions/trust"
import { extensionManager } from "../extensions/manager"
import type { KeyLike } from "../keyBindings"
import { loadPreferences, preferencesPath, type TuiPreferences } from "../config/tuiConfig"
import { type AppStore, diffLines, effortRows, hasBusyDescendant, modelRows, turnActive, type PickerSpec } from "../state/store"
import type { UiHandles } from "../app/handles"
import { createDebounce } from "../app/debounce"
import { errorText } from "../state/errors"
import { defaultModelRef } from "../state/modelSelection"
import { type ViewKind, type ViewBusy, type ViewNotice, type FormField, type FormState, type DiffFile, type ActiveView, plural, offlineProviderId, localModelId, shownProviders, shownModels, shownServers, skillLinesGrouped, wrapBody, bundleRows, shownBundles, agentRef, agentLinesGrouped, ruleRowId, shownRules, agentSec } from "./model"
import { busCandidateRows, busMountLinesGrouped, busMovedOrder, busSaveProject, busSetBy, busTargetOf, isBusToolShared } from "./busView"

const isPrintable = (k: KeyLike) => !k.ctrl && !k.meta && k.sequence.length === 1 && k.sequence >= " " && k.sequence !== "\x7f"
const isEnter = (k: KeyLike) => !k.meta && (k.name === "return" || k.name === "enter" || k.name === "kpenter")
export const stepId = (ids: readonly string[], cur: string | undefined, step: number, wrap = true) => !ids.length ? cur : ids[wrap ? (ids.indexOf(cur ?? "") + step + ids.length) % ids.length : Math.max(0, Math.min(ids.length - 1, Math.max(0, ids.indexOf(cur ?? "")) + step))]
export const settleId = (ids: readonly string[], cur: string | undefined) => ids.includes(cur ?? "") || !ids.length ? cur : ids[0]
export function commonListKey<S extends { screen: "list" | "detail"; selected?: string; filter: string; filtering: boolean; busy?: ViewBusy; notice?: ViewNotice }>(v: S, k: KeyLike, ids: readonly string[], opts: { hasDetail?: boolean; filterInDetail?: boolean; page?: number } = {}): { type: "update"; view: S } | { type: "close" | "cancelBusy" | "pass" } {
  if (v.busy) return k.name === "escape" ? { type: "cancelBusy" } : { type: "pass" }
  const setSel = (selected: string | undefined): { type: "update"; view: S } => ({ type: "update", view: { ...v, selected } })
  if (v.screen === "list" || opts.filterInDetail) {
    if (k.name === "up" || k.name === "down") return setSel(stepId(ids, v.selected, k.name === "up" ? -1 : 1))
    if (opts.page && (k.name === "pageup" || k.name === "pagedown")) return setSel(stepId(ids, v.selected, k.name === "pageup" ? -opts.page : opts.page, false))
  }
  if (v.filtering) return k.name === "escape" ? { type: "update", view: { ...v, filter: "", filtering: false } } : isEnter(k) ? { type: "update", view: { ...v, filtering: false } } : k.name === "backspace" ? { type: "update", view: { ...v, filter: v.filter.slice(0, -1), filtering: true } } : isPrintable(k) ? { type: "update", view: { ...v, filter: v.filter + k.sequence, filtering: true } } : { type: "pass" }
  if (opts.page && v.screen === "list" && (k.name === "home" || k.name === "end")) return setSel(stepId(ids, v.selected, k.name === "home" ? -ids.length : ids.length, false))
  if (k.name === "escape" || (k.name === "left" && v.screen === "detail")) return v.screen === "detail" && !opts.filterInDetail ? { type: "update", view: { ...v, screen: "list", notice: undefined } } : v.filter ? { type: "update", view: { ...v, filter: "" } } : v.screen === "detail" ? { type: "update", view: { ...v, screen: "list", filter: "", notice: undefined } } : k.name === "escape" ? { type: "close" } : { type: "pass" }
  if (k.ctrl || k.meta) return { type: "pass" }
  if (k.sequence === "/" && (v.screen === "list" || opts.filterInDetail)) return { type: "update", view: { ...v, filtering: true } }
  return opts.hasDetail && v.screen === "list" && (isEnter(k) || k.name === "right") && v.selected && ids.includes(v.selected) ? { type: "update", view: { ...v, screen: "detail", notice: undefined } } : { type: "pass" }
}
function createViewRunner<S extends { busy?: ViewBusy; notice?: ViewNotice }>(get: () => S | undefined, set: (v: S | undefined) => void) {
  let abort: AbortController | undefined
  const patch = (fn: (c: S) => S) => { const c = get(); if (c) set(fn(c)) }, notify = (notice: ViewNotice | undefined) => patch((c) => ({ ...c, notice })), cancel = () => { abort?.abort(); abort = undefined }, close = () => { cancel(); set(undefined) }
  async function run<T>(label: string, call: (s: AbortSignal) => Promise<T>, clearNotice = true): Promise<{ ok: true; value: T } | { ok: false; cancelled: boolean; error?: unknown }> {
    const ac = new AbortController(); abort = ac; patch((c) => ({ ...c, busy: { label, startedAt: Date.now() }, ...(clearNotice ? { notice: undefined } : {}) }))
    try { return { ok: true, value: await call(ac.signal) } } catch (error) { return ac.signal.aborted ? { ok: false, cancelled: true } : { ok: false, cancelled: false, error } }
    finally { if (abort === ac) abort = undefined; patch((c) => ({ ...c, busy: undefined })) }
  }
  return { get, set, patch, notify, cancel, close, run }
}
const discNotice = (p: string, o?: DiscoveryOutcome): ViewNotice | undefined => !o ? undefined : o.ok ? (Number(o.modelCount ?? 0) > 0 ? { tone: "ok", text: `${p}: ${plural(Number(o.modelCount), "model")} fetched` } : { tone: "info", text: `${p}: the remote model list is empty · m adds a model by hand` }) : { tone: "error", text: `${p}: model fetch failed (${o.result || "error"})${o.errorMessage ? `: ${o.errorMessage}` : ""}` }
export const parseDiff = (raw: string, dir = ""): DiffFile[] => !raw.trim() ? [] : (() => { const b = dir.replace(/\/+$/, "").replace(/^\/+/, ""), rel = (p: string) => { const t = p.replace(/\/+$/, "").replace(/^\/+/, ""); return b && t.startsWith(`${b}/`) ? t.slice(b.length + 1) : p }; return raw.split(/(?=^diff --git )/m).map((s) => s.replace(/^\n+/, "")).filter(Boolean).map((s) => { const a = /^\+\+\+ (?:b\/)?(.+)$/m.exec(s), r = /^--- (?:a\/)?(.+)$/m.exec(s), h = /^diff --git a\/(.+?) b\/(.+)$/m.exec(s), path = a && a[1] !== "/dev/null" ? rel(a[1]!.trim()) : r && r[1] !== "/dev/null" ? rel(r[1]!.trim()) : h ? rel((h[2] === "/dev/null" ? h[1] : h[2])!.trim()) : "unknown", lines = diffLines(s); return { path, additions: lines.filter((l) => l.tone === "add").length, deletions: lines.filter((l) => l.tone === "remove").length, lines } }) })()
const limitFields = (m?: ModelSummary): FormField[] => ([{ id: "displayName", label: "Display name", kind: "text", value: m?.displayName && m.displayName !== localModelId(m) ? m.displayName : "", optional: true, placeholder: "optional" }, { id: "contextLimit", label: "Context limit", kind: "number", value: m?.contextLimit && m.contextLimit !== "0" ? m.contextLimit : "", optional: true, placeholder: "tokens · optional" }, { id: "outputLimit", label: "Output limit", kind: "number", value: m?.outputLimit && m.outputLimit !== "0" ? m.outputLimit : "", optional: true, placeholder: "tokens · optional" }, { id: "reasoning", label: "Reasoning", kind: "choice", value: m?.reasoning ? "on" : "default", options: [{ id: "default", label: "default", detail: "keep what the provider reports" }, { id: "on", label: "on", detail: "reasoning effort variants" }, { id: "off", label: "off", detail: "no reasoning variants" }] }] as FormField[]).map((f) => ({ ...f, initial: f.value }))
const setField = (f: FormState, v: string): FormState => ({ ...f, error: undefined, fields: f.fields.map((x, i) => i === f.step ? { ...x, value: v } : x) })
const setMask = (f: FormState, n: number): FormState => ({ ...f, error: undefined, fields: f.fields.map((x, i) => i === f.step && x.kind === "secret" ? { ...x, masked: n } : x) })

export function createViewsController({ store, client, directory, ui, refresh, openPicker, selectAgent, readSkills, fillInput, copyText, refreshExtensions, savePreferences, pickModel }: { store: AppStore; client: HyaClient; directory: string; ui: UiHandles; refresh(): Promise<void>; openPicker(s: PickerSpec): void; selectAgent(a: string): Promise<void>; readSkills(s?: AbortSignal): Promise<SkillListing>; fillInput(t: string): void; copyText(t: string): boolean; refreshExtensions(): Promise<void>; savePreferences(p: Partial<TuiPreferences>): void; pickModel(p: string, onChosen: (m: string) => void): void }) {
  const r = createViewRunner(() => store.state.activeView, (v) => store.set("activeView", v)), secret = new SecretEntry()
  let protocols: readonly ProviderProtocol[] = [], grantRead = 0
  const reloadGrants = createDebounce(() => { void loadGrants().catch((e) => r.notify({ tone: "error", text: `Grant refresh failed: ${errorText(e)}` })) }, { wait: 40, maxWait: 120 })
  const bRows = () => bundleRows(store.state.bundles, extensionManager.list())
  const viewIds = (v: ActiveView) => v.kind === "providers" ? (v.screen === "list" ? shownProviders(store.state.providers, v.filter).map((x) => x.id) : shownModels(store.state.models, v.selected, v.filter).map((x) => x.id)) : v.kind === "mcp" ? shownServers(store.state.mcpServers, v.filter).map((x) => x.name) : v.kind === "skills" ? skillLinesGrouped(store.state.skills, v.filter).flatMap((l) => l.kind === "skill" ? [l.skill.name] : []) : v.kind === "bundles" ? shownBundles(bRows(), v.filter).map((x) => x.key) : v.kind === "agents" ? agentLinesGrouped(store.state.agentModelRows, v.filter).flatMap((l) => l.kind === "agent" ? [l.row.agentId] : []) : v.kind === "rules" ? shownRules(v, store.state.savedRules).map(ruleRowId) : v.kind === "bus" ? (v.screen === "list" ? busMountLinesGrouped(store.state.busMounts, v.filter, v.busConflictsOnly).flatMap((l) => l.kind === "mount" ? [l.mount.point] : []) : busCandidateRows(store.state.busMounts.find((m) => m.point === v.selected)).map((x) => x.id)) : (v.files ?? []).map((f) => f.path)
  const settle = (v: ActiveView): ActiveView => { const ids = viewIds(v); if (v.kind === "providers" && v.screen === "detail") return { ...v, model: settleId(ids, v.model) }; if (v.kind === "bus" && v.screen === "detail") return { ...v, busCandidate: settleId(ids, v.busCandidate) }; if (v.kind === "mcp") { const sel = settleId(ids, v.selected), n = store.state.mcpServers.find((x) => x.name === sel)?.tools?.length ?? 0; return { ...v, selected: sel, toolIndex: Math.min(v.toolIndex ?? 0, Math.max(0, n - 1)) } }; return v.kind === "skills" ? (ids.includes(v.selected ?? "") ? v : { ...v, screen: "list", scroll: 0, selected: ids[0] }) : { ...v, selected: settleId(ids, v.selected) } }
  async function loadGrants() { const s = r.get()?.grantSession; if (!s) return; const id = ++grantRead, gs = await client.listSessionGrants(s); if (id === grantRead && r.get()?.grantSession === s) r.patch((c) => settle({ ...c, grants: gs })) }
  async function loadBus(sig?: AbortSignal) {
    const sid = store.state.selected?.id
    const [mountsResp, conflictsResp] = await Promise.all([
      client.listBusMounts({ ...(sid ? { session: sid } : {}) }, sig),
      client.listBusConflicts(sid, sig),
    ])
    store.set("busMounts", mountsResp.mounts ?? [])
    store.set("busConflicts", conflictsResp.conflicts ?? [])
    store.set("busDiagnostics", conflictsResp.diagnostics ?? mountsResp.diagnostics ?? [])
    store.set("busProject", mountsResp.project ?? "")
    store.set("busGeneration", mountsResp.generation || conflictsResp.generation || "")
  }
  const loadDiff = () => void r.run("Loading the diff", () => client.getVcsDiff()).then((o) => o.ok ? r.patch((c) => settle({ ...c, files: parseDiff(o.value, client.directory) })) : !o.cancelled ? r.notify({ tone: "error", text: errorText(o.error) }) : undefined)
  const reload = async (kind: ViewKind) => { try { if (kind === "providers") await refresh(); else if (kind === "mcp") store.set("mcpServers", await client.getMcpStatus()); else if (kind === "bundles") store.set("bundles", await client.listBundles()); else if (kind === "bus") await loadBus(); else if (kind === "agents") store.set("agentModelRows", await client.listAgentModels(store.state.selected?.id)); else if (kind === "rules") { store.set("savedRules", await client.listSavedRules()); await loadGrants() } else if (kind === "skills") await readSkills(); r.patch(settle) } catch (e) { r.notify({ tone: "error", text: `${kind === "bundles" ? "Reload" : "Refresh"} failed: ${errorText(e)}` }) } }
  const act = <T,>(label: string, fn: (s: AbortSignal) => Promise<T>, onOk: (val: T) => void | Promise<void>, opts: { clear?: boolean; errPfx?: string; cancelText?: string; onCancel?: () => void } = {}) => void r.run(label, fn, opts.clear).then(async (o) => { if (o.ok) await onOk(o.value); else if (o.cancelled) { opts.onCancel?.(); if (opts.cancelText) r.notify({ tone: "info", text: opts.cancelText }) } else r.notify({ tone: "error", text: `${opts.errPfx ?? ""}${errorText(o.error)}` }) })

  async function submitProviderForm(form: FormState) {
    const vals = Object.fromEntries(form.fields.map((x) => [x.id, x.value.trim()])), p = form.provider ?? ""
    const fail = (o: { ok: false; cancelled: boolean; error?: unknown }) => { if (o.cancelled) { r.notify({ tone: "info", text: "Cancelled · the server may still apply it" }); void reload("providers"); return }; const msg = errorText(o.error), step = form.kind === "addProvider" ? (/url/i.test(msg) ? 2 : /kind|protocol/i.test(msg) ? 1 : /\bid\b|name/i.test(msg) ? 0 : form.step) : form.step; r.patch((c) => ({ ...c, form: c.form && { ...c.form, step, error: msg } })) }
    const ok = (notice: ViewNotice, fn: (c: ActiveView) => ActiveView = (c) => c) => { secret.clear(); r.patch((c) => fn({ ...c, form: undefined, notice })); return reload("providers") }
    if (form.kind === "addProvider") {
      const name = vals.name ?? "", apiKey = secret.peek(), o = await r.run(`Adding ${name} · fetching its models`, (s) => client.upsertProvider(name, { kind: vals.protocol ?? "openai", baseUrl: vals.baseUrl ?? "", ...(apiKey ? { apiKey } : {}) }, s)); if (!o.ok) return fail(o)
      const d = discNotice(name, o.value.discovery), notice: ViewNotice = d ? { tone: d.tone === "error" ? "error" : "ok", text: `Added ${name} · ${d.text.replace(`${name}: `, "")}` } : { tone: "ok", text: `Added ${name}` }
      await ok(notice, (c) => settle({ ...c, screen: "detail", selected: name, model: undefined, filter: "", filtering: false }))
      if ((Number(o.value.discovery?.modelCount ?? 0) > 0 || store.state.models.some((m) => m.providerId === name)) && defaultModelRef(store.state).startsWith(`${offlineProviderId}/`)) { r.notify({ tone: notice.tone, text: `${notice.text} · the session uses ${offlineProviderId}/offline: pick a model` }); pickModel(name, (m) => r.notify({ tone: "ok", text: `Model → ${m}` })) }
      return
    }
    if (form.kind === "setKey") { const o = await r.run(`Saving the key of ${p}`, (s) => client.setProviderKey(p, secret.peek(), s)); if (!o.ok) return fail(o); const d = discNotice(p, o.value.discovery); return ok({ tone: d?.tone === "error" ? "error" : "ok", text: `Saved the key of ${p} · applies now${d ? ` · ${d.text.replace(`${p}: `, "")}` : ""}` }) }
    if (form.kind === "confirm") { const rmKey = form.action === "removeKey", m = form.model ?? "", o = await r.run<unknown>(rmKey ? `Removing the key of ${p}` : `Deleting the config entry of ${m}`, (s) => rmKey ? client.removeProviderKey(p, s) : client.removeProviderModel(p, m, s)); return o.ok ? ok({ tone: "ok", text: rmKey ? `Removed the saved key of ${p}` : `Deleted the models.toml entry of ${m}` }) : fail(o) }
    const ch = (id: string) => { const f = form.fields.find((x) => x.id === id); return f !== undefined && f.value.trim() !== (f.initial ?? "").trim() }
    if (form.kind === "editModel" && !["displayName", "contextLimit", "outputLimit", "reasoning"].some(ch)) { r.patch((c) => ({ ...c, form: undefined, notice: { tone: "info", text: `No changes to ${form.model ?? ""}` } })); return }
    const patch: ProviderModelPatch = { modelId: form.kind === "editModel" ? (form.model ?? "") : (vals.modelId ?? ""), ...(ch("displayName") ? { displayName: vals.displayName ?? "" } : {}), ...(ch("contextLimit") ? { contextLimit: Number(vals.contextLimit || 0) } : {}), ...(ch("outputLimit") ? { outputLimit: Number(vals.outputLimit || 0) } : {}), ...(ch("reasoning") && vals.reasoning !== "default" ? { reasoning: vals.reasoning === "on" } : {}) }
    const o = await r.run(`Saving ${patch.modelId}`, (s) => client.setProviderModel(p, patch, s)); return o.ok ? ok({ tone: "ok", text: `Saved ${patch.modelId} to models.toml` }, (c) => ({ ...c, model: `${p}/${patch.modelId}` })) : fail(o)
  }
  const close = () => { reloadGrants.cancel(); grantRead++; secret.clear(); r.close() }
  function open(kind: ViewKind, filter = "") {
    close()
    r.set(settle({ kind, screen: "list", filter, filtering: false, ...(kind === "mcp" ? { toolIndex: 0 } : kind === "skills" ? { scroll: 0 } : kind === "bundles" ? { projectTarget: client.directory !== "" } : kind === "bus" ? { busConflictsOnly: false } : kind === "rules" ? { grantSession: store.state.selected?.id } : kind === "diff" ? { files: [] } : kind === "agents" ? { selected: store.state.selected?.agent ?? store.state.pendingAgent } : {}) }))
    if (kind === "providers") void client.listProviderProtocols().then((p) => { protocols = p }, (e) => r.notify({ tone: "error", text: `Reading the provider protocols failed: ${errorText(e)}` }))
    if (kind === "diff") loadDiff(); else void reload(kind)
  }
  function key(k: KeyLike) {
    const v = r.get(); if (!v) return; const info = (text: string) => r.notify({ tone: "info", text })
    if (v.form) {
      if (v.busy) { if (k.name === "escape") r.cancel(); return }
      if (k.name === "escape") { secret.clear(); r.set({ ...v, form: undefined, notice: { text: "Cancelled", tone: "info" } }); return }
      if (v.form.kind === "confirm") { if (isEnter(k)) void submitProviderForm(v.form).catch((e) => r.notify({ tone: "error", text: errorText(e) })); return }
      const f = v.form.fields[v.form.step]; if (!f) return
      if (isEnter(k)) {
        const val = f.value.trim(), ctx = Number(v.form.fields.find((x) => x.id === "contextLimit")?.value.trim() || 0)
        const err = f.kind === "secret" ? (!f.optional && !f.masked ? "The key cannot be empty" : undefined) : !val && !f.optional && f.kind !== "choice" ? `${f.id === "modelId" ? "A model id" : f.label} is required` : v.form.kind === "addProvider" && f.id === "name" ? (!/^[A-Za-z0-9_-]{1,64}$/.test(val) ? "Use 1–64 letters, digits, - or _" : val === offlineProviderId ? "hya is reserved for the offline provider" : v.form.existing?.includes(val) ? `Provider ${val} already exists · Esc, then k on its row sets its key` : undefined) : f.id === "baseUrl" ? (!/^https?:\/\/[^\s/?#]+/i.test(val) ? "Enter an http:// or https:// URL" : (val.replace(/^https?:\/\//i, "").split(/[/?#]/, 1)[0] ?? "").includes("@") ? "The URL must not contain credentials; the key goes in the next step" : undefined) : f.kind === "number" && val && Number(val) > 4_294_967_295 ? `${f.label} is at most 4294967295 tokens` : f.id === "outputLimit" && val && ctx > 0 && Number(val) > ctx ? "The output limit must not exceed the context limit" : undefined
        if (err) r.set({ ...v, form: { ...v.form, error: err } }); else if (v.form.step + 1 < v.form.fields.length) r.set({ ...v, form: { ...v.form, step: v.form.step + 1, error: undefined } }); else void submitProviderForm(v.form).catch((e) => r.notify({ tone: "error", text: errorText(e) }))
        return
      }
      if (f.kind === "secret") { if (k.name === "backspace") secret.backspace(); else if (isPrintable(k)) secret.append(k.sequence); else return; r.set({ ...v, form: setMask(v.form, secret.length) }); return }
      if (f.kind === "choice") { const opts = f.options ?? [], at = Math.max(0, opts.findIndex((o) => o.id === f.value)), step = k.name === "up" || (k.name === "tab" && k.shift) ? -1 : k.name === "down" || k.name === "tab" ? 1 : 0; if (step && opts.length) r.set({ ...v, form: setField(v.form, opts[(at + step + opts.length) % opts.length]!.id) }); else if (isPrintable(k) && Number(k.sequence) >= 1 && Number(k.sequence) <= opts.length) r.set({ ...v, form: setField(v.form, opts[Number(k.sequence) - 1]!.id) }); return }
      if (k.name === "backspace") r.set({ ...v, form: setField(v.form, f.value.slice(0, -1)) })
      else if (k.ctrl && !k.meta && k.name === "u") r.set({ ...v, form: setField(v.form, "") })
      else if (isPrintable(k) && (f.kind !== "number" || /[0-9]/.test(k.sequence))) r.set({ ...v, form: setField(v.form, f.value + k.sequence) })
      return
    }
    if (v.auth) {
      if (k.name === "escape") { r.set({ ...v, auth: undefined, notice: { tone: "info", text: "Login cancelled" } }); return }
      if (isEnter(k) && v.auth.code) { const { server, code } = v.auth; act(`Completing login for ${server}`, (s) => client.completeMcpAuth(server, code, s), async () => { r.patch((c) => ({ ...c, auth: undefined })); await reload("mcp"); r.notify({ tone: "ok", text: `Logged in to ${server}` }) }, { errPfx: "Login failed: ", cancelText: "Cancelled", onCancel: () => r.patch((c) => ({ ...c, auth: undefined })) }); return }
      if (k.name === "backspace") r.set({ ...v, auth: { ...v.auth, code: v.auth.code.slice(0, -1) } }); else if (isPrintable(k)) r.set({ ...v, auth: { ...v.auth, code: v.auth.code + k.sequence } })
      return
    }
    const runBundle = (label: string, done: string, fn: (s: AbortSignal) => Promise<void>, opts: { rebind?: boolean } = {}) => { r.patch((c) => ({ ...c, popup: undefined })); act(label, async (s) => { await fn(s); const sid = store.state.selected?.id; if (opts.rebind && sid && !turnActive(store.state) && !hasBusyDescendant(store.state)) await client.refreshBundles(s, sid).catch(() => undefined); await refreshExtensions(); await reload("bundles") }, () => r.notify({ tone: "ok", text: done }), { cancelText: `${label} cancelled` }) }
    if (v.popup) {
      const p = v.popup; if (k.name === "escape") { r.set({ ...v, popup: undefined }); return }
      if (p.kind === "uninstall") { if (isEnter(k)) runBundle(`Uninstalling ${p.bundleId}`, `Uninstalled ${p.bundleId}`, (s) => client.uninstallBundle(p.bundleId, p.project, s), { rebind: true }); return }
      if (p.step === "path") { if (isEnter(k)) { const path = p.path.trim(); if (!path) r.set({ ...v, popup: { ...p, error: "Type the path of a .hyabundle package" } }); else if (!v.projectTarget) { const abs = isAbsolute(path) ? path : resolve(directory, path); runBundle("Installing", `Installed ${abs}`, (s) => client.installBundle(abs, false, s), { rebind: true }) } else r.set({ ...v, popup: { kind: "install", step: "target", path, project: false } }) } else if (k.name === "backspace") r.set({ ...v, popup: { ...p, path: p.path.slice(0, -1) } }); else if (isPrintable(k)) r.set({ ...v, popup: { ...p, path: p.path + k.sequence } }); return }
      if (isEnter(k)) { const abs = isAbsolute(p.path) ? p.path : resolve(directory, p.path); runBundle("Installing", `Installed ${abs}${p.project ? " into the project" : ""}`, (s) => client.installBundle(abs, p.project, s), { rebind: true }) }
      else if (k.sequence === "u" || k.sequence === "p") r.set({ ...v, popup: { ...p, project: k.sequence === "p" } })
      else if (["tab", "up", "down"].includes(k.name)) r.set({ ...v, popup: { ...p, project: !p.project } })
      return
    }
    if (v.confirm) {
      if (k.name === "escape") { r.set({ ...v, confirm: undefined }); return }
      if (isEnter(k)) { const id = v.confirm; r.patch((c) => ({ ...c, confirm: undefined })); act(`Deleting ${id}`, (s) => client.deleteSavedRule(id, s), async () => { r.notify({ tone: "ok", text: `Deleted rule ${id}` }); await reload("rules") }, { clear: false, errPfx: "Delete failed: ", onCancel: () => void reload("rules") }) }
      return
    }
    if (v.kind === "diff") {
      if (v.busy) { if (k.name === "escape") r.cancel(); return }; if (k.name === "escape") { close(); return }
      const sc: Record<string, () => void> = { up: () => ui.diff?.line(-1), down: () => ui.diff?.line(1), pageup: () => ui.diff?.page(-1), pagedown: () => ui.diff?.page(1), home: () => ui.diff?.top(), end: () => ui.diff?.bottom() }
      if (sc[k.name]) { sc[k.name]!(); return }
      if (!k.ctrl && !k.meta) { const ids = viewIds(v); if (k.sequence === "n" || k.sequence === "]") r.set({ ...v, selected: stepId(ids, v.selected, 1) }); else if (k.sequence === "p" || k.sequence === "[") r.set({ ...v, selected: stepId(ids, v.selected, -1) }); else if (k.sequence === "r") loadDiff() }
      return
    }
    if (!v.busy && !v.filtering && v.screen === "detail" && (v.kind === "mcp" || v.kind === "skills")) {
      const page = v.kind === "mcp" ? 10 : Math.max(1, (process.stdout.rows || 24) - 8), max = v.kind === "mcp" ? Math.max(0, (store.state.mcpServers.find((x) => x.name === v.selected)?.tools?.length ?? 0) - 1) : Math.max(0, (store.state.skills.find((x) => x.name === v.selected) ? wrapBody(store.state.skills.find((x) => x.name === v.selected)!.content ?? "", Math.max(20, store.state.columns - 4)).length : 0) - page - 1)
      const cur = (v.kind === "mcp" ? v.toolIndex : v.scroll) ?? 0, d = ({ up: -1, down: 1, pageup: -page, pagedown: page, home: -cur, end: max - cur } as Record<string, number>)[k.name]
      if (d !== undefined) { const n = Math.max(0, Math.min(max, cur + d)); r.set(v.kind === "mcp" ? { ...v, toolIndex: n } : { ...v, scroll: n }); return }
    }
    const ids = viewIds(v)
    if (v.kind === "providers" && v.screen === "detail" && !v.busy && (k.name === "up" || k.name === "down")) { r.set({ ...v, model: stepId(ids, v.model, k.name === "up" ? -1 : 1) }); return }
    if (v.kind === "bus" && v.screen === "detail" && !v.busy && !v.filtering && (k.name === "up" || k.name === "down")) { r.set({ ...v, busCandidate: stepId(ids, v.busCandidate, k.name === "up" ? -1 : 1) }); return }
    const nav = commonListKey(v, k, ids, { hasDetail: ["providers", "mcp", "skills", "bundles", "bus"].includes(v.kind), filterInDetail: v.kind === "providers", page: v.kind === "skills" ? Math.max(1, (process.stdout.rows || 24) - 8) : undefined })
    if (nav.type === "cancelBusy") { r.cancel(); return }; if (nav.type === "close") { close(); return }
    if (nav.type === "update") { const n = nav.view; r.set(v.kind === "providers" && v.screen !== n.screen ? settle({ ...n, ...(n.screen === "detail" ? { filter: "", filtering: false, model: undefined } : { model: undefined, test: undefined }) }) : v.kind === "bus" && v.screen !== n.screen ? settle({ ...n, busCandidate: undefined }) : v.kind === "mcp" && v.screen === "list" && n.screen === "detail" ? { ...n, toolIndex: 0 } : v.kind === "skills" && v.screen !== n.screen ? { ...n, scroll: 0 } : settle(n)); return }
    if (k.ctrl || k.meta || v.busy) { if (v.busy && k.sequence.length === 1) info(`Busy: ${v.busy.label} · Esc cancels`); return }
    const ch = k.sequence
    if (v.kind === "providers") {
      const p = store.state.providers.find((x) => x.id === v.selected)
      if (ch === "a") { if (!protocols.length) { info("The server has not listed its provider protocols yet · try again"); return }; const opts = protocols.map((x) => ({ id: x.kind, label: x.kind, detail: `${x.supportsOauth ? "OAuth · " : ""}${x.description ?? ""}` })), pre = (opts.find((o) => o.id === "openai") ?? opts[0])!; r.set({ ...v, notice: undefined, form: { kind: "addProvider", title: "Add provider", step: 0, existing: store.state.providers.map((x) => x.id), fields: [{ id: "name", label: "Name", kind: "text", value: "", placeholder: "letters, digits, - or _" }, { id: "protocol", label: "Protocol", kind: "choice", value: pre.id, options: opts }, { id: "baseUrl", label: "Base URL", kind: "text", value: "", placeholder: "https://api.example.com/v1" }, { id: "key", label: "API key", kind: "secret", value: "", masked: 0, optional: true, placeholder: "hidden · Enter skips" }] } }); return }
      if (!"kxrtmed".includes(ch) || ch.length !== 1) return; if (!p) { info("No provider selected · a adds one"); return }
      if (p.id === offlineProviderId && "kxrmed".includes(ch)) { info("hya is the built-in offline provider: no key, no model list to fetch or edit"); return }
      if (ch === "k") { r.set({ ...v, notice: undefined, form: { kind: "setKey", title: `API key · ${p.id}`, step: 0, provider: p.id, fields: [{ id: "key", label: "API key", kind: "secret", value: "", masked: 0, placeholder: "hidden · paste or type" }] } }); return }
      if (ch === "x") { if (p.keySource !== "saved" && p.keySource !== "oauth") info(`${p.id} has no saved key${p.keySource === "config" ? " (its key comes from models.toml)" : ""}`); else r.set({ ...v, notice: undefined, form: { kind: "confirm", title: "Confirm", step: 0, fields: [], action: "removeKey", provider: p.id, confirmText: `Remove the saved key of ${p.id}? · Enter removes · Esc cancels` } }); return }
      if (ch === "r") { act(`Fetching the models of ${p.id}`, (s) => client.refreshProvider(p.id, s), async (val) => { r.notify(discNotice(p.id, val.discovery) ?? { tone: "ok", text: `Refreshed ${p.id}` }); await reload("providers") }, { errPfx: `${p.id}: `, cancelText: "Refresh cancelled" }); return }
      if (v.screen !== "detail") { info("Enter opens the provider's models first"); return }
      if (ch === "m") { r.set({ ...v, notice: undefined, form: { kind: "addModel", title: `Add model · ${p.id}`, step: 0, provider: p.id, fields: [{ id: "modelId", label: "Model id", kind: "text", value: "", placeholder: "the id the provider serves" }, ...limitFields()] } }); return }
      const m = shownModels(store.state.models, p.id, v.filter).find((x) => x.id === v.model); if (!m) { info("No model selected · m adds one"); return }; const mid = localModelId(m)
      if (ch === "t") act(`Testing ${p.id}/${mid}`, (s) => client.testProviderModel(p.id, mid, s), (val) => r.patch((c) => ({ ...c, test: { ...val, provider: p.id, model: mid } })), { errPfx: `Test of ${p.id}/${mid} failed: `, cancelText: "Test cancelled" })
      else if (ch === "e") r.set({ ...v, notice: undefined, form: { kind: "editModel", title: `Edit model · ${p.id}/${mid}`, step: 0, provider: p.id, model: mid, fields: limitFields(m) } })
      else if (m.source !== "config" && m.source !== "override") info(`${mid} comes from the ${m.source || "remote"} list: it has no models.toml entry to delete`)
      else r.set({ ...v, notice: undefined, form: { kind: "confirm", title: "Confirm", step: 0, fields: [], action: "deleteModel", provider: p.id, model: mid, confirmText: `Delete the models.toml entry of ${mid}? · Enter deletes · Esc cancels` } })
    } else if (v.kind === "mcp") {
      if (ch === "r") { act("Refreshing", () => client.getMcpStatus(), (val) => { store.set("mcpServers", val); r.patch((c) => ({ ...settle(c), notice: { tone: "ok", text: "Refreshed" } })) }, { errPfx: "Refresh failed: " }); return }
      if (!"cxa".includes(ch) || ch.length !== 1) return; const srv = store.state.mcpServers.find((x) => x.name === v.selected); if (!srv) { info("No server selected"); return }
      if (ch === "a" && !srv.authRequired) { info(`${srv.name} does not need a login`); return }
      const meta = { c: [`Connecting ${srv.name}`, `Connected ${srv.name}`, "Connect"], x: [`Disconnecting ${srv.name}`, `Disconnected ${srv.name}`, "Disconnect"], a: [`Starting login for ${srv.name}`, "", "Login"] }[ch]!
      act<unknown>(meta[0]!, (s) => ch === "c" ? client.connectMcp(srv.name, s) : ch === "x" ? client.disconnectMcp(srv.name, s) : client.startMcpAuth(srv.name, s), async (val) => { if (ch !== "a") { await reload("mcp"); r.notify({ tone: "ok", text: meta[1]! }); return }; const url = (val as { authorizationUrl?: string }).authorizationUrl ?? ""; if (!url) r.notify({ tone: "error", text: "The server did not return an authorization URL" }); else r.patch((c) => ({ ...c, notice: copyText(url) ? undefined : { tone: "info", text: "Could not copy the URL: copy it by hand" }, auth: { server: srv.name, url, code: "" } })) }, { errPfx: `${meta[2]} failed: `, cancelText: "Cancelled" })
    } else if (v.kind === "skills") {
      if (ch === "r" && v.screen === "list") { act("Refreshing", (s) => readSkills(s).then(() => r.patch(settle)), () => r.notify({ tone: "ok", text: `Refreshed · ${plural(store.state.skills.length, "skill")}` }), { clear: false, errPfx: "Refresh failed: " }); return }
      if (!v.selected) { if (ch === "u" || ch === "y") info("No skill selected"); return }
      if (ch === "u") { close(); fillInput(`/skill:${v.selected} `); store.set("status", `/skill:${v.selected} · type the request, Enter sends`) }
      else if (ch === "y") { const sk = store.state.skills.find((x) => x.name === v.selected); if (!sk?.location || sk.location.startsWith("<")) info("Built-in skill has no file"); else r.notify(copyText(sk.location) ? { tone: "ok", text: `Copied ${sk.location}${store.state.serverLabel ? " (a path on the remote backend)" : ""}` } : { tone: "error", text: `This terminal does not accept OSC 52 copies · ${sk.location}` }) }
    } else if (v.kind === "bundles") {
      if (ch === "r") { runBundle("Refreshing", "Bundles refreshed", (s) => client.refreshBundles(s, store.state.selected?.id)); return }
      if (ch === "i") { r.set({ ...v, notice: undefined, popup: { kind: "install", step: "path", path: "" } }); return }
      if (!"xet".includes(ch) || ch.length !== 1) return; const row = bRows().find((x) => x.key === v.selected); if (!row) { info("No bundle selected"); return }; const b = row.bundle
      if (ch === "x") { if (!b.removable) info(`${b.id} ships with hya and cannot be uninstalled; e disables it`); else r.set({ ...v, notice: undefined, popup: { kind: "uninstall", key: row.key, bundleId: b.id, project: b.scope === "project" } }) }
      else if (ch === "e") { const en = b.enabled !== true; runBundle(`${en ? "Enabling" : "Disabling"} ${b.id}`, `${b.id} ${en ? "enabled" : "disabled"}`, async (s) => { await client.setBundleEnabled(b.id, en, s); if (b.components?.tui) savePreferences({ extensionEnabled: { ...(loadPreferences(preferencesPath(process.env)).preferences.extensionEnabled ?? {}), [extensionManager.enabledKey(b.id)]: en } }) }, { rebind: true }) }
      // Trust follows the loaded extension catalog by bundle ID; `b` is display-only listing metadata.
      else { const ext = extensionManager.list().find((e) => e.id === b.id); if (!ext) info(`${b.id} has no loaded TUI extension to trust`); else { const tr = !ext.jit; runBundle(`${tr ? "Trusting" : "Untrusting"} ${b.id}`, tr ? `${b.id} trusted: its TUI extension runs on the JIT (no VM memory cap)` : `${b.id} untrusted: its TUI extension runs in the VM`, () => setExtensionTrust(b.id, tr, savePreferences)) } }
    } else if (v.kind === "agents") {
      if (ch === "r") { act("Refreshing", () => client.listAgentModels(store.state.selected?.id), (val) => { store.set("agentModelRows", val); r.patch((c) => ({ ...settle(c), notice: { tone: "ok", text: "Refreshed" } })) }, { errPfx: "Refresh failed: " }); return }
      const row = store.state.agentModelRows.find((x) => x.agentId === v.selected); if (!row) { if (isEnter(k) || "mtc".includes(ch)) info("No agent selected"); return }
      const write = (label: string, call: (s: AbortSignal) => Promise<string>) => act(label, call, async (msg) => { r.notify({ tone: "ok", text: msg }); await reload("agents") }, { onCancel: () => void reload("agents") })
      const saveModel = (m?: AgentModelSelection) => row.configured ? write(`Saving ${row.agentId}'s model`, async (s) => { const sv = await client.saveAgentModelConfiguration(row.agentId, m, s), w = sv.configurationPath ? ` · saved to ${sv.configurationPath}` : ""; return m ? `${row.agentId} → ${m.providerId}/${m.modelId}${w}` : `Cleared ${row.agentId}'s configured model${w}` }) : write(m ? `Saving ${row.agentId}'s default` : `Clearing ${row.agentId}'s preference`, async (s) => { await client.setAgentModel(row.agentId, m, undefined, s); return m ? `${row.agentId} → ${m.providerId}/${m.modelId}` : `Cleared ${row.agentId}'s preference` })
      if (isEnter(k)) { const sec = agentSec(row); if (sec === "primary") void selectAgent(row.agentId).then(close, (e) => r.notify({ tone: "error", text: errorText(e) })); else info(`${row.agentId} is a ${sec === "system" ? "system agent" : "child agent"}; only primary agents run a session`) }
      else if (ch === "m") openPicker({ title: `Model · ${row.agentId}'s default`, rows: modelRows(store.state.models, agentRef(row)), hint: "Enter picks · Esc cancels", onSelect: (s) => { const [pid, mid] = s.id.split(/\/(.+)/, 2); if (pid && mid) saveModel({ providerId: pid, modelId: mid }) } })
      else if (ch === "t") openPicker({ title: `Thinking effort · ${row.agentId}'s default`, rows: effortRows(store.state.models.find((m) => m.id === agentRef(row)), row.effortSource === "AGENT_EFFORT_SOURCE_PREFERENCE" ? row.effort : undefined, row.effort || "default"), hint: "Enter picks · Esc cancels", onSelect: (s) => { const e = s.id === "default" ? "" : s.id; write(`Saving ${row.agentId}'s effort`, async (sig) => { await client.setAgentEffort(row.agentId, e, sig); return e ? `${row.agentId} effort → ${e}` : `Cleared ${row.agentId}'s effort` }) } })
      else if (ch === "c") { if (row.configured) info(`${row.agentId}'s model is pinned in ${row.configurationPath || "its configuration"}; m changes it`); else if (!row.preference?.providerId) info(`${row.agentId} has no remembered preference`); else saveModel(undefined) }
    } else if (v.kind === "bus") {
      if (ch === "r") { act("Refreshing bus mounts", (s) => loadBus(s), () => { r.patch((c) => ({ ...settle(c), notice: { tone: "ok", text: `Refreshed · ${plural(store.state.busMounts.length, "mount")}` } })) }, { errPfx: "Bus refresh failed: " }); return }
      if (v.screen === "detail" && ["u", "d", "a", "p"].includes(ch)) {
        const mount = store.state.busMounts.find((m) => m.point === v.selected), id = v.busCandidate
        if (!mount || !isBusToolShared(mount)) { info("Only a tool with several providers has an order to change"); return }
        const tool = busTargetOf(mount), project = busSaveProject(v, store.state.busProject)
        if (ch === "p") {
          if (!store.state.busProject) { info("Only a fully trusted project can have its own order"); return }
          r.set({ ...v, busSaveToProject: !project, notice: { tone: "info", text: project ? "Changes are saved for you" : `Changes are saved in ${store.state.busProject}` } }); return
        }
        // The shown order is not the user's, so a move in it cannot be saved as theirs.
        if (!project && busSetBy(mount) === "project") { info(`The project sets the order of ${tool} here${store.state.busProject ? " · p to change it there" : ""}`); return }
        if (ch !== "a" && !id) { info("No provider selected"); return }
        const order = ch === "a" ? undefined : busMovedOrder(mount, id!, ch === "u" ? -1 : 1)
        if (ch !== "a" && !order) { info(`${id} is already ${ch === "u" ? "first" : "last"}`); return }
        act(`Changing the order of ${tool}`, (s) => client.setToolPriority(tool, order, project, s), async () => {
          try { await loadBus() } catch (e) { r.notify({ tone: "error", text: `Order saved, but the refresh failed: ${errorText(e)}` }); return }
          const shown = store.state.busMounts.find((m) => m.point === mount.point)
          r.patch((c) => ({ ...settle(c), notice: { tone: "ok", text: `${shown?.activeOwner || "No provider"} serves ${tool}${ch === "a" ? (!project ? " · default order" : shown && busSetBy(shown) === "project" ? " · another root of the project sets the order" : " · no order of the project") : project ? " · saved in the project" : ""}` } }))
        }, { errPfx: "Order not changed: ", onCancel: () => void reload("bus") })
        return
      }
      if (ch === "c" && v.screen === "list") { const next = !v.busConflictsOnly; r.set(settle({ ...v, busConflictsOnly: next, notice: { tone: "info", text: next ? "Showing conflicts and tools with several providers" : "Showing all mounts" } })); return }
    } else if (v.kind === "rules") {
      if (ch === "r") { act("Refreshing", () => reload("rules"), () => r.notify({ tone: "ok", text: "Refreshed" }), { clear: false, errPfx: "Refresh failed: " }); return }
      if (ch === "d") { const row = shownRules(v, store.state.savedRules).find((x) => ruleRowId(x) === v.selected); if (!row) { info("No rule selected"); return }; if ("session" in row) act("Revoking grant", (s) => client.revokeSessionGrant(row.session, row.id, s), (val) => { grantRead++; r.patch((c) => settle({ ...c, grants: c.grants?.filter((x) => x.id !== row.id), notice: { tone: "ok", text: val.revoked ? "Revoked grant" : "Grant already inactive" } })); grantsChanged(row.session) }, { clear: false, errPfx: "Revoke failed: ", onCancel: () => grantsChanged(row.session) }); else r.set({ ...v, notice: undefined, confirm: row.id }) }
    }
  }
  function paste(text: string) {
    const v = r.get(); if (!v || v.busy) return
    if (v.form) { const f = v.form.fields[v.form.step]; if (!f || f.kind === "choice") return; if (f.kind === "secret") { secret.append(text); r.set({ ...v, form: setMask(v.form, secret.length) }); return }; let c = text.replace(/\x1b\[[0-9;]*[A-Za-z]/g, "").replace(/[\r\n\t]+/g, "").replace(/[\x00-\x1f\x7f]/g, ""); if (f.kind === "number") c = c.replace(/[^0-9]/g, ""); if (c) r.set({ ...v, form: setField(v.form, f.value + c) }) }
    else if (v.filtering) r.set(settle({ ...v, filter: v.filter + text.replace(/[\r\n]+/g, "") }))
  }
  const grantsChanged = (s?: string) => { const open = r.get()?.grantSession; if (open && (!s || s === open)) reloadGrants.schedule() }
  return { open, close, key, paste, grantsChanged, dispose: close }
}
