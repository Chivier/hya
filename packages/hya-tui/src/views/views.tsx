import { TextAttributes, type ScrollBoxRenderable } from "@opentui/core"
import { useTerminalDimensions } from "@opentui/solid"
import { createSignal, For, onCleanup, Show, type JSX } from "solid-js"
import { useSpinner } from "../components/spinner"
import { extensionManager } from "../extensions/manager"
import { keyboardOwner, wrapLineCount } from "../state/panes"
import { pageStep, type Tone, pickerWindow, relativeTime, skillGroup, truncate } from "../state/store"
import { colors, diffColors } from "../theme"
import { useApp } from "../app/context"
import { type ViewBusy, type ViewNotice, type ListDetailRow, type FormState, type ProviderTestResult, type ActiveView, plural, offlineProviderId, serverStateText, localModelId, shownProviders, shownModels, shownServers, skillLinesGrouped, wrapBody, type BundleRow, bundleRows, shownBundles, agentRef, agentLinesGrouped, ruleRowId, shownRules, viewCell, bundleContents, grantLine, ruleProj, ruleText, ruleBucket } from "./model"
import { busCandidateRows, busCandidateRowText, busConflictBanner, busDetailHeaderLines, busMountLinesGrouped, busMountRowText, busSaveProject, isBusMountConflicted, isBusToolShared } from "./busView"

export { defaultModelRef, invalidEffortSuffix } from "../state/modelSelection"
export { errorText } from "../state/errors"
export { viewKeyHelp } from "../keyHelp"
export * from "./controller"
export * from "./model"

