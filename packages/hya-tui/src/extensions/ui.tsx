import type { ScrollBoxRenderable } from "@opentui/core"
import { useTerminalDimensions } from "@opentui/solid"
import { createEffect, createMemo, createSignal, onCleanup, Show, untrack, type JSX } from "solid-js"
import { AppContext, useApp, type TranscriptScroller } from "../app/context"
import type { SessionView } from "../app/sessionViews"
import { Transcript } from "../components/Transcript"
import { colors } from "../theme"
import { extensionManager, type PanelEntry, type SurfaceView } from "./manager"
import type { JsonValue, TranscriptRenderNode } from "./wire"
import { RenderTree, containsTranscript, type TreeHost } from "./renderTree"

export * from "./renderTree"

export function EmbeddedTranscript(props: { node: TranscriptRenderNode; scrollRef?: (el: ScrollBoxRenderable) => void; scroller?: (scroller: TranscriptScroller, mounted: boolean) => void }) {
  const app = useApp(), [view, setView] = createSignal<SessionView>(), isCur = () => app.store.state.selected?.id === props.node.sessionId, target = createMemo(() => !props.node.sessionId || isCur() ? undefined : JSON.stringify([app.store.state.serverUrl, app.store.state.selected?.id ?? "root", props.node.sessionId]))
  createEffect(() => { const k = target(); if (!k) { setView(undefined); return } const [srv, root, sid] = JSON.parse(k) as [string, string, string], next = untrack(() => app.controller.sessionViews.acquire(JSON.stringify([srv, root]), sid)); setView(next); onCleanup(next.release) })
  return <Show when={!isCur()} fallback={<Transcript secondary loadOlderMessages={app.controller.loadOlderMessages} {...(props.scrollRef ? { scrollRef: props.scrollRef } : {})} {...(props.scroller ? { scroller: props.scroller } : {})} />}><Show when={view()} keyed fallback={<text wrapMode="word" fg={colors.muted}>{`Loading transcript for ${props.node.sessionId}…`}</text>}>{(cur) => <AppContext.Provider value={{ ...app, store: cur.store, ui: {} }}><box width="100%" flexGrow={1} flexDirection="column"><Transcript secondary loadOlderMessages={cur.loadOlderMessages} {...(props.scrollRef ? { scrollRef: props.scrollRef } : {})} {...(props.scroller ? { scroller: props.scroller } : {})} /></box></AppContext.Provider>}</Show></Show>
}
function ExtensionSurface(props: { kind: "panel" | "pane"; keyId: string; instance?: string; view: () => SurfaceView; paddingX?: number; scrollRef?: (el: ScrollBoxRenderable) => void; transcript?: (n: TranscriptRenderNode) => JSX.Element }) {
  const at = props.keyId.lastIndexOf("#"), [ext, id] = [props.keyId.slice(0, at), props.keyId.slice(at + 1)], host: TreeHost = { onAction: (a, pt) => void extensionManager.action(ext, { kind: props.kind, id, ...(props.instance ? { instance: props.instance } : {}) }, a, pt), transcript: props.transcript ?? ((n) => <EmbeddedTranscript node={n} {...(props.scrollRef ? { scrollRef: props.scrollRef } : {})} />) }
  const hasTr = createMemo(() => containsTranscript(props.view().node))
  return <Show when={!hasTr()} fallback={<box width="100%" height="100%" flexGrow={1} flexDirection="column" paddingX={props.paddingX ?? 1}><Show when={props.view().node}>{(n) => <RenderTree node={n()} host={host} />}</Show></box>}><scrollbox {...(props.scrollRef ? { ref: props.scrollRef } : {})} width="100%" flexGrow={1} paddingX={props.paddingX ?? 1}><Show when={props.view().node} fallback={<text wrapMode="word" fg={props.view().error ? colors.error : colors.muted}>{props.view().error ?? "Loading…"}</text>}>{(n) => <RenderTree node={n()} host={host} />}</Show></scrollbox></Show>
}
export const ExtensionPanel = (p: { panelKey: string; width: number; height: number; paddingX?: number; scrollRef?: (el: ScrollBoxRenderable) => void; transcript?: (n: TranscriptRenderNode) => JSX.Element }) => <ExtensionSurface kind="panel" keyId={p.panelKey} view={() => extensionManager.panelView(p.panelKey, Math.max(1, Math.floor(p.width)), Math.max(1, Math.floor(p.height)))} {...p} />
export const ExtensionPane = (p: { paneKey: string; width: number; height: number; instance?: string; params?: JsonValue; paddingX?: number; scrollRef?: (el: ScrollBoxRenderable) => void; transcript?: (n: TranscriptRenderNode) => JSX.Element }) => <ExtensionSurface kind="pane" keyId={p.paneKey} view={() => extensionManager.paneView(p.paneKey, Math.max(1, Math.floor(p.width)), Math.max(1, Math.floor(p.height)), { ...(p.instance ? { instance: p.instance } : {}), ...(p.params !== undefined ? { input: p.params } : {}) })} {...p} />
export function ExtensionOverlay() {
  const { store } = useApp(), size = useTerminalDimensions()
  return <Show when={store.state.extensionOverlay} keyed>{(k) => { const isPane = () => extensionManager.panes().some((p) => p.key === k), title = () => extensionManager.panels().find((p) => p.key === k)?.title ?? extensionManager.panes().find((p) => p.key === k)?.title ?? k; return <box position="absolute" top={0} left={0} width="100%" height="100%" zIndex={50} border borderColor={colors.focus} titleColor={colors.heading} title={title()} backgroundColor={colors.bg} flexDirection="column"><Show when={isPane()} fallback={<ExtensionPanel panelKey={k} width={size().width - 4} height={size().height - 2} />}><ExtensionPane paneKey={k} width={size().width - 4} height={size().height - 2} /></Show></box> }}</Show>
}
export const ExtensionPanelBox = (p: { panel: PanelEntry | undefined; panelKey: string; width: number; height: number; highlighted?: boolean; scrollRef?: (el: ScrollBoxRenderable) => void }) => <box width="100%" height="100%" flexGrow={1} flexBasis={0} flexDirection="column" backgroundColor={colors.bg}><text height={1} flexShrink={0} wrapMode="none" fg={colors.heading}>{p.panel?.title ?? p.panelKey}</text><ExtensionPanel panelKey={p.panelKey} width={p.width - 2} height={p.height - 1} {...(p.scrollRef ? { scrollRef: p.scrollRef } : {})} /></box>
