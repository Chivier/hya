import { BoxRenderable, RGBA, StyledText, SyntaxStyle, TextAttributes, TextRenderable, type MarkdownOptions, type MarkdownRenderable, type MouseEvent, type Renderable, type RenderContext, type ScrollBoxRenderable, type TextChunk } from "@opentui/core"
import { useRenderer } from "@opentui/solid"
import hljs from "highlight.js/lib/common"
import type { Token, Tokens } from "marked"
import { createEffect, createMemo, createSignal, For, Index, Match, on, onCleanup, Show, Switch, type JSX } from "solid-js"
import { useApp, type TranscriptScroller } from "../app/context"
import { startupInput } from "../app/sessionActions"
import { foldAttachments, foldedAttachments, formatBytes } from "../composer/input"
import { extensionManager, type HookCard, type ToolCallInput } from "../extensions/manager"
import { hooked } from "../extensions/renderTree"
import { pageStep, parsedToolCardArgs, parseSkillBlock, reasoningExpanded, reasoningLabel, reasoningPreview, sameRun, ScrollFollow, speakerLabel, skillBlockLabel, toolExpanded, transcriptViews, type Block, type MessageView, type Tone, type ToolStatus, mainContent, startupLines, type LineTone } from "../state/store"
import { colors, currentTheme, diffColors, syntaxColors, syntaxStylesFor, themeName, toolColors } from "../theme"
import { useSpinner } from "./spinner"

export { spinnerFrames, useSpinner } from "./spinner"

const paintedNodes = new WeakMap<Renderable, string>()
/** Mouse props acting on a left click released where it was pressed: a press anchors a text selection, so acting on it would move the layout under the anchor and the release would select text; a drag selects and does not act. */
export function useClick(action: () => void) { const renderer = useRenderer(); let at: { x: number; y: number } | undefined; return { onMouseDown: (e: MouseEvent) => { at = e.button === 0 ? { x: e.x, y: e.y } : undefined }, onMouseUp: (e: MouseEvent) => { const p = at; at = undefined; if (!p || e.button !== 0 || e.x !== p.x || e.y !== p.y) return; renderer.clearSelection(); action() } } }
export function paintSelection(root: Renderable, color: string) { for (const stack: Renderable[] = [root]; stack.length;) { const n = stack.pop()!; if ("selectionBg" in n && paintedNodes.get(n) !== color) { (n as Renderable & { selectionBg: string | undefined }).selectionBg = color; paintedNodes.set(n, color) }; stack.push(...n.getChildren()) } }