const groupRule = (t: string, w: number) => { const h = `── ${t} `; return truncate(h + "─".repeat(Math.max(0, w - Bun.stringWidth(h))), w) }
const keySourceText = (s?: string) => ({ saved: "saved key", oauth: "oauth", config: "config key" }[s ?? ""] ?? "no key")
const authText = (a?: string) => { const n = (a ?? "").replace(/^AUTH_STATUS_/, ""); return ({ "": "—", UNSPECIFIED: "—", CREDENTIALED: "ready", UNAUTHENTICATED: "no key", AUTH_REJECTED: "key rejected", AUTH_REQUIRED: "auth required", NOT_APPLICABLE: "offline" }[n]) ?? n.toLowerCase().replace(/_/g, " ") }
const tokCount = (v?: string | number) => { const n = Number(v ?? 0); return !Number.isFinite(n) || n <= 0 ? "—" : n >= 1e6 ? `${Number((n / 1e6).toFixed(1))}M` : n >= 1e4 ? `${Math.round(n / 1e3)}k` : n >= 1e3 ? `${Number((n / 1e3).toFixed(1))}k` : String(n) }
const bundleExtText = (r: BundleRow) => r.ext ? `${r.ext.jit ? "JIT" : "VM"} ${r.ext.state}` : !r.bundle.components?.tui ? "—" : r.bundle.state === "active" ? "not loaded" : "off"
const BusyLine = (props: { busy: ViewBusy }) => { const frame = useSpinner(), [now, setNow] = createSignal(Date.now()), t = setInterval(() => setNow(Date.now()), 1000); onCleanup(() => clearInterval(t)); return <text height={1} flexShrink={0} wrapMode="none"><span style={{ fg: colors.activity }}>{frame()}</span><span style={{ fg: colors.fg }}>{` ${props.busy.label}… ${Math.max(0, Math.floor((now() - props.busy.startedAt) / 1000))}s`}</span><span style={{ fg: colors.muted }}>{" · Esc cancels"}</span></text> }
interface ShellProps { owner: string; title: string; header?: string; subHeader?: string; headerExtra?: JSX.Element; rows?: readonly ListDetailRow[]; highlighted?: string; visible?: number; empty?: string; body?: JSX.Element; rowPrefixPad?: string; aboveBusy?: JSX.Element; hideBusy?: boolean; busy?: ViewBusy; notice?: ViewNotice; filter?: string; filtering?: boolean; hint: string; overlay?: JSX.Element }
function ListDetailShell(input: { spec: () => ShellProps }) {
  const { store, ui } = useApp(), size = useTerminalDimensions(), p = () => input.spec()
  const shown = () => { const all = p().rows ?? [], at = Math.max(0, all.findIndex((r) => !r.divider && r.id === p().highlighted)), w = pickerWindow(all.length, at, p().visible ?? Math.max(3, size().height - 10)); return all.slice(w.start, w.end) }
  return (
    <>
      <box position="absolute" top={0} left={0} width="100%" height="100%" zIndex={50} border paddingX={1} flexDirection="column" borderColor={keyboardOwner(store.state, ui.command?.active() ?? false) === p().owner ? colors.focus : colors.border} titleColor={colors.heading} title={p().title} backgroundColor={colors.bg}>
        <Show when={p().header !== undefined}><text height={1} flexShrink={0} wrapMode="none" fg={colors.fg}>{p().header}</text></Show>{p().headerExtra}
        <Show when={p().subHeader !== undefined}><text height={1} flexShrink={0} wrapMode="none" fg={colors.muted}>{p().subHeader}</text></Show>
        <box flexGrow={1} flexDirection="column"><Show when={p().body} fallback={<><For each={shown()}>{(r) => r.divider ? <text height={1} wrapMode="none" fg={colors.muted}>{r.text}</text> : <text height={1} wrapMode="none"><span style={{ fg: colors.focus }}>{r.id === p().highlighted ? (p().rowPrefixPad ? "▸" : "▸ ") : (p().rowPrefixPad ? " " : "  ")}</span><Show when={p().rowPrefixPad !== undefined}><span style={{ fg: colors.fg }}>{r.badge ?? p().rowPrefixPad}</span></Show><span style={{ fg: r.id === p().highlighted ? colors.focus : r.muted ? colors.muted : colors.fg }}>{r.text}</span></text>}</For><Show when={(p().rows?.length ?? 0) === 0 && p().empty}><text height={1} wrapMode="none" fg={colors.muted}>{`${p().rowPrefixPad ? "   " : "  "}${p().empty}`}</text></Show></>}>{p().body}</Show></box>
        {p().aboveBusy}<Show when={!p().hideBusy && p().busy}>{(b) => <BusyLine busy={b()} />}</Show>
        <Show when={p().notice}>{(n) => <text width="100%" flexShrink={0} wrapMode="word" fg={n().tone === "error" ? colors.error : n().tone === "ok" ? colors.success : colors.fg}>{n().text}</text>}</Show>
        <Show when={p().filtering || p().filter}><text height={1} flexShrink={0} wrapMode="none"><span style={{ fg: colors.muted }}>Filter </span><span style={{ fg: colors.fg }}>{p().filter}</span><span style={{ fg: colors.focus }}>{p().filtering ? "▏" : ""}</span></text></Show>
        <text width="100%" flexShrink={0} wrapMode="word" fg={colors.muted}>{p().hint}</text>
      </box>
      {p().overlay}
    </>
  )
}

const diffTone = (t: Tone) => t === "add" ? diffColors.add : t === "remove" ? diffColors.remove : t === "hunk" ? diffColors.hunk : t === "error" ? colors.error : diffColors.context
const testText = (t: ProviderTestResult) => t.ok ? [`✓ ${t.provider}/${t.model} replied`, `${Number(t.latencyMs ?? 0)} ms`, t.finishReason ? `finish ${t.finishReason}` : "", (t.text ?? "").replace(/\s+/g, " ").trim() ? `"${truncate((t.text ?? "").replace(/\s+/g, " ").trim(), 40)}"` : "empty reply"].filter(Boolean).join(" · ") : `✗ ${t.provider}/${t.model} failed · ${Number(t.latencyMs ?? 0)} ms · ${[t.errorCode, t.errorMessage].filter(Boolean).join(": ") || "no reply"}`

