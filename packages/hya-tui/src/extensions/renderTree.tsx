import { TextAttributes } from "@opentui/core"
import { createMemo, Index, Match, Show, Switch, type JSX } from "solid-js"
import { colors } from "../theme"
import { extensionManager, type HookTree, type HookTrees } from "./manager"
import { isTranscriptNode, type ExtensionAction, type RenderNode, type TranscriptRenderNode } from "./wire"

export interface TreeHost { readonly slot?: () => JSX.Element; readonly onAction?: (action: ExtensionAction, point: { readonly x: number; readonly y: number }) => void; readonly transcript?: (node: TranscriptRenderNode) => JSX.Element }
export const containsTranscript = (n: RenderNode | undefined): boolean => Boolean(n && (isTranscriptNode(n) || ("children" in n && Array.isArray(n.children) && n.children.some(containsTranscript))))
const themed = (c: string | undefined) => c === undefined || c.startsWith("#") ? c : colors[c as "fg" | "focus" | "heading" | "link" | "activity" | "muted" | "error" | "warning" | "success" | "border"]
export function RenderTree(props: { node: RenderNode; host?: TreeHost; inRow?: boolean }): JSX.Element {
  const kind = () => isTranscriptNode(props.node) ? "transcript" : props.node.kind
  const renderChild = (item: () => RenderNode, inRow: boolean) => <RenderTree node={item()} {...(props.host ? { host: props.host } : {})} inRow={inRow} />
  return (
    <Switch>
      <Match when={kind() === "transcript"}>
        {(() => {
          const tn = () => props.node as TranscriptRenderNode
          return <Show when={props.host?.transcript} fallback={<box flexDirection="column" width="100%"><text wrapMode="none" fg={colors.muted}>{`[transcript: ${tn().sessionId} · ${tn().follow === false ? `scroll:${tn().scrollOffset ?? 0}` : "follow"}${tn().compact ? " · compact" : ""}]`}</text></box>}>{props.host!.transcript!(tn())}</Show>
        })()}
      </Match>
      <Match when={kind() === "slot"}>{props.host?.slot?.() ?? null}</Match>
      <Match when={kind() === "text"}>
        {(() => {
          const tn = () => props.node as Extract<RenderNode, { kind: "text" }>
          const link = () => (tn().action !== undefined && tn().style === undefined) || tn().style?.color === "link"
          const onMouseDown = (e: { button: number; x: number; y: number; stopPropagation(): void }) => {
            const a = tn().action, onA = props.host?.onAction
            if (a && onA && (e.button === 0 || e.button === 2)) { e.stopPropagation(); onA({ ...a, data: a.data ?? null, button: e.button === 2 ? "right" : "left" }, { x: e.x, y: e.y }) }
          }
          return (
            <text
              wrapMode={props.inRow ? "none" : "word"}
              flexShrink={props.inRow ? 0 : undefined}
              fg={themed(tn().style?.color) ?? (link() ? colors.link : colors.fg)}
              bg={tn().style?.background ? themed(tn().style?.background) : undefined}
              attributes={(tn().style?.bold ? TextAttributes.BOLD : 0) | (tn().style?.italic ? TextAttributes.ITALIC : 0) | (tn().style?.underline || link() ? TextAttributes.UNDERLINE : 0)}
              onMouseDown={onMouseDown}
            >
              {tn().text}
            </text>
          )
        })()}
      </Match>
      <Match when={kind() === "row"}>
        {(() => {
          const rn = () => props.node as Extract<RenderNode, { kind: "row" | "column" }>
          return <box flexDirection="row" gap={rn().gap ?? 0} width="100%" flexShrink={0}><Index each={rn().children}>{(item) => renderChild(item, true)}</Index></box>
        })()}
      </Match>
      <Match when={kind() === "column"}>
        {(() => {
          const cn = () => props.node as Extract<RenderNode, { kind: "row" | "column" }>
          const hasTr = createMemo(() => containsTranscript(cn()))
          return <box flexDirection="column" gap={cn().gap ?? 0} width="100%" flexGrow={hasTr() ? 1 : undefined} height={hasTr() ? "100%" : undefined}><Index each={cn().children}>{(item) => renderChild(item, false)}</Index></box>
        })()}
      </Match>
      <Match when={kind() === "box"}>
        {(() => {
          const bn = () => props.node as Extract<RenderNode, { kind: "box" }>
          return <box flexDirection="column" width="100%" padding={bn().padding ?? 0}><Show when={bn().title}>{(t) => <text height={1} flexShrink={0} wrapMode="none" fg={colors.heading}>{t()}</text>}</Show><Index each={bn().children}>{(item) => renderChild(item, false)}</Index></box>
        })()}
      </Match>
      <Match when={kind() === "table"}>
        {(() => {
          const tb = () => props.node as Extract<RenderNode, { kind: "table" }>
          const widths = createMemo(() => { const n = tb(); return n.columns.map((c, i) => Math.max(c.length, ...n.rows.map((r) => r[i]!.length))) })
          const line = (cells: readonly string[]) => { const w = widths(); return cells.map((c, i) => c.padEnd(w[i]!)).join("  ").trimEnd() }
          return <box flexDirection="column" width="100%"><text wrapMode="none" fg={colors.muted} attributes={TextAttributes.BOLD}>{line(tb().columns)}</text><Index each={tb().rows}>{(r) => <text wrapMode="none" fg={colors.fg}>{line(r())}</text>}</Index></box>
        })()}
      </Match>
      <Match when={kind() === "progress"}>
        {(() => {
          const pn = () => props.node as Extract<RenderNode, { kind: "progress" }>
          const label = () => { const n = pn(), share = n.total > 0 ? Math.max(0, Math.min(1, n.value / n.total)) : 0, filled = Math.round(share * 20); return `${n.label ? `${n.label} ` : ""}${"█".repeat(filled)}${"░".repeat(20 - filled)} ${Math.round(share * 100)}%` }
          return <text wrapMode="none" fg={colors.fg}>{label()}</text>
        })()}
      </Match>
    </Switch>
  )
}
export function hooked(trees: HookTrees, base: () => JSX.Element): JSX.Element {
  const tree = (h: HookTree, slot?: () => JSX.Element) => <RenderTree node={h.node} host={{ ...(slot ? { slot } : {}), onAction: (a, p) => void extensionManager.action(h.extension, { kind: "renderer", id: h.renderer }, a, p) }} />
  let content = trees.replace ? () => tree(trees.replace!) : base; for (const d of trees.decorators) { const slot = content; content = () => tree(d, slot) }; return content()
}