const sharedSyntax = new Map<string, SyntaxStyle>()
export const markdownSyntaxStyle = () => { const t = currentTheme(); let s = sharedSyntax.get(t.name); if (!s) sharedSyntax.set(t.name, (s = SyntaxStyle.fromStyles(syntaxStylesFor(t)))); return s }
// Fenced code: highlight.js is synchronous, so a block shows colored in the frame it arrives in; its `hljs-*` scopes map to the theme's syntax colors.
hljs.registerAliases(["zsh", "console"], { languageName: "bash" }); hljs.registerAliases(["toml"], { languageName: "ini" }); hljs.registerAliases(["jsonc", "json5"], { languageName: "json" })
type Ink = { fg: string; attributes?: number }
const scopeRoles: Record<string, keyof typeof syntaxColors | "muted" | "add" | "remove"> = { comment: "comment", doctag: "comment", quote: "comment", keyword: "keyword", "selector-tag": "keyword", "variable.language": "keyword", meta: "keyword", string: "string", regexp: "string", char: "string", symbol: "string", number: "number", literal: "number", "title.function": "function", "title.function.invoke": "function", section: "function", type: "type", built_in: "type", "title.class": "type", "title.class.inherited": "type", class: "type", name: "type", "selector-class": "type", operator: "operator", punctuation: "muted", addition: "add", deletion: "remove" }
const scopeInk = (scope: string): Ink | undefined => { const r = scopeRoles[scope] ?? scopeRoles[scope.split(".")[0]!]; return !r ? undefined : r === "muted" ? { fg: colors.muted } : r === "add" ? { fg: diffColors.add } : r === "remove" ? { fg: diffColors.remove } : { fg: syntaxColors[r], ...(r === "comment" ? { attributes: TextAttributes.ITALIC } : {}) } }
const htmlEntities: Record<string, string> = { "&amp;": "&", "&lt;": "<", "&gt;": ">", "&quot;": "\"", "&#x27;": "'", "&#39;": "'" }
const chunk = (text: string, ink: Ink, link?: string): TextChunk => ({ __isChunk: true, text, fg: RGBA.fromHex(ink.fg), attributes: ink.attributes ?? 0, ...(link ? { link: { url: link } } : {}) })
const highlightCache = new Map<string, TextChunk[]>(), maxHighlightCache = 128, streamingHighlightMaxChars = 1024
export function highlightCode(code: string, lang: string, streaming = false): TextChunk[] {
  if (!lang || !hljs.getLanguage(lang)) return [chunk(code, { fg: colors.fg })]
  if (streaming && code.length > streamingHighlightMaxChars) return [chunk(code, { fg: colors.fg })]
  const key = `${themeName()}\0${lang}\0${code}`, cached = highlightCache.get(key)
  if (cached) { highlightCache.delete(key); highlightCache.set(key, cached); return cached }
  const html = hljs.highlight(code, { language: lang, ignoreIllegals: true }).value, out: TextChunk[] = [], stack: (Ink | undefined)[] = [], re = /<span class="([^"]*)">|<\/span>|([^<]+)/g
  // `hljs-title function_` is the scope `title.function`; an unstyled scope (`params`) inherits the enclosing style.
  for (let m = re.exec(html); m; m = re.exec(html)) { if (m[1] !== undefined) { const [first, ...rest] = m[1].split(" "); stack.push(scopeInk([first!.replace(/^hljs-/, ""), ...rest.map((n) => n.replace(/_+$/, ""))].join(".")) ?? stack.at(-1)) } else if (m[2] === undefined) stack.pop(); else out.push(chunk(m[2].replace(/&(?:amp|lt|gt|quot|#x27|#39);/g, (e) => htmlEntities[e]!), stack.at(-1) ?? { fg: colors.fg })) }
  if (highlightCache.size >= maxHighlightCache) { const oldest = highlightCache.keys().next().value; if (oldest !== undefined) highlightCache.delete(oldest) }
  highlightCache.set(key, out)
  return out
}
const inline = (tokens: readonly Token[] | undefined, ink: Ink, link?: string): TextChunk[] => (tokens ?? []).flatMap((t): TextChunk[] => {
  const a = ink.attributes ?? 0
  switch (t.type) {
    case "strong": return inline(t.tokens, { ...ink, attributes: a | TextAttributes.BOLD }, link)
    case "em": return inline(t.tokens, { ...ink, attributes: a | TextAttributes.ITALIC }, link)
    case "del": return inline(t.tokens, { fg: colors.muted, attributes: a | TextAttributes.STRIKETHROUGH }, link)
    case "codespan": return [chunk(t.text, { ...ink, fg: syntaxColors.inlineCode }, link)]
    case "br": return [chunk("\n", ink)]
    // An OSC 8 hyperlink; the destination stays readable where the terminal draws none.
    case "link": return [...inline(t.tokens, { fg: colors.link, attributes: a | TextAttributes.UNDERLINE }, t.href), ...(t.text !== t.href && `mailto:${t.text}` !== t.href ? [chunk(` (${t.href})`, { ...ink, fg: colors.muted })] : [])]
    case "image": return [chunk(`[image: ${t.text || t.href}]`, { ...ink, fg: colors.muted }, t.href)]
    case "checkbox": return []
    case "text": return "tokens" in t && t.tokens?.length ? inline(t.tokens, ink, link) : [chunk(t.text, ink, link)]
    default: return [chunk("text" in t && typeof t.text === "string" ? t.text : t.raw, ink, link)]
  }
})
const mdText = (ctx: RenderContext, chunks: TextChunk[], wrapMode: "word" | "char" = "word") => new TextRenderable(ctx, { content: new StyledText(chunks), width: "100%", wrapMode, selectable: true })
const mdColumn = (ctx: RenderContext, o: ConstructorParameters<typeof BoxRenderable>[1] = {}) => new BoxRenderable(ctx, { width: "100%", flexDirection: "column", flexShrink: 0, ...o })
const bullets = ["•", "◦", "▪"]
/** The blocks of a list item or a quote; a loose list or a quote keeps a blank row between them, but a nested list hangs right under its item's text. */
function mdBlocks(ctx: RenderContext, tokens: readonly Token[], ink: Ink, depth: number, gap: boolean, streaming: boolean): BoxRenderable { const box = mdColumn(ctx); let first = true; for (const t of tokens) { const b = mdBlock(ctx, t, ink, depth, streaming); if (!b) continue; if (gap && !first && t.type !== "list") b.marginTop = 1; box.add(b); first = false } return box }
function mdBlock(ctx: RenderContext, t: Token, ink: Ink, depth: number, streaming: boolean): BoxRenderable | TextRenderable | undefined {
  const a = ink.attributes ?? 0
  switch (t.type) {
    // Muted text (reasoning) keeps its headings muted.
    case "heading": { const h = t as Tokens.Heading, fg = ink.fg === colors.muted ? colors.muted : colors.heading; return mdText(ctx, inline(h.tokens, h.depth === 1 ? { fg, attributes: a | TextAttributes.BOLD | TextAttributes.UNDERLINE } : h.depth === 2 ? { fg, attributes: a | TextAttributes.BOLD } : { fg: colors.muted, attributes: a | TextAttributes.BOLD })) }
    case "paragraph": case "text": return mdText(ctx, inline("tokens" in t && t.tokens?.length ? t.tokens : [t], ink))
    case "list": {
      const l = t as Tokens.List, box = mdColumn(ctx), start = typeof l.start === "number" ? l.start : 1, marks = l.items.map((it, i) => it.task ? (it.checked ? "☑" : "☐") : l.ordered ? `${start + i}.` : bullets[depth % bullets.length]!), w = Math.max(...marks.map((m) => Bun.stringWidth(m))) + 1
      l.items.forEach((it, i) => { const row = new BoxRenderable(ctx, { width: "100%", flexDirection: "row", flexShrink: 0, marginTop: l.loose && i > 0 ? 1 : 0 }), body = mdBlocks(ctx, it.tokens, ink, depth + 1, l.loose, streaming); row.add(new TextRenderable(ctx, { content: marks[i]!, fg: it.task && it.checked ? colors.success : colors.muted, width: w, flexShrink: 0, selectable: true })); body.flexGrow = 1; body.flexShrink = 1; body.width = "auto"; row.add(body); box.add(row) })
      return box
    }
    // Framed with the language as title, as every theme's panel is the terminal background; code wraps by character, as a transcript has no horizontal scroll.
    case "code": { const c = t as Tokens.Code, lang = c.lang?.trim().split(/\s+/)[0] ?? "", box = mdColumn(ctx, { backgroundColor: colors.panel, border: true, borderStyle: "single", borderColor: colors.border, paddingX: 1, ...(lang ? { title: ` ${lang} `, titleColor: colors.muted } : {}) }); box.add(mdText(ctx, highlightCode(c.text.replace(/\n$/, ""), lang.toLowerCase(), streaming), "char")); return box }
    case "blockquote": { const q = mdBlocks(ctx, (t as Tokens.Blockquote).tokens, { fg: colors.muted, attributes: a | TextAttributes.ITALIC }, depth, true, streaming); q.border = ["left"]; q.borderColor = colors.border; q.paddingLeft = 1; return q }
    case "html": return mdText(ctx, [chunk(t.raw.replace(/\n+$/, ""), { ...ink, fg: colors.muted })])
    // At the top level OpenTUI draws these; inside a list item or a quote they keep their source.
    case "table": case "hr": return mdText(ctx, [chunk(t.raw.replace(/\n+$/, ""), ink)])
  }
  return undefined
}
const tableOptions = (): NonNullable<MarkdownOptions["tableOptions"]> => ({ style: "grid", widthMode: "content", cellPaddingX: 1, borderColor: colors.border, wrapMode: "word" })
const streamingTailThreshold = 2_048, streamingTailWindow = 1_200
function streamingTailText(text: string): string {
  if (text.length <= streamingTailThreshold) return text
  let start = text.length - streamingTailWindow
  const nl = text.indexOf("\n", start)
  if (nl >= 0 && nl - start < 256) start = nl + 1
  else { const sp = text.indexOf(" ", start); if (sp >= 0 && sp - start < 64) start = sp + 1 }
  return `…\n${text.slice(start)}`
}
/** Markdown drawn block by block from `marked` tokens (OpenTUI keeps settled blocks and rebuilds the streaming one); tables and rules are OpenTUI's own. `tone: "muted"` draws muted italics (reasoning). */
export function Markdown(props: { text: string; streaming?: boolean; tone?: "muted" }) {
  const base = (): Ink => props.tone === "muted" ? { fg: colors.muted, attributes: TextAttributes.ITALIC } : { fg: colors.fg }
  const usePlainStream = createMemo(() => (props.streaming ?? false) && props.text.length > streamingTailThreshold)
  return (
    <Show when={!usePlainStream()} fallback={<text width="100%" wrapMode="word" fg={base().fg} attributes={base().attributes ?? 0}>{streamingTailText(props.text)}</text>}>
      <RichMarkdown text={props.text} streaming={props.streaming ?? false} tone={props.tone} />
    </Show>
  )
}
function RichMarkdown(props: { text: string; streaming: boolean; tone?: "muted" }) {
  let view: MarkdownRenderable | undefined, isStreaming = false
  const base = (): Ink => props.tone === "muted" ? { fg: colors.muted, attributes: TextAttributes.ITALIC } : { fg: colors.fg }
  // OpenTUI spaces blocks with max(block margin, its own); an unset margin reads NaN.
  const renderNode: NonNullable<MarkdownOptions["renderNode"]> = (t) => { if (t.type === "table" || t.type === "hr") return undefined; const b = mdBlock(view!.ctx, t, base(), 0, isStreaming); if (b) b.marginTop = 0; return b }
  createEffect(() => {
    const text = props.text, streaming = props.streaming
    if (!view) return
    const wasStreaming = isStreaming
    isStreaming = streaming
    if (view.content !== text) {
      // OpenTUI's parseMarkdownIncremental uses trailingUnstable=0 when !streaming, which treats
      // the previous final token as frozen and lexes appended text (like a trailing ".") as a new
      // block. Always clear _parseState on non-streaming updates so full-block lexing runs.
      if (!streaming) view._parseState = null
      if (!streaming && wasStreaming && text.includes("```")) {
        ;(view as unknown as { _streaming: boolean })._streaming = false
        ;(view as unknown as { _content: string })._content = text
        view.clearCache()
      } else {
        ;(view as unknown as { _streaming: boolean })._streaming = streaming
        view.content = text
      }
    } else if (view.streaming !== streaming) {
      if (!streaming) view._parseState = null
      if (!streaming && wasStreaming && text.includes("```")) {
        ;(view as unknown as { _streaming: boolean })._streaming = false
        view.clearCache()
      } else {
        view.streaming = streaming
      }
    }
  })
  createEffect(on(themeName, () => { highlightCache.clear(); if (!view) return; view.syntaxStyle = markdownSyntaxStyle(); view.fg = base().fg; view.tableOptions = tableOptions(); view.clearCache() }, { defer: true }))
  return <markdown ref={(el: MarkdownRenderable) => (view = el)} syntaxStyle={markdownSyntaxStyle()} fg={base().fg} conceal renderNode={renderNode} tableOptions={tableOptions()} internalBlockMode="top-level" width="100%" />
}

export function KeyedFor<T extends { id: string }>(props: { each: T[]; children: (item: () => T, index: () => number) => JSX.Element }) {
  const ids = createMemo(() => props.each.map((i) => i.id), [], { equals: (a, b) => a.length === b.length && a.every((id, i) => id === b[i]) }), byId = createMemo(() => new Map(props.each.map((i) => [i.id, i])))
  return <For each={ids()}>{(id, index) => { const item = createMemo((last: T | undefined) => byId().get(id) ?? last, undefined); return props.children(() => item()!, index) }}</For>
}
export const toneColor = (t: Tone) => t === "add" ? diffColors.add : t === "remove" ? diffColors.remove : t === "hunk" ? diffColors.hunk : t === "error" ? colors.error : t === "fg" ? colors.fg : colors.muted
const attachText = (b: Extract<Block, { kind: "attachment" }>) => { const n = b.size !== undefined ? Number(b.size) : undefined, d = [b.mime, n !== undefined && Number.isFinite(n) ? formatBytes(n) : undefined].filter(Boolean).join(" · "); return `↳ attachment · ${b.name}${d ? ` · ${d}` : ""}` }
const RunningIcon = () => { const f = useSpinner(); return <span style={{ fg: colors.activity }}>{f()}</span> }
const StatusIcon = (p: { status: ToolStatus | "waiting" }) => <Show when={p.status === "running"} fallback={<span style={{ fg: p.status === "done" ? toolColors.done : p.status === "failed" ? colors.error : p.status === "waiting" ? colors.warning : colors.muted }}>{p.status === "done" ? "✓" : p.status === "failed" ? "✗" : p.status === "waiting" ? "◌" : "○"}</span>}><RunningIcon /></Show>

type BaseCardView = {
  expanded: boolean
  waiting: boolean
  status: ToolStatus | "waiting"
  summary: string
  chip: string | undefined
  duration: string
  args: string | undefined
  error: string | undefined
  output: readonly { text: string; tone: Tone }[]
  body: HookCard["body"]
}
const sameBaseCard = (a: BaseCardView, b: BaseCardView) =>
  a.expanded === b.expanded &&
  a.waiting === b.waiting &&
  a.status === b.status &&
  a.summary === b.summary &&
  a.chip === b.chip &&
  a.duration === b.duration &&
  a.args === b.args &&
  a.error === b.error &&
  a.body === b.body &&
  (!a.expanded || a.output === b.output)

function BaseToolCard(props: { presentation?: HookCard | undefined; block: Extract<Block, { kind: "tool" }> }) {
  const { store } = useApp()
  const v = createMemo((): BaseCardView => {
    const b = props.block, c = b.card, pres = props.presentation
    const expanded = toolExpanded(store.state, b, pres?.expandedByDefault)
    const waiting = c.status !== "done" && c.status !== "failed" && b.callId !== undefined && store.waitingCallIds().has(b.callId)
    return {
      expanded,
      waiting,
      status: waiting ? "waiting" : c.status,
      summary: pres?.summary ?? (c.summary || c.displayArgs || c.args || "{}"),
      chip: waiting ? "awaiting approval" : pres?.statusChip,
      duration: c.duration ? ` ${c.duration}` : "",
      args: !expanded || pres ? undefined : c.command ?? c.displayArgs ?? c.args,
      error: expanded ? c.error : c.error?.split("\n", 1)[0],
      output: !expanded || pres ? [] : c.output ?? c.body,
      body: pres?.body,
    }
  }, undefined, { equals: sameBaseCard })
  return (
    <box width="100%" flexDirection="column" {...useClick(() => store.toggleTool(props.block.id, v().expanded))}>
      <box width="100%" flexDirection="row"><text flexShrink={0} height={1} wrapMode="none"><StatusIcon status={v().status} /><span style={{ fg: colors.fg }}> </span></text><box flexGrow={1} flexShrink={1} flexBasis={0} height={v().expanded ? "auto" : 1} overflow="hidden"><text wrapMode={v().expanded ? "word" : "none"} fg={colors.fg}>{v().summary}</text></box><text flexShrink={0} height={1} wrapMode="none"><span style={{ fg: v().waiting ? colors.warning : colors.muted }}>{v().chip ? ` ${v().chip}` : ""}</span><span style={{ fg: colors.muted }}>{v().duration}</span></text></box>
      <Show when={v().error}><text width="100%" wrapMode="word" fg={colors.error}>{v().error}</text></Show>
      <Show when={v().expanded && v().args && v().args !== v().summary}><text width="100%" wrapMode="word" fg={colors.muted}>{v().args}</text></Show>
      <Show when={v().expanded && Boolean(v().body || v().output.length)}><box width="100%" flexDirection="column" border={["left"]} borderColor={colors.border} paddingLeft={1}><text width="100%" height={1} wrapMode="none" fg={colors.border}>────────────────</text><Show keyed when={v().body} fallback={<For each={v().output}>{(l) => <text width="100%" wrapMode="none" fg={toneColor(l.tone)}>{l.text || " "}</text>}</For>}>{(body) => hooked({ replace: body, decorators: [] }, () => null)}</Show></box></Show>
    </box>
  )
}
function HookedToolCard(props: { block: Extract<Block, { kind: "tool" }> }) {
  const blockId = createMemo(() => props.block.id)
  createEffect(() => { const id = blockId(); extensionManager.retainToolSlot(id); onCleanup(() => extensionManager.releaseToolSlot(id)) })
  const input = createMemo((): ToolCallInput => {
    const c = props.block.card, cachedArgs = parsedToolCardArgs(c)
    let args: ToolCallInput["input"]
    if (cachedArgs) args = cachedArgs.has ? (cachedArgs.value as ToolCallInput["input"]) : undefined
    else { try { args = c.args ? JSON.parse(c.args) : undefined } catch { args = c.args } }
    const output = (c.output ?? c.body).map((l) => l.text).join("\n")
    return { id: props.block.id, tool: c.tool, summary: c.summary, status: c.status === "done" ? "completed" : c.status === "failed" ? "error" : c.status, ...(args === undefined ? {} : { input: args }), ...(output ? { output } : {}), ...(c.error ? { error: c.error } : {}) }
  })
  const trees = createMemo(() => extensionManager.toolCall(input(), props.block.card.resultJson)), base = () => <BaseToolCard {...props} presentation={trees().card} />
  return <Show when={Boolean(trees().replace || trees().decorators.length)} fallback={base()}>{hooked(trees(), base)}</Show>
}
function ToolCard(props: { block: Extract<Block, { kind: "tool" }> }) {
  const frame = createMemo(() => {
    const c = props.block.card
    return {
      hasExt: extensionManager.hasToolRenderer(c.tool),
      borderColor: c.status === "failed" ? colors.error : c.status === "running" ? colors.activity : colors.border,
      title: ` ${c.tool} `,
    }
  }, undefined, { equals: (a, b) => a.hasExt === b.hasExt && a.borderColor === b.borderColor && a.title === b.title })
  // A box titled with the tool name, its border colored by state, around the built-in card or what extension renderers make of it.
  return <box width="100%" flexDirection="column" border borderStyle="single" borderColor={frame().borderColor} title={frame().title} titleColor={colors.fg} paddingX={1}><Show when={frame().hasExt} fallback={<BaseToolCard block={props.block} />}><HookedToolCard block={props.block} /></Show></box>
}
function UserMessage(props: { view: MessageView }) {
  const raw = () => props.view.blocks.map((b) => b.kind === "text" ? b.text : "").filter(Boolean).join("\n"), [unfolded, setUnfolded] = createSignal(false)
  const skill = createMemo(() => parseSkillBlock(raw())), plain = () => skill() ? (skill()?.request ?? "") : raw(), folds = createMemo(() => foldedAttachments(plain()).length > 0), text = () => folds() && !unfolded() ? foldAttachments(plain()) : plain()
  return (
    <box width="100%" flexDirection="column" border={["left"]} borderStyle="heavy" borderColor={props.view.queued ? colors.muted : colors.border} backgroundColor={colors.panel} paddingX={1} paddingY={1}>
      <Show when={props.view.steered && !props.view.queued}><text height={1} wrapMode="none" fg={colors.muted}>steered · mid-turn correction</text></Show>
      <Show when={skill()}>{(b) => <box width="100%" flexDirection="column" {...useClick(() => setUnfolded(!unfolded()))}><text height={1} wrapMode="none" fg={colors.heading}>{skillBlockLabel(b(), unfolded())}</text><Show when={unfolded()}><text width="100%" wrapMode="word" fg={colors.muted}>{b().content}</text></Show></box>}</Show>
      <box width="100%" flexDirection="row" {...useClick(() => { if (folds()) setUnfolded(!unfolded()) })}><Show when={props.view.queued} fallback={<Show when={text()}><Markdown text={text()} /></Show>}><text flexGrow={1} wrapMode="word" fg={colors.muted}>{text()}</text><text flexShrink={0} fg={colors.muted}> queued</text></Show></box>
      <For each={props.view.blocks.filter((b): b is Extract<Block, { kind: "attachment" }> => b.kind === "attachment")}>{(b) => <text wrapMode="word" fg={colors.muted}>{attachText(b)}</text>}</For>
    </box>
  )
}
const maxMountedToolBlocks = 6, maxMountedMessagesWindow = 40
function visibleMessageBlocks(blocks: readonly Block[], showAll: boolean): { shown: Block[]; hiddenTools: number } {
  const len = blocks.length
  if (showAll || len <= maxMountedToolBlocks + 4) return { shown: blocks as Block[], hiddenTools: 0 }
  const kept: Block[] = []
  let toolsKept = 0, hiddenTools = 0
  for (let i = len - 1; i >= 0; i--) {
    const b = blocks[i]!
    if (b.kind === "tool") {
      if (toolsKept < maxMountedToolBlocks) { kept.push(b); toolsKept++ }
      else hiddenTools++
    } else kept.push(b)
  }
  if (!hiddenTools) return { shown: blocks as Block[], hiddenTools: 0 }
  kept.reverse()
  return { shown: kept, hiddenTools }
}
/** A message; model output by one agent and model runs on without gaps, and its last message closes the run with an `● agent · model` footer (spinning while the reply has no body yet). */
export function MessageItem(props: { view: MessageView; gap: boolean; footer: boolean }) {
  const { store } = useApp(), [showAllBlocks, setShowAllBlocks] = createSignal(false)
  const blockSlice = createMemo(() => visibleMessageBlocks(props.view.blocks, showAllBlocks()))
  return (
    <box width="100%" flexDirection="column" flexShrink={0} marginTop={props.gap ? 1 : 0}>
      <Switch>
        <Match when={props.view.role === "user"}><UserMessage view={props.view} /></Match>
        <Match when={props.view.role === "system" || props.view.role === "divider"}><text width="100%" wrapMode="word" fg={props.view.tone === "warning" ? colors.warning : colors.muted}>{props.view.blocks.map((b) => b.kind === "text" ? b.text : "").filter(Boolean).join("\n")}</text></Match>
        <Match when={props.view.role !== "user" && props.view.role !== "system" && props.view.role !== "divider"}>
          <box width="100%" flexDirection="column">
            <Show when={blockSlice().hiddenTools > 0}><text height={1} wrapMode="none" fg={colors.muted} {...useClick(() => setShowAllBlocks(true))}>{`▸ ${blockSlice().hiddenTools} earlier tool call${blockSlice().hiddenTools === 1 ? "" : "s"} hidden · click to expand`}</text></Show>
            <Index each={blockSlice().shown}>{(block) => (
              <Switch>
                <Match when={block().kind === "text"}><box width="100%" border borderStyle="rounded" borderColor={colors.border} paddingX={1}><Markdown text={(block() as Extract<Block, { kind: "text" }>).text} streaming={props.view.streaming} /></box></Match>
                <Match when={block().kind === "reasoning"}>{(() => { const r = () => block() as Extract<Block, { kind: "reasoning" }>, exp = () => reasoningExpanded(store.state, r().id); return <box width="100%" flexDirection="column" marginBottom={exp() ? 1 : 0} {...useClick(() => store.toggleReasoning(r().id))}><text height={1} wrapMode="none" fg={colors.muted}>{reasoningLabel(r(), exp())}<Show when={!exp() && reasoningPreview(r().text)}>{(p) => <span style={{ fg: colors.muted, attributes: TextAttributes.ITALIC | TextAttributes.DIM }}> · {p()}</span>}</Show></text><Show when={exp()}><box width="100%" border={["left"]} borderColor={colors.border} paddingLeft={1}><Markdown text={r().text} streaming={r().active} tone="muted" /></box></Show></box> })()}</Match>
                <Match when={block().kind === "tool"}><ToolCard block={block() as Extract<Block, { kind: "tool" }>} /></Match>
                <Match when={block().kind === "attachment"}><text fg={colors.muted}>{attachText(block() as Extract<Block, { kind: "attachment" }>)}</text></Match>
              </Switch>
            )}</Index>
            <Show when={props.view.notice}>{(n) => <box width="100%" border={["left"]} borderStyle="heavy" borderColor={n().kind === "error" ? colors.error : colors.warning} paddingLeft={1}><text wrapMode="word" fg={n().kind === "error" ? colors.error : colors.warning} attributes={TextAttributes.BOLD}>{n().text}</text></box>}</Show>
            <Show when={props.footer}><text height={1} wrapMode="none"><Show when={props.view.streaming && props.view.blocks.length === 0} fallback={<span style={{ fg: colors.muted }}>● </span>}><RunningIcon /><span style={{ fg: colors.muted }}> </span></Show><span style={{ fg: colors.muted }}>{speakerLabel(props.view)}</span></text></Show>
          </box>
        </Match>
      </Switch>
    </box>
  )
}

const startupTone = (t: LineTone) => t === "warning" ? colors.warning : t === "heading" ? colors.heading : colors.muted
export function StartupBlock() {
  const { store, controller } = useApp(), [width, setWidth] = createSignal(80); let box: BoxRenderable | undefined
  const lines = createMemo(() => { const s = store.state.structure.startup; return !s.enabled ? startupLines({ notices: store.state.startupNotices }, { ...s, sections: [] }, width()) : startupLines(startupInput(store.state, controller.registry.names()), s, width()) })
  return <Show when={lines().length > 0}><box ref={(el: BoxRenderable) => (box = el)} width="100%" flexDirection="column" flexShrink={0} paddingBottom={1} onSizeChange={() => { if (box && box.width > 0) setWidth(box.width) }}><For each={lines()}>{(l) => <text width="100%" wrapMode="word" fg={startupTone(l.tone)}><Show when={l.label && l.text.startsWith(l.label)} fallback={l.text}><span style={{ fg: colors.heading }}>{l.label}</span>{l.text.slice(l.label!.length)}</Show></text>}</For></box></Show>
}
export function Transcript(props: { secondary?: boolean; scroller?: (scroller: TranscriptScroller, mounted: boolean) => void; loadOlderMessages?: () => Promise<void> | void; scrollRef?: (el: ScrollBoxRenderable) => void } = {}) {
  const { store, controller, ui } = useApp(), renderer = useRenderer(), allViews = createMemo(() => transcriptViews(store.state)), empty = createMemo(() => mainContent(store.state))
  const [windowSize, setWindowSize] = createSignal(maxMountedMessagesWindow)
  const views = createMemo(() => { const all = allViews(), cap = windowSize(); return all.length <= cap ? all : all.slice(all.length - cap) })
  const hiddenMessages = createMemo(() => Math.max(0, allViews().length - views().length))
  const canLoadOlder = () => store.state.hasOlderMessages && (!props.secondary || Boolean(props.loadOlderMessages))
  const loadOlder = () => props.loadOlderMessages ? props.loadOlderMessages() : (!props.secondary ? controller.loadOlderMessages() : undefined)
  const [unseen, setUnseen] = createSignal(false), follow = new ScrollFollow(); let scroll: ScrollBoxRenderable | undefined
  const revealEarlier = () => {
    if (hiddenMessages() > 0) setWindowSize((n) => Math.min(allViews().length, n + maxMountedMessagesWindow))
    else if (canLoadOlder()) {
      const sid = store.state.selected?.id, before = allViews().length
      void Promise.resolve(loadOlder()).then(() => {
        if (store.state.selected?.id !== sid) return
        const added = allViews().length - before
        if (added > 0) setWindowSize((n) => Math.max(n, Math.min(allViews().length, n + added)))
      })
    }
  }
  const scroller: TranscriptScroller = { page(dir) { if (!scroll) return; scroll.scrollBy(dir * pageStep(scroll.viewport.height)); if (dir < 0 && scroll.scrollTop <= 2) revealEarlier() }, top() { if (scroll) scroll.scrollTop = 0; revealEarlier() }, bottom() { if (scroll) scroll.scrollTop = scroll.scrollHeight } }
  if (!props.secondary) ui.transcript = scroller; props.scroller?.(scroller, true)
  const onFrame = async () => { if (!scroll || scroll.isDestroyed) return; const st = follow.observe({ scrollTop: scroll.scrollTop, scrollHeight: scroll.scrollHeight, viewportHeight: scroll.viewport.height }); if (st.unseen !== unseen()) setUnseen(st.unseen); if (scroll.scrollHeight > scroll.viewport.height && scroll.scrollTop <= 2 && (hiddenMessages() > 0 || canLoadOlder())) revealEarlier() }
  renderer.setFrameCallback(onFrame); onCleanup(() => { renderer.removeFrameCallback(onFrame); if (ui.transcript === scroller) ui.transcript = undefined; props.scroller?.(scroller, false) })
  createEffect(on(() => store.state.followTick, () => scroller.bottom(), { defer: true }))
  createEffect(on(createMemo(() => store.state.selected?.id), () => { follow.reset(); setUnseen(false); setWindowSize(maxMountedMessagesWindow); scroller.bottom() }, { defer: true }))
  return (
    <box width="100%" flexGrow={1} flexBasis={0} flexDirection="column" backgroundColor={colors.bg}>
      <Show when={!props.secondary && store.state.selected?.parent}><box width="100%" height={1} flexShrink={0} backgroundColor={colors.panel} paddingX={1}><text height={1} wrapMode="none"><span style={{ fg: colors.warning }}>Viewing child session</span><span style={{ fg: colors.muted }}> · Esc returns · read-only</span></text></box></Show>
      <scrollbox ref={(el: ScrollBoxRenderable) => { scroll = el; props.scrollRef?.(el) }} width="100%" flexGrow={1} stickyScroll stickyStart="bottom" paddingLeft={1} paddingRight={1} paddingTop={1} verticalScrollbarOptions={{ trackOptions: { backgroundColor: colors.bg, foregroundColor: colors.border } }}>
        <Show when={!props.secondary}><StartupBlock /></Show>
        <Show when={empty()}><text width="100%" fg={colors.muted}>{empty()}</text></Show>
        <Show when={hiddenMessages() > 0 || canLoadOlder()}><text width="100%" fg={colors.muted}>{hiddenMessages() > 0 ? `↑ Scroll up for ${hiddenMessages()} earlier message${hiddenMessages() === 1 ? "" : "s"}` : "↑ Scroll up for earlier messages"}</text></Show>
        <KeyedFor each={views()}>{(view, index) => <MessageItem view={view()} gap={index() > 0 && !sameRun(views()[index() - 1]!, view())} footer={!views()[index() + 1] || !sameRun(view(), views()[index() + 1]!)} />}</KeyedFor>
      </scrollbox>
      <Show when={unseen()}><box position="absolute" bottom={0} right={2} height={1} backgroundColor={colors.panel} paddingX={1}><text fg={colors.muted} wrapMode="none">↓ New messages below · End jumps</text></box></Show>
    </box>
  )
}