export function ActiveViewOverlay() {
  const { store, ui } = useApp(), size = useTerminalDimensions(); let diffScroll: ScrollBoxRenderable | undefined
  ui.diff = { line: (d) => diffScroll?.scrollBy(d), page: (d) => diffScroll?.scrollBy(d * pageStep(diffScroll.viewport.height)), top: () => { if (diffScroll) diffScroll.scrollTop = 0 }, bottom: () => { if (diffScroll) diffScroll.scrollTop = diffScroll.scrollHeight } }
  onCleanup(() => { ui.diff = undefined })
  return (
    <Show when={store.state.activeView}>{(v: () => ActiveView) => {
      const cw = () => Math.max(20, size().width - 4), lw = () => Math.max(18, cw() - 2), det = () => v().screen === "detail"
      if (v().kind === "diff") {
        const fw = () => Math.min(36, Math.max(16, Math.floor(size().width * 0.28))), fs = () => v().files ?? [], cur = () => fs().find((f) => f.path === v().selected), win = () => pickerWindow(fs().length, Math.max(0, fs().findIndex((f) => f.path === v().selected)), Math.max(1, size().height - 7))
        return (
          <box position="absolute" top={0} left={0} width="100%" height="100%" zIndex={50} border flexDirection="row" borderColor={keyboardOwner(store.state, ui.command?.active() ?? false) === "diff" ? colors.focus : colors.border} titleColor={colors.heading} title={cur() ? `Diff › ${cur()!.path}` : "Diff"} backgroundColor={colors.bg}>
            <box width={fw()} flexShrink={0} flexDirection="column" border={["right"]} borderColor={colors.border} paddingX={1}><text height={1} wrapMode="none" fg={colors.heading}>{`Files (${fs().length})`}</text><For each={fs().slice(win().start, win().end)}>{(f) => { const selected = () => f.path === v().selected; const rowText = () => { const l = `${selected() ? "▸ " : "  "}${f.path}`, c = `+${f.additions} -${f.deletions}`; return truncate(`${l}${" ".repeat(Math.max(1, fw() - 2 - Bun.stringWidth(l) - Bun.stringWidth(c)))}${c}`, fw() - 2) }; return <text height={1} wrapMode="none" fg={selected() ? colors.focus : colors.fg}>{rowText()}</text> }}</For><Show when={!fs().length}><text height={1} wrapMode="none" fg={colors.muted}>{store.state.gitBranch ? "No changes" : "Not a git repository"}</text></Show></box>
            <box flexGrow={1} flexDirection="column" paddingX={1}><scrollbox ref={(el: ScrollBoxRenderable) => (diffScroll = el)} width="100%" flexGrow={1}><For each={cur()?.lines ?? []}>{(l) => <text width="100%" wrapMode="none" fg={diffTone(l.tone)}>{l.text || " "}</text>}</For></scrollbox><Show when={v().busy}>{(b) => <BusyLine busy={b()} />}</Show><text height={1} wrapMode="none" fg={v().notice?.tone === "error" ? colors.error : colors.muted}>{v().busy ? `${v().busy!.label}… · Esc cancels` : v().notice ? v().notice!.text : "↑↓ scroll · n/p file · r reload · Esc close"}</text></box>
          </box>
        )
      }
      const baseHint = (l: string, d?: string) => v().busy ? `${v().busy!.label}… · Esc cancels` : v().filtering ? "Type to filter · Enter keeps · Esc clears" : det() && d ? d : l
      const spec = (): ShellProps => {
        const cur = v(), k = cur.kind, common = { owner: k, highlighted: cur.selected, busy: cur.busy, notice: cur.notice, filter: cur.filter, filtering: cur.filtering }
        if (k === "providers") {
          const p = store.state.providers.find((x) => x.id === cur.selected), mw = Math.min(40, Math.max(10, lw() - 52)), fHint = (f: FormState) => f.kind === "confirm" ? "Enter confirms · Esc cancels" : `${f.fields[f.step]?.kind === "choice" ? `↑↓ or 1-${f.fields[f.step]?.options?.length ?? 1} choose · ` : f.fields[f.step]?.kind === "secret" ? "Type or paste key (hidden) · " : ""}${f.step + 1 >= f.fields.length ? (f.kind === "addProvider" ? "Enter adds" : "Enter saves") : "Enter next"} · Esc cancels`
          return {
            ...common, title: det() ? `Providers › ${cur.selected ?? ""}` : "Providers", highlighted: det() ? cur.model : cur.selected, visible: Math.max(3, size().height - 11), hideBusy: Boolean(cur.form),
            header: det() ? (p ? [p.id, p.kind || "offline", p.baseUrl, keySourceText(p.keySource), authText(p.auth), plural(Number(p.modelCount ?? 0), "model")].filter(Boolean).join(" · ") : cur.selected ?? "") : `${store.state.providers.filter((x) => x.id !== offlineProviderId).length} configured · changes apply at once, no restart`,
            subHeader: `  ${det() ? truncate(`${viewCell("MODEL", mw)} ${viewCell("NAME", 16)} ${viewCell("SOURCE", 8)} ${viewCell("CTX / OUT", 13)} REASONING`, lw()) : truncate(`${viewCell("PROVIDER", 16)} ${viewCell("PROTOCOL", 16)} ${viewCell("KEY", 10)} ${viewCell("STATUS", 13)} MODELS`, lw())}`,
            rows: det() ? shownModels(store.state.models, cur.selected, cur.filter).map((m) => ({ id: m.id, text: truncate(`${viewCell(localModelId(m), mw)} ${viewCell(m.displayName && m.displayName !== localModelId(m) ? m.displayName : "", 16)} ${viewCell(m.source || "—", 8)} ${viewCell(`${tokCount(m.contextLimit)} / ${tokCount(m.outputLimit)}`, 13)} ${m.reasoning ? "reasoning" : ""}`.trimEnd(), lw()) })) : shownProviders(store.state.providers, cur.filter).map((x) => ({ id: x.id, text: truncate(`${viewCell(x.id, 16)} ${viewCell(x.id === offlineProviderId && !x.kind ? "offline" : (x.kind || "—"), 16)} ${viewCell(keySourceText(x.keySource), 10)} ${viewCell(authText(x.auth), 13)} ${plural(Number(x.modelCount ?? 0), "model")}`.trimEnd(), lw()), muted: x.id === offlineProviderId && !x.kind })),
            empty: det() ? (cur.filter ? "No model matches the filter" : "No models · r fetches the list · m adds one by hand") : (cur.filter ? "No provider matches the filter" : "No providers yet · a adds one"),
            aboveBusy: <Show when={det() && cur.test}>{(t) => <text height={1} wrapMode="none" fg={t().ok ? colors.success : colors.error}>{testText(t())}</text>}</Show>,
            hint: baseHint("↑↓ move · Enter open · a add · k key · x remove key · r refresh · / filter · Esc close", "↑↓ move · t test · m add model · e edit · d delete override · k key · r refresh · / filter · Esc back"),
            overlay: <Show when={cur.form}>{(f) => { const w = Math.max(30, Math.min(76, size().width - 4)); return <box position="absolute" top={3} left={Math.max(0, Math.floor((size().width - w) / 2))} width={w} zIndex={60} border paddingX={1} flexDirection="column" borderColor={keyboardOwner(store.state, ui.command?.active() ?? false) === "providerForm" ? colors.focus : colors.border} titleColor={colors.heading} title={f().kind === "addProvider" || f().kind === "addModel" ? `${f().title} · ${f().step + 1}/${f().fields.length}` : f().title} backgroundColor={colors.panel}><Show when={f().kind !== "confirm"} fallback={<text width="100%" wrapMode="word" fg={colors.fg}>{f().confirmText ?? ""}</text>}><For each={f().fields}>{(fld, i) => { const st = () => i() < f().step ? "done" : i() === f().step ? "current" : "later", shown = () => fld.kind === "secret" ? "•".repeat(fld.masked ?? 0) : fld.kind === "choice" ? (fld.options?.find((o) => o.id === fld.value)?.label ?? fld.value) : fld.value; return <><text height={1} wrapMode="none"><span style={{ fg: st() === "current" ? colors.focus : colors.muted }}>{`${st() === "current" ? "▸" : " "} ${fld.label.padEnd(14)}`}</span><Show when={st() !== "later"}><span style={{ fg: colors.fg }}>{shown() || (fld.kind === "secret" && st() === "done" ? "(none)" : "")}</span></Show><Show when={st() === "current" && fld.kind !== "choice"}><span style={{ fg: colors.focus }}>▏</span><span style={{ fg: colors.muted }}>{shown() ? "" : ` ${fld.placeholder ?? ""}`}</span></Show></text><Show when={st() === "current" && fld.kind === "choice"}><For each={fld.options ?? []}>{(o, oi) => <text height={1} wrapMode="none"><span style={{ fg: o.id === fld.value ? colors.focus : colors.fg }}>{`    ${o.id === fld.value ? "●" : "○"} ${oi() + 1}. ${o.label.padEnd(16)}`}</span><span style={{ fg: colors.muted }}>{o.detail ?? ""}</span></text>}</For></Show></> }}</For></Show><Show when={f().error}><text width="100%" wrapMode="word" fg={colors.error}>{`✗ ${f().error}`}</text></Show><Show when={cur.busy} fallback={<text width="100%" wrapMode="word" fg={colors.muted}>{fHint(f())}</text>}>{(b) => <BusyLine busy={b()} />}</Show></box> }}</Show>,
          }
        }
        if (k === "mcp") {
          const srv = store.state.mcpServers.find((x) => x.name === cur.selected), tools = srv?.tools ?? [], tw = pickerWindow(tools.length, cur.toolIndex ?? 0, Math.max(1, size().height - 9))
          return {
            ...common, title: det() ? `MCP › ${cur.selected ?? ""}` : "MCP servers", hideBusy: Boolean(cur.auth),
            header: det() ? (srv ? `${srv.name} · ${serverStateText(srv.state)}` : "") : plural(store.state.mcpServers.length, "configured server"),
            subHeader: det() ? undefined : `  ${truncate(`${viewCell("SERVER", 20)} ${viewCell("STATE", 14)} ${viewCell("TOOLS", 10)} ${viewCell("AUTH", 14)} ERROR`, lw())}`,
            rows: det() ? undefined : shownServers(store.state.mcpServers, cur.filter).map((s) => ({ id: s.name, text: truncate(`${viewCell(s.name, 20)} ${viewCell(serverStateText(s.state), 14)} ${viewCell(plural(s.tools?.length ?? 0, "tool"), 10)} ${viewCell(s.authRequired ? "auth required" : "", 14)} ${s.error || ""}`.trimEnd(), lw()) })),
            empty: cur.filter ? "No server matches the filter" : "No MCP servers configured",
            body: det() ? <><For each={tools.slice(tw.start, tw.end).map((t, i) => ({ t, at: tw.start + i }))}>{(x) => <text height={1} wrapMode="none"><span style={{ fg: colors.focus }}>{x.at === (cur.toolIndex ?? 0) ? "▸ " : "  "}</span><span style={{ fg: x.at === (cur.toolIndex ?? 0) ? colors.focus : colors.fg }}>{x.t.startsWith(`mcp__${cur.selected ?? ""}__`) ? x.t.slice((cur.selected ?? "").length + 7) : x.t}</span></text>}</For><Show when={!tools.length}><text height={1} wrapMode="none" fg={colors.muted}>{"  No tools"}</text></Show></> : undefined,
            aboveBusy: <Show when={cur.auth}>{(a) => <box flexDirection="column" flexShrink={0}><text width="100%" wrapMode="word" fg={colors.link} attributes={TextAttributes.UNDERLINE}>{`Open ${a().url} (copied to the clipboard)`}</text><text height={1} wrapMode="none"><span style={{ fg: colors.muted }}>Code </span><span style={{ fg: colors.fg }}>{a().code}</span><span style={{ fg: colors.focus }}>▏</span></text></box>}</Show>,
            hint: cur.auth ? (cur.auth.code ? "Enter completes the login · Esc cancels" : "Type the callback code · Esc cancels") : baseHint("↑↓ move · Enter tools · c connect · x disconnect · a auth · r refresh · / filter · Esc close", "↑↓ move · c connect · x disconnect · a auth · r refresh · Esc back"),
          }
        }
        if (k === "skills") {
          const sks = store.state.skills, sk = sks.find((x) => x.name === cur.selected), nw = Math.max(12, Math.min(28, Math.max(0, ...sks.map((s) => Bun.stringWidth(s.name))))), body = wrapBody(sk?.content ?? "", cw()), vis = Math.max(1, size().height - 9 - wrapLineCount(sk?.description ?? "", cw())), st = Math.max(0, Math.min(cur.scroll ?? 0, Math.max(0, body.length - vis)))
          return {
            ...common, title: det() ? `Skills › ${cur.selected ?? ""}` : "Skills",
            header: det() ? undefined : `${plural(sks.length, "skill")}${store.state.skillDiagnostics.length ? ` · ${plural(store.state.skillDiagnostics.length, "warning")}` : ""} · ${store.state.projects.find((p) => p.id === store.state.activeProjectId)?.name ?? store.state.selected?.workdir ?? "global"}`,
            headerExtra: det() ? undefined : <For each={store.state.skillDiagnostics.slice(0, 3)}>{(d) => <text height={1} flexShrink={0} wrapMode="none" fg={colors.warning}>{`! ${d.message}`}</text>}</For>,
            subHeader: det() ? undefined : `  ${truncate(`${viewCell("SKILL", nw)} ${lw() >= 60 ? `${viewCell("SOURCE", 8)} ` : ""}DESCRIPTION`, lw())}`,
            rows: det() ? undefined : skillLinesGrouped(sks, cur.filter).map((l, i) => l.kind === "divider" ? { id: `div:${i}`, text: groupRule(l.title, cw()), divider: true } : { id: l.skill.name, text: truncate(`${viewCell(l.skill.name, nw)} ${lw() >= 60 ? `${viewCell(skillGroup(l.skill).split(" ")[0] || "builtin", 8)} ` : ""}${l.skill.description ?? ""}`.trimEnd(), lw()) }),
            empty: cur.filter ? "No skill matches the filter" : "No skills · add .hya/skills/<name>/SKILL.md",
            body: det() && sk ? <><text height={1} wrapMode="none"><b style={{ fg: colors.heading }}>{sk.name}</b><span style={{ fg: colors.muted }}>{` · ${skillGroup(sk).split(" ")[0] || "builtin"}`}</span></text><text height={1} wrapMode="none" fg={colors.muted}>{!sk.location || sk.location === "<built-in>" ? "<built-in> (hya/core-skills)" : sk.location}</text><text width="100%" wrapMode="word" fg={colors.fg}>{sk.description ?? ""}</text><text height={1} wrapMode="none" fg={colors.border}>{"─".repeat(cw())}</text><box flexGrow={1} flexDirection="column"><For each={body.slice(st, st + vis)}>{(l) => <text height={1} wrapMode="none" fg={colors.fg}>{l || " "}</text>}</For></box></> : undefined,
            hint: baseHint("↑↓ move · Enter details · u use · y copy path · r refresh · / filter · Esc close", "↑↓ PgUp PgDn scroll · u use · y copy path · Esc back"),
          }
        }
        if (k === "bundles") {
          const all = bundleRows(store.state.bundles, extensionManager.list()), sel = all.find((x) => x.key === cur.selected), p = cur.popup
          const popLines = !p ? [] : p.kind === "uninstall" ? [`Uninstall ${p.bundleId}${p.project ? " from the project" : ""}? Enter confirms`] : p.step === "path" ? [`Package (.hyabundle) path: ${p.path}▏`, ...(p.error ? [p.error] : [])] : [`Install ${p.path}`, `Scope: ${p.project ? "user   [project]" : "[user]   project"}`]
          const detLines = sel ? (() => { const b = sel.bundle, c = b.components ?? {}, ls = (l: string, xs?: readonly string[]) => xs?.length ? [`${l}: ${xs.join(", ")}`] : []; return [`${b.id} ${b.version ?? ""} · ${b.scope ?? "—"} · ${b.state ?? ""}`, ...(b.description ? [b.description] : []), ...(b.error ? [`Error: ${b.error}`] : []), ...ls("Agents", c.agents), ...ls("Skills", c.skills), ...ls("Tools", c.tools), ...ls("MCP servers", c.mcpServers), ...ls("APIs", c.apis), `TUI extension: ${bundleExtText(sel)}`, b.removable ? "Removable: yes" : "Removable: no (ships with hya)"] })() : []
          return {
            ...common, title: det() ? `Bundles › ${sel?.bundle.id ?? ""}` : "Bundles", hideBusy: Boolean(p),
            header: det() ? undefined : `${plural(all.length, "bundle")} · ${all.filter((x) => x.bundle.enabled).length} enabled · ${all.filter((x) => x.bundle.components?.tui).length} with a TUI extension`,
            subHeader: det() ? undefined : `  ${truncate(`${viewCell("BUNDLE", 30)} ${viewCell("VERSION", 9)} ${viewCell("SCOPE", 11)} ${viewCell("STATE", 9)} ${viewCell("TUI", 12)} CONTENTS`, lw())}`,
            rows: det() ? undefined : shownBundles(all, cur.filter).map((r) => ({ id: r.key, text: truncate(`${viewCell(r.bundle.id, 30)} ${viewCell(r.bundle.version ?? "", 9)} ${viewCell(r.bundle.scope === "first_party" ? "first-party" : (r.bundle.scope ?? "—"), 11)} ${viewCell(r.bundle.state ?? "", 9)} ${viewCell(bundleExtText(r), 12)} ${bundleContents(r.bundle)}`.trimEnd(), lw()), muted: r.bundle.state !== "active" })),
            empty: cur.filter ? "No bundle matches the filter" : "No bundles", body: det() ? <For each={detLines.map((l) => truncate(l, lw()))}>{(l) => <text height={1} wrapMode="none" fg={colors.fg}>{l}</text>}</For> : undefined,
            aboveBusy: <Show when={p}><box flexDirection="column" flexShrink={0}><For each={popLines}>{(l) => <text width="100%" wrapMode="word" fg={colors.fg}>{l}</text>}</For></box></Show>,
            hint: !p ? baseHint("↑↓ move · Enter details · i install · x uninstall · e enable/disable · t trust · r refresh · / filter · Esc close", "↑↓ move · i install · x uninstall · e enable/disable · t trust · r refresh · Esc back") : p.kind === "uninstall" ? "Enter uninstalls · Esc cancels" : p.step === "path" ? "Type the package path · Enter next · Esc cancels" : "u user · p project · Enter installs · Esc cancels",
          }
        }
        if (k === "agents") {
          const ag = store.state.selected?.agent ?? store.state.pendingAgent, mw = Math.max(12, Math.min(28, lw() - 55))
          return {
            ...common, title: "Agents", header: `${plural(store.state.agentModelRows.length, "agent")} · ● runs this session`, rowPrefixPad: "  ", empty: cur.filter ? "No agent matches the filter" : "No agents",
            subHeader: `   ${truncate(`${viewCell("AGENT", 28)} ${viewCell("EFFECTIVE MODEL", mw)} ${viewCell("SOURCE", 11)} EFFORT`, lw())}`,
            rows: agentLinesGrouped(store.state.agentModelRows, cur.filter).map((l, i) => l.kind === "divider" ? { id: `div:${i}`, text: groupRule(l.title, lw() + 3), divider: true } : { id: l.row.agentId, badge: l.row.agentId === ag ? "● " : "  ", text: truncate(`${viewCell(l.row.agentId, 28)} ${viewCell(agentRef(l.row), mw)} ${viewCell(({ SESSION: "session", CONFIGURED: "configured", REMEMBERED: "remembered", DEFAULT: "default" }[(l.row.source ?? "").replace(/^AGENT_MODEL_SOURCE_/, "")] ?? "—"), 11)} ${l.row.effort || "default"}`.trimEnd(), lw()) }),
            hint: baseHint("↑↓ move · Enter select · m model · t effort · c clear · r refresh · / filter · Esc close"),
          }
        }
        if (k === "bus") {
          const mounts = store.state.busMounts, conflicts = store.state.busConflicts, diagnostics = store.state.busDiagnostics
          const mount = mounts.find((m) => m.point === cur.selected), banner = busConflictBanner(conflicts)
          const mw = Math.max(16, Math.min(30, Math.floor(lw() * 0.3)))
          const shared = mount !== undefined && isBusToolShared(mount), project = store.state.busProject
          const saveTo = shared && project ? [`Changes are saved for: ${busSaveProject(cur, project) ? `the project (${project})` : "you"}`] : []
          const detailLines = det() && mount ? [...busDetailHeaderLines(mount, conflicts, diagnostics), ...saveTo] : []
          const candidates = det() && mount ? busCandidateRows(mount) : []
          return {
            ...common, title: det() ? `Bus › ${mount?.point ?? cur.selected ?? ""}` : "Bus Mounts", highlighted: det() ? cur.busCandidate : cur.selected,
            header: det() ? (detailLines[0] ?? cur.selected ?? "") : `${plural(mounts.length, "mount")} · ${plural(conflicts.length, "conflict")}${store.state.busGeneration ? ` · gen ${store.state.busGeneration}` : ""}${cur.busConflictsOnly ? " · conflicts and shared tools" : ""}`,
            headerExtra: det()
              ? (detailLines.length > 1 ? <For each={detailLines.slice(1)}>{(l) => <text height={1} flexShrink={0} wrapMode="none" fg={l.startsWith("⚠") ? colors.error : l.startsWith("!") ? colors.warning : colors.muted}>{truncate(l, cw())}</text>}</For> : undefined)
              : (banner ? <text height={1} flexShrink={0} wrapMode="none" fg={colors.error}>{truncate(banner, cw())}</text> : undefined),
            subHeader: det()
              ? `  ${truncate(`${viewCell("#", 3)}   ${viewCell("PROVIDER", Math.max(18, Math.min(28, Math.floor(lw() * 0.28))))} ${viewCell("ROLE", 13)} DETAILS`, lw())}`
              : `  ${truncate(`${viewCell("MOUNT", mw)} ${viewCell("TOPOLOGY", 10)} ${viewCell("STATUS", 9)} PROVIDER ORDER / PIPELINE`, lw())}`,
            rows: det()
              ? (mount ? candidates.map((row) => ({ id: row.id, text: truncate(busCandidateRowText(row, lw()), lw()), muted: row.role === "ISOLATED" || row.role === "SHADOWED" })) : [])
              : busMountLinesGrouped(mounts, cur.filter, cur.busConflictsOnly).map((l, i) => l.kind === "divider" ? { id: `div:${i}`, text: groupRule(l.title, cw()), divider: true } : { id: l.mount.point, text: truncate(busMountRowText(l.mount, lw()), lw()), muted: !isBusMountConflicted(l.mount) && l.mount.status === "BUS_MOUNT_STATUS_EMPTY" }),
            empty: det() ? "No candidates attached to this mount point" : (cur.busConflictsOnly ? "No conflicts and no tool with several providers" : cur.filter ? "No mount matches the filter" : "No bus mounts reported"),
            hint: baseHint("↑↓ move · Enter inspect · c conflicts · r refresh · / filter · Esc close", shared ? `↑↓ select provider · u/d move up/down · a default order${project ? " · p you/project" : ""} · r refresh · Esc back` : "↑↓ select candidate · r refresh · Esc back"),
          }
        }
        const conf = store.state.savedRules.find((x) => x.id === cur.confirm)
        return {
          ...common, title: "Saved Rules", header: `${store.state.savedRules.length} saved rules · ${cur.grants?.length ?? 0} active grants`,
          subHeader: `  ${truncate(`${viewCell("BUCKET", 6)} ${viewCell("SCOPE", 12)} ${viewCell("RULE", Math.max(8, lw() - 33))} · SAVED`, lw())}`,
          rows: shownRules(cur, store.state.savedRules).map((x) => ({ id: ruleRowId(x), text: "session" in x ? grantLine(x) : truncate(`${viewCell(ruleBucket(x), 6)} ${viewCell(ruleProj(x, store.state.projects), 12)} ${viewCell(ruleText(x), Math.max(8, lw() - 33))} · ${relativeTime(x.timeCreated) ? `${relativeTime(x.timeCreated)} ago` : "—"}`, lw()) })),
          empty: cur.filter ? "No rule or grant matches the filter" : "No permission rules or active grants",
          aboveBusy: <Show when={conf}>{(x) => <text width="100%" wrapMode="word" fg={colors.warning}>{`Delete ${x().tool || "*"} ${x().pattern || "*"}? Enter confirms · Esc cancels`}</text>}</Show>,
          hint: cur.confirm && !cur.busy ? "Enter deletes · Esc cancels" : baseHint("↑↓ move · d delete/revoke · r refresh · / filter · Esc close"),
        }
      }
      return <ListDetailShell spec={spec} />
    }}</Show>
  )
}
