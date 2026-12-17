import { createHostClipboard, type HostClipboardService } from "@opentui/core"
import { chmodSync, closeSync, constants as fsConstants, fchmodSync, fstatSync, mkdirSync, mkdtempSync, openSync, readFileSync, readSync, rmSync, statSync, writeFileSync, writeSync } from "node:fs"
import { tmpdir } from "node:os"
import { basename, dirname, join } from "node:path"
import { historyEntry } from "../cli"
import type { KeyLike } from "../keyBindings"
import { graphemeSteps, moveGraphemes } from "./text"

export const maxAttachmentBytes = 10 * 1024 * 1024, maxTurnAttachmentBytes = 20 * 1024 * 1024, maxAttachmentRows = 4, quitWindowMs = 2_000
export const pastedImageExtensions = [".png", ".jpg", ".jpeg", ".gif", ".webp", ".bmp", ".tif", ".tiff", ".heic", ".heif", ".avif"]
const mimeByExt: Record<string, string> = { ".png": "image/png", ".jpg": "image/jpeg", ".jpeg": "image/jpeg", ".gif": "image/gif", ".webp": "image/webp" }
const baseName = (p: string) => p.replace(/\/+$/, "").split("/").at(-1) || p, linesOf = (t: string) => t === "" ? 0 : t.split("\n").length - (t.endsWith("\n") ? 1 : 0)

export const mimeForPath = (p: string) => { const d = p.lastIndexOf("."); return d < 0 ? undefined : mimeByExt[p.slice(d).toLowerCase()] }
export const isImagePath = (p: string) => mimeForPath(p) !== undefined
export const isPastedImagePath = (p: string) => { const d = p.lastIndexOf("."); return d >= 0 && pastedImageExtensions.includes(p.slice(d).toLowerCase()) }
export const attachmentName = (p: string) => p.split("/").at(-1) || p
export const quoteMentionPath = (p: string) => /[\s"'\\]/.test(p) ? `"${p.replace(/["\\]/g, "\\$&")}"` : p
export const formatBytes = (b: number) => b < 1024 ? `${b} B` : b < 1024 * 1024 ? `${Math.round(b / 1024)} KB` : `${(b / 1024 / 1024).toFixed(1)} MB`
export const validateAttachmentBytes = (p: string, len: number) => len === 0 ? `${attachmentName(p)}: file is empty` : len > maxAttachmentBytes ? `${attachmentName(p)}: larger than 10 MiB` : undefined
export const exceedsTurnBudget = (sizes: readonly number[], size: number) => sizes.reduce((a, b) => a + b, 0) + size > maxTurnAttachmentBytes
export const spacedImageError = (p: string) => `has a space, so the mention stops before it; write @${quoteMentionPath(p)}`
export const copyNotice = (text: string, sent: boolean) => !sent ? "Copy failed: this terminal does not accept OSC 52 clipboard writes" : `Copied ${[...text].length} char${[...text].length === 1 ? "" : "s"}`

export interface AttachmentPreview { path: string; name: string; mime?: string; size?: number; data?: string; error?: string }
export const attachmentLabel = (i: Pick<AttachmentPreview, "name" | "size" | "error">) => i.error ? `[image] ${i.name} · ${i.error}` : `[image] ${i.name}${i.size !== undefined ? ` · ${formatBytes(i.size)}` : ""}`
export const mentionPaths = (text: string): string[] => [...text.matchAll(/(?:^|\s)@("(?:[^"\\\n]|\\.)*"|\S+)/g)].map((m) => { const t = m[1]!; return t.length > 1 && t.startsWith('"') && t.endsWith('"') ? t.slice(1, -1).replace(/\\(.)/g, "$1") : t })
export const imageMentionPaths = (text: string) => [...new Set(mentionPaths(text).filter(isImagePath))]
export function spacedImageMentions(text: string, maxWords = 4): { mention: string; path: string }[] {
  const out: { mention: string; path: string }[] = []
  for (const m of text.matchAll(/(?:^|\s)@(\S+)/g)) {
    const mention = m[1]!; if (mention.startsWith('"') || isImagePath(mention)) continue
    let rest = text.slice(m.index! + m[0].length).split("\n", 1)[0]!, joined = mention
    for (let i = 0; i < maxWords; i++) { const n = /^( +)(\S+)/.exec(rest); if (!n || n[2]!.startsWith("@")) break; joined += n[1]! + n[2]!; rest = rest.slice(n[0].length); if (isImagePath(joined)) { out.push({ mention, path: joined }); break } }
  }
  return out
}
export const pastedImagePath = (text: string) => { const t = text.trim(); if (!t || /[\r\n]/.test(t)) return undefined; const p = t.length > 1 && t.startsWith("'") && t.endsWith("'") ? t.slice(1, -1).replace(/\\'/g, "'") : t.length > 1 && t.startsWith('"') && t.endsWith('"') ? t.slice(1, -1).replace(/\\"/g, '"') : (!/\\ /.test(t) && / /.test(t) ? undefined : t.replace(/\\(.)/g, "$1")); return p && isImagePath(p) ? p : undefined }

export type ChipKind = "paste" | "file" | "image"
export interface ChipImage { mime: string; data: string; size: number; width?: number; height?: number }
export interface Chip { kind: ChipKind; id: number; token: string; text?: string; name?: string; path?: string; image?: ChipImage; error?: string }
export interface PasteOptions { collapse_lines: number; collapse_chars: number; wrap: boolean }
export interface ChipRow { tag: string; detail: string; kind?: ChipKind; error?: boolean; chip?: number }
export const defaultPasteOptions: PasteOptions = { collapse_lines: 10, collapse_chars: 1000, wrap: true }
export const foldsPaste = (t: string, o: PasteOptions) => o.collapse_lines > 0 && (linesOf(t) > o.collapse_lines || t.length > o.collapse_chars)
export const sanitizePaste = (t: string) => t.replace(/\x1b\[[0-?]*[ -/]*[@-~]/g, "").replace(/\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)/g, "").replace(/\r\n?/g, "\n").normalize("NFC").replace(/[\x00-\x08\x0b-\x1f\x7f]/g, "")
export const firstLine = (t: string, w = 48) => { const s = (t.split("\n").find((l) => l.trim()) ?? "").trim().replace(/\t/g, " "); return s.length > w ? `${s.slice(0, w - 1)}…` : s }
const quoteAttr = (v: string) => v.replace(/&/g, "&amp;").replace(/"/g, "&quot;").replace(/</g, "&lt;")

export class ChipTable {
  private readonly chips = new Map<number, Chip>(); private nextId = 1
  get = (id: number) => this.chips.get(id)
  private add(chip: Omit<Chip, "id" | "token">, label: (id: number) => string): Chip { const id = this.nextId++, full: Chip = { ...chip, id, token: label(id) }; this.chips.set(id, full); return full }
  addPaste = (text: string) => { const l = linesOf(text); return this.add({ kind: "paste", text }, (id) => `[paste #${id} · ${l > 1 ? `${l} lines` : `${text.length} chars`}]`) }
  addFile = (path: string, text: string) => { const n = baseName(path); return this.add({ kind: "file", text, name: n, path }, (id) => `[file #${id} ${n}]`) }
  addImage = (path: string, image?: ChipImage, error?: string) => { const n = baseName(path); return this.add({ kind: "image", name: n, path, ...(image ? { image } : {}), ...(error ? { error } : {}) }, (id) => `[image #${id} ${n}]`) }
  present = (text: string) => [...this.chips.values()].map((chip) => ({ at: text.indexOf(chip.token), chip })).filter((x) => x.at >= 0).sort((a, b) => a.at - b.at).map((x) => x.chip)
  private findTok(text: string, pred: (at: number, end: number, c: Chip) => boolean) { for (const c of this.present(text)) for (let at = text.indexOf(c.token); at >= 0; at = text.indexOf(c.token, at + 1)) if (pred(at, at + c.token.length, c)) return { chip: c, start: at, end: at + c.token.length } }
  tokenEndingAt = (t: string, cur: number) => this.findTok(t, (_, end) => end === cur)
  tokenStartingAt = (t: string, cur: number) => this.findTok(t, (at) => at === cur)
  tokenAround = (t: string, cur: number) => this.findTok(t, (at, end) => cur > at && cur < end)
  expand(text: string, o: Pick<PasteOptions, "wrap">) {
    const chips = this.present(text), cnt: Record<ChipKind, number> = { paste: 0, file: 0, image: 0 }, images: { name: string; mime: string; data: string; path: string }[] = []; let out = text
    for (const c of chips) {
      const n = ++cnt[c.kind], b = c.text ?? ""
      if (c.kind === "image" && c.image) images.push({ name: c.name ?? "image", mime: c.image.mime, data: c.image.data, path: c.path ?? c.name ?? "image" })
      out = out.split(c.token).join(c.kind === "image" ? `[image #${n}: ${c.name ?? "image"}]` : !o.wrap ? b : `<attachment kind="${c.kind}" ${c.kind === "paste" ? `id="${n}"` : `name="${quoteAttr(c.name ?? "file")}"`} lines="${linesOf(b)}">\n${b}${b.endsWith("\n") ? "" : "\n"}</attachment>`)
    }
    return { text: out, images, chips }
  }
}
export const foldedAttachments = (text: string) => [...text.matchAll(/<attachment kind="(paste|file)"((?: [a-z]+="[^"]*")*)>\n[\s\S]*?\n?<\/attachment>/g)].map((m) => { const a = Object.fromEntries([...m[2]!.matchAll(/ ([a-z]+)="([^"]*)"/g)].map((x) => [x[1]!, x[2]!])), kind = m[1] as "paste" | "file", l = a.lines ? ` · ${a.lines} line${a.lines === "1" ? "" : "s"}` : ""; return { kind, label: kind === "paste" ? `[paste #${a.id ?? "?"}${l}]` : `[file ${(a.name ?? "file").replace(/&quot;/g, '"').replace(/&lt;/g, "<").replace(/&amp;/g, "&")}${l}]`, start: m.index!, end: m.index! + m[0].length } })
export const foldAttachments = (text: string) => { let out = "", at = 0; for (const f of foldedAttachments(text)) { out += text.slice(at, f.start) + f.label; at = f.end }; return out + text.slice(at) }
export const chipRow = (c: Chip): ChipRow => { const tag = `[${c.kind} #${c.id}]`, t = c.text ?? ""; return c.kind === "paste" ? { tag, kind: "paste", chip: c.id, detail: `${linesOf(t) > 1 ? `${linesOf(t)} lines` : `${t.length} chars`} · ${firstLine(t)}` } : c.kind === "file" ? { tag, kind: "file", chip: c.id, detail: `${c.name} · ${linesOf(t)} line${linesOf(t) === 1 ? "" : "s"} · ${formatBytes(Buffer.byteLength(t))}` } : c.error ? { tag, kind: "image", error: true, detail: `${c.name} · ${c.error}` } : { tag, kind: "image", detail: `${c.name}${c.image?.width && c.image.height ? ` · ${c.image.width}×${c.image.height}` : ""}${c.image ? ` · ${formatBytes(c.image.size)}` : ""}` } }
export function chipRows(chips: readonly Chip[], previews: readonly AttachmentPreview[], max = maxAttachmentRows): ChipRow[] {
  const rows: ChipRow[] = [...chips.map(chipRow), ...previews.map((i) => ({ tag: "[image]", detail: i.error ? `${i.name} · ${i.error}` : `${i.name}${i.size !== undefined ? ` · ${formatBytes(i.size)}` : ""}`, ...(i.error ? { error: true } : {}) }))]
  if (rows.length <= max) return rows; const hidden = rows.slice(max - 1), hasErr = hidden.some((r) => r.error)
  return [...rows.slice(0, max - 1), { tag: `+${hidden.length} more`, detail: hasErr ? "· one has an error" : "", ...(hasErr ? { error: true } : {}) }]
}

export interface PastedPath { raw: string; path: string }
export type ClipboardPaste = { kind: "image"; mime: string; bytes: Uint8Array } | { kind: "text"; text: string } | { kind: "none"; reason: string }
export const clipboardTypes = ["image/png", "image/jpeg", "image/webp", "image/gif", "text/plain"] as const
export const sshClipboardHint = "The clipboard here belongs to the SSH host, not your machine · text: use your terminal's paste key · images: paste in the WebUI, or run hya --connect on your machine"
export const noClipboardHint = "No system clipboard here (no display server) · text: use your terminal's paste key · images: paste in the WebUI"
export const sshPathHint = (shown: string) => `${shown} is on your machine, not on the SSH host · upload it in the WebUI, or copy it over with scp`
export const inSshSession = (env: Record<string, string | undefined>) => Boolean(env.SSH_CONNECTION || env.SSH_TTY || env.SSH_CLIENT)
export const inside = (p: string, root: string) => { const b = root.replace(/\/+$/, ""); return p === b || p.startsWith(`${b}/`) }

function tokenizeShell(text: string, strictQuote: boolean): { raw: string; word: string }[] | undefined {
  const words: { raw: string; word: string }[] = []; let word = "", raw = "", started = false, quote: "'" | '"' | undefined
  for (let i = 0; i < text.length; i++) {
    const c = text[i]!
    if (quote) { raw += c; if (c === quote) quote = undefined; else if (c === "\\" && quote === '"' && i + 1 < text.length && (!strictQuote || /["\\$`]/.test(text[i + 1]!))) { word += text[++i]; raw += text[i] } else word += c }
    else if (c === "'" || c === '"') { quote = c; raw += c; started = true }
    else if (c === "\\" && i + 1 < text.length) { raw += c + text[i + 1]; word += text[++i]; started = true }
    else if (/\s/.test(c)) { if (started) words.push({ raw, word }); word = raw = ""; started = false }
    else { word += c; raw += c; started = true }
  }
  return strictQuote && quote ? undefined : (started && words.push({ raw, word }), words)
}
export const shellWords = (text: string) => tokenizeShell(text, true), splitCommand = (value: string) => (tokenizeShell(value, false) ?? []).map((w) => w.word)
export const resolvePastedPath = (w: string, home?: string) => w.startsWith("file://") ? (() => { const r = w.slice(7).replace(/^localhost(?=\/)/, ""); try { return decodeURIComponent(r) } catch { return r } })() : home && (w === "~" || w.startsWith("~/")) ? home.replace(/\/+$/, "") + w.slice(1) : w
export const pastedPaths = (text: string, home: string | undefined = process.env.HOME): PastedPath[] | undefined => { const t = text.trim(); if (!t) return undefined; const ws = shellWords(t); return ws?.length && ws.every((x) => /^(?:\/|~\/|~$|\.\.?\/|file:\/\/)/.test(x.word)) ? ws.map((x) => ({ raw: x.raw, path: resolvePastedPath(x.word, home) })) : !/\n/.test(t) && t.startsWith("/") && isImagePath(t) ? [{ raw: t, path: t }] : undefined }
export const sniffImage = (b: Uint8Array) => { const s = (...v: number[]) => v.every((x, i) => b[i] === x); return s(0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a) ? "image/png" : s(0xff, 0xd8, 0xff) ? "image/jpeg" : s(0x47, 0x49, 0x46, 0x38) ? "image/gif" : s(0x52, 0x49, 0x46, 0x46) && b[8] === 0x57 && b[9] === 0x45 && b[10] === 0x42 && b[11] === 0x50 ? "image/webp" : undefined }
export const looksLikeText = (b: Uint8Array) => { if (b.subarray(0, 8192).includes(0)) return false; try { new TextDecoder("utf-8", { fatal: true }).decode(b); return true } catch { return false } }

type BunImage = { metadata(): Promise<{ width: number; height: number; format: string }>; resize(w: number, h?: number, o?: { fit?: "fill" | "inside"; withoutEnlargement?: boolean }): BunImage; png(): BunImage; jpeg(o?: { quality?: number }): BunImage; bytes(): Promise<Uint8Array> }
const toChip = (bytes: Uint8Array, mime: string, sz?: { width: number; height: number }): ChipImage => ({ mime, data: Buffer.from(bytes).toString("base64"), size: bytes.byteLength, ...(sz ? { width: sz.width, height: sz.height } : {}) })
export async function prepareImage(bytes: Uint8Array, options: { resize: boolean }): Promise<{ image?: ChipImage; error?: string }> {
  if (!bytes.byteLength) return { error: "empty image" }
  const mime = sniffImage(bytes), Codec = (Bun as unknown as { Image?: new (input: Uint8Array) => BunImage }).Image
  let size: { width: number; height: number } | undefined; try { if (Codec) size = await new Codec(bytes).metadata() } catch {}
  if (mime && bytes.byteLength <= maxAttachmentBytes) return { image: toChip(bytes, mime, size) }
  if (!options.resize || !Codec) return { error: !mime ? "not a PNG, JPEG, GIF, or WebP image" : "larger than 10 MiB" }
  if (!size) return { error: "not an image this TUI can read" }
  try {
    if (!mime || mime === "image/gif") { const png = await new Codec(bytes).png().bytes(); if (png.byteLength <= maxAttachmentBytes) return { image: toChip(png, "image/png", size) } }
    for (let i = 0, long = Math.min(Math.max(size.width, size.height), 4096); i < 6; i++, long = Math.floor(long * 0.7)) {
      const scaled = await new Codec(bytes).resize(long, long, { fit: "inside", withoutEnlargement: true }).jpeg({ quality: 85 }).bytes()
      if (scaled.byteLength <= maxAttachmentBytes) { const sh = await new Codec(scaled).metadata().catch(() => undefined); return { image: toChip(scaled, "image/jpeg", sh ? { width: sh.width, height: sh.height } : undefined) } }
    }
    return { error: "larger than 10 MiB even when scaled down" }
  } catch (e) { return { error: `could not convert: ${e instanceof Error ? e.message : String(e)}` } }
}

let hostClip: HostClipboardService | undefined
export async function readClipboard(env: Record<string, string | undefined>, read: (types: readonly [string, ...string[]]) => ReturnType<HostClipboardService["read"]> = (types) => (hostClip ??= createHostClipboard({ timeoutMs: 3000 })).read({ preferredTypes: types })): Promise<ClipboardPaste> {
  if (inSshSession(env)) return { kind: "none", reason: sshClipboardHint }
  let res: Awaited<ReturnType<HostClipboardService["read"]>>; try { res = await read(clipboardTypes as unknown as readonly [string, ...string[]]) } catch (e) { return { kind: "none", reason: `Clipboard read failed: ${e instanceof Error ? e.message : String(e)}` } }
  if (res.status === "read") return res.representation.mimeType.startsWith("image/") ? { kind: "image", mime: res.representation.mimeType, bytes: res.representation.bytes } : { kind: "text", text: new TextDecoder().decode(res.representation.bytes) }
  const reasons: Record<string, string> = { empty: "The clipboard is empty", unsupported: noClipboardHint, "timed-out": "The clipboard did not answer in time", "limit-exceeded": "The clipboard content is too large to paste", cancelled: "Clipboard read cancelled" }
  return { kind: "none", reason: res.status === "failed" ? `Clipboard read failed: ${res.error.message}` : (reasons[res.status] ?? "Clipboard read failed") }
}

export interface MentionToken { start: number; end: number; query: string }
export function mentionAt(text: string, cursor: number): MentionToken | undefined {
  let at = cursor - 1; while (at >= 0 && !/\s/.test(text[at]!) && text[at] !== "@") at--
  if (at < 0 || text[at] !== "@" || (at > 0 && !/\s/.test(text[at - 1]!))) return undefined
  const query = text.slice(at + 1, cursor); if (!query) return undefined
  let end = cursor; while (end < text.length && !/\s/.test(text[end]!)) end++; return { start: at, end, query }
}
export const insertMention = (text: string, tok: MentionToken, path: string) => { const rest = text.slice(tok.end), ins = `@${quoteMentionPath(path)}${/^\s/.test(rest) ? "" : " "}`; return { text: text.slice(0, tok.start) + ins + rest, cursor: tok.start + ins.length } }
export const findPattern = (q: string) => `**/*${q}*`
export const rankPaths = (paths: string[], query: string, limit = 8) => { const q = query.toLowerCase(), tier = (p: string) => { const n = (p.split("/").at(-1) ?? p).toLowerCase(); return n.startsWith(q) ? 0 : n.includes(q) ? 1 : 2 }; return [...new Set(paths)].map((p) => ({ p, t: tier(p) })).sort((a, b) => a.t - b.t || a.p.length - b.p.length || (a.p < b.p ? -1 : a.p > b.p ? 1 : 0)).slice(0, limit).map((x) => x.p) }

interface HistoryItem { text: string; key?: string; restore?: () => string }
export interface HistoryPersistence { load(): HistoryItem[]; save(text: string): void; key?(text: string): string }
// Up from a `!` draft walks only `!` entries; Down past the newest entry returns the draft.
export class InputHistory {
  private readonly items: HistoryItem[]; private index: number | undefined; private draft = ""; private shellOnly = false
  constructor(private readonly limit = 200, private readonly persistence?: HistoryPersistence) { this.items = persistence?.load().slice(-limit) ?? [] }
  get navigating() { return this.index !== undefined }
  push(t: string) {
    this.reset(); if (!t.trim()) return
    const key = this.persistence?.key?.(t), last = this.items.at(-1)
    if (last && (key !== undefined || last.key !== undefined ? (last.key ?? last.text) === (key ?? t) : last.text === t)) return
    this.items.push(key !== undefined ? { text: t, key } : { text: t })
    if (this.items.length > this.limit) this.items.splice(0, this.items.length - this.limit)
    this.persistence?.save(t)
  }
  previous(cur: string) {
    if (this.index === undefined) { this.draft = cur; this.shellOnly = isShellInput(cur) }
    for (let i = (this.index ?? this.items.length) - 1; i >= 0; i--) if (this.matches(i)) return this.at(i)
    return undefined
  }
  next() {
    if (this.index === undefined) return undefined
    for (let i = this.index + 1; i < this.items.length; i++) if (this.matches(i)) return this.at(i)
    const d = this.draft; this.reset(); return d
  }
  /** Ends browsing and returns the draft stashed when it began. */
  leave() { const d = this.draft; this.reset(); return d }
  reset() { this.index = undefined; this.draft = ""; this.shellOnly = false }
  private matches(i: number) { return !this.shellOnly || isShellInput(this.items[i]!.text) }
  private at(i: number) { const it = this.items[i]!; this.index = i; if (it.restore) { it.text = it.restore(); delete it.restore }; return it.text }
}

// Prompt history persists per launch directory as JSONL: {"text": string, "chips"?: [{token, kind: "paste"|"file", text, name?, path?}]}.
// Image chips are not saved (their tokens are dropped); paste and file chips are rebuilt on recall.
interface StoredChip { token: string; kind: "paste" | "file"; text: string; name?: string; path?: string }
type HistoryKeyChip = Pick<Chip, "token" | "kind" | "text" | "name" | "path" | "image" | "error">
// Entries larger than historyMaxEntryBytes stay in memory only, so the tail window always holds whole entries.
export const historyTailBytes = 4 * 1024 * 1024, historyMaxEntryBytes = 1024 * 1024
export const promptHistoryPath = (stateDir: string, directory: string) => join(stateDir, "prompt-history", `${new Bun.CryptoHasher("sha256").update(directory).digest("hex").slice(0, 16)}.jsonl`)
const isStoredChip = (c: unknown): c is StoredChip => { const r = c as Record<string, unknown>; return typeof r === "object" && r !== null && typeof r.token === "string" && r.token.length > 0 && (r.kind === "paste" || r.kind === "file") && typeof r.text === "string" && (r.name === undefined || typeof r.name === "string") && (r.path === undefined || typeof r.path === "string") }
const chipTokenPattern = (tokens: Iterable<string>) => new RegExp([...tokens].sort((a, b) => b.length - a.length).map((t) => t.replace(/[.*+?^${}()|[\]\\]/g, "\\$&")).join("|"), "g")
function historyKey(text: string, present: readonly HistoryKeyChip[]): string {
  if (!present.length) return JSON.stringify([text])
  const byToken = new Map(present.map((c) => [c.token, c])), parts: unknown[] = []
  let at = 0
  for (const m of text.matchAll(chipTokenPattern(byToken.keys()))) {
    if (m.index! > at) parts.push(text.slice(at, m.index!))
    const c = byToken.get(m[0]!)!
    parts.push(c.kind === "image"
      ? { kind: c.kind, ...(c.name ? { name: c.name } : {}), ...(c.path ? { path: c.path } : {}), ...(c.image ? { mime: c.image.mime, data: c.image.data } : {}), ...(c.error ? { error: c.error } : {}) }
      : { kind: c.kind, text: c.text ?? "", ...(c.name ? { name: c.name } : {}), ...(c.path ? { path: c.path } : {}) })
    at = m.index! + m[0]!.length
  }
  if (at < text.length) parts.push(text.slice(at))
  return JSON.stringify(parts)
}
function readTail(path: string): string {
  const fd = openSync(path, "r")
  // One byte before the window shows whether its first line starts on a line boundary.
  try {
    const size = fstatSync(fd).size, start = Math.max(0, size - historyTailBytes - 1), buf = Buffer.alloc(size - start)
    let off = 0
    while (off < buf.length) { const n = readSync(fd, buf, off, buf.length - off, start + off); if (n === 0) break; off += n }
    const text = buf.toString("utf8", 0, off)
    if (start === 0) return text
    const nl = text.indexOf("\n")
    return nl < 0 ? "" : text.slice(nl + 1)
  } finally { closeSync(fd) }
}
function appendHistoryRecord(path: string, record: string): void {
  const dir = dirname(path)
  mkdirSync(dir, { recursive: true, mode: 0o700 })
  if (process.platform !== "win32" && (statSync(dir).mode & 0o777) !== 0o700) chmodSync(dir, 0o700)
  const fd = openSync(path, fsConstants.O_APPEND | fsConstants.O_CREAT | fsConstants.O_WRONLY, 0o600)
  try {
    if (process.platform !== "win32" && (fstatSync(fd).mode & 0o777) !== 0o600) fchmodSync(fd, 0o600)
    const buf = Buffer.from(record, "utf8")
    for (let off = 0; off < buf.length;) off += writeSync(fd, buf, off, buf.length - off)
  } finally { closeSync(fd) }
}
export function fileHistory(path: string, chips: ChipTable, onError: (message: string) => void): HistoryPersistence {
  // One pass, so a fresh token that equals a not-yet-replaced stored token is never rewritten.
  const restore = (text: string, stored: StoredChip[]) => {
    const byToken = new Map(stored.map((c) => [c.token, c])), fresh = new Map<string, string>()
    return text.replace(chipTokenPattern(byToken.keys()), (tok) => { let t = fresh.get(tok); if (t === undefined) { const c = byToken.get(tok)!; t = (c.kind === "file" ? chips.addFile(c.path ?? c.name ?? "file", c.text) : chips.addPaste(c.text)).token; fresh.set(tok, t) }; return t })
  }
  return {
    key: (text) => historyKey(text, chips.present(text)),
    load() {
      let raw: string
      try { raw = readTail(path) } catch (e) { if ((e as NodeJS.ErrnoException).code !== "ENOENT") onError(`Prompt history not loaded from ${path}: ${e instanceof Error ? e.message : String(e)}`); return [] }
      const items: HistoryItem[] = []
      for (const line of raw.split("\n")) {
        if (!line.trim()) continue
        let r: unknown; try { r = JSON.parse(line) } catch { continue }
        const rec = r as { text?: unknown; chips?: unknown }; if (typeof rec !== "object" || rec === null || typeof rec.text !== "string") continue
        const text = rec.text, stored = Array.isArray(rec.chips) ? rec.chips.filter(isStoredChip) : [], key = historyKey(text, stored)
        items.push(stored.length ? { text, key, restore: () => restore(text, stored) } : { text, key })
      }
      return items
    },
    save(text) {
      const stored: StoredChip[] = []; let out = text
      for (const c of chips.present(text)) { if (c.kind === "image") out = out.split(c.token).join(""); else stored.push({ token: c.token, kind: c.kind, text: historyEntry(c.text ?? ""), ...(c.name ? { name: c.name } : {}), ...(c.path ? { path: c.path } : {}) }) }
      // Leading newline isolates this record if a prior crash left a truncated tail without a trailing newline.
      const record = `\n${JSON.stringify(stored.length ? { text: out, chips: stored } : { text: out })}\n`
      if (!out.trim() || Buffer.byteLength(record) > historyMaxEntryBytes) return
      try { appendHistoryRecord(path, record) }
      catch (e) { onError(`Prompt history not saved to ${path}: ${e instanceof Error ? e.message : String(e)}`) }
    },
  }
}

export interface EditTextOptions { env: Record<string, string | undefined>; suspend(): void; resume(): void; spawn?(argv: string[]): Promise<number> }
export const editorCommand = (env: Record<string, string | undefined>) => { for (const k of ["VISUAL", "EDITOR"]) { const w = splitCommand(env[k] ?? ""); if (w.length) return w } return ["vi"] }
async function runEditor(file: string, opts: EditTextOptions): Promise<{ ok: true } | { ok: false; error: string }> {
  const argv = editorCommand(opts.env), name = basename(argv[0]!); opts.suspend(); let status: number
  try { status = await (opts.spawn ?? ((a) => Bun.spawn(a, { stdin: "inherit", stdout: "inherit", stderr: "inherit" }).exited))([...argv, file]) }
  catch (e) { const code = (e as NodeJS.ErrnoException).code; return { ok: false, error: code === "ENOENT" || /ENOENT|no such file/i.test(String(e)) ? `Editor ${name} not found` : `Editor ${name} failed: ${e instanceof Error ? e.message : String(e)}` } }
  finally { opts.resume() }
  return status === 0 ? { ok: true } : { ok: false, error: `Editor ${name} exited with status ${status}` }
}
export async function editText(text: string, opts: EditTextOptions): Promise<{ ok: true; text: string } | { ok: false; error: string }> {
  const dir = mkdtempSync(join(tmpdir(), "hya-prompt-")), file = join(dir, "prompt.md")
  try { writeFileSync(file, text); const r = await runEditor(file, opts); if (!r.ok) return r; let ed = readFileSync(file, "utf8"); if (!text.endsWith("\n") && ed.endsWith("\n")) ed = ed.slice(0, ed.endsWith("\r\n") ? -2 : -1); return { ok: true, text: ed } }
  catch (e) { return { ok: false, error: `Editor failed: ${e instanceof Error ? e.message : String(e)}` } } finally { rmSync(dir, { recursive: true, force: true }) }
}
export const editFile = (path: string, opts: EditTextOptions) => runEditor(path, opts)

export const escapeAction = ({ menuOpen, running, inputEmpty, childView = false, prompt = false, subagentsWorking = false }: { menuOpen: boolean; running: boolean; subagentsWorking?: boolean; inputEmpty: boolean; childView?: boolean; prompt?: boolean }): "closeMenu" | "declinePrompt" | "returnToParent" | "cancelTurn" | "clearInput" | "none" => menuOpen ? "closeMenu" : prompt && inputEmpty ? "declinePrompt" : childView ? "returnToParent" : running ? "cancelTurn" : !inputEmpty ? "clearInput" : subagentsWorking ? "cancelTurn" : "none"
export function createQuitGuard({ windowMs = quitWindowMs, now = Date.now }: { windowMs?: number; now?: () => number } = {}) {
  let armedAt: number | undefined; const armed = () => armedAt !== undefined && now() - armedAt <= windowMs
  return { press: (empty: boolean): "clear" | "hint" | "quit" => armed() ? (armedAt = undefined, "quit") : (armedAt = now(), empty ? "hint" : "clear"), armed, disarm: () => { armedAt = undefined } }
}
export const isShellInput = (t: string) => t.trimStart().startsWith("!"), shellCommand = (t: string) => { const s = t.trim(); return s.startsWith("!") ? s.slice(1).trim() : undefined }

export type VimMode = "insert" | "normal"
export interface VimRegister { text: string; linewise: boolean }
export interface VimState { readonly mode: VimMode; readonly count: string; readonly operator?: "d" | "c" | "y"; readonly operatorCount: string; readonly prefix?: "g"; readonly want?: number; readonly register?: VimRegister; readonly pending: string }
export interface VimBuffer { text: string; cursor: number }
export type VimResult = { type: "pass" } | { type: "handled"; state: VimState; edit?: VimBuffer; cursor?: number; command?: "undo" | "redo" | "submit" }
export const initialVimState = (): VimState => ({ mode: "insert", count: "", operatorCount: "", pending: "" })

const ls = (t: string, p: number) => p <= 0 ? 0 : t.lastIndexOf("\n", p - 1) + 1, le = (t: string, p: number) => { const e = t.indexOf("\n", p); return e < 0 ? t.length : e }, lc = (t: string, p: number) => Math.max(ls(t, p), moveGraphemes(t, le(t, p), -1))
const clampN = (t: string, p: number) => {
  const at = graphemeSteps(t).start(Math.max(0, p))
  return Math.min(at, lc(t, at))
}
const fnb = (t: string, p: number) => { let i = ls(t, p); const e = le(t, p); while (i < e && (t[i] === " " || t[i] === "\t")) i++; return clampN(t, i) }
const lIdx = (t: string, p: number) => { let n = 0; for (let i = t.indexOf("\n"); i >= 0 && i < p; i = t.indexOf("\n", i + 1)) n++; return n }, lCnt = (t: string) => lIdx(t, t.length) + 1
const lOff = (t: string, line: number) => { let p = 0; for (let i = 0; i < line; i++) { const n = t.indexOf("\n", p); if (n < 0) break; p = n + 1 }; return p }
const cls = (c?: string) => c === undefined || /\s/.test(c) ? 0 : /\w/.test(c) ? 1 : 2
function wFwd(t: string, p: number) {
  const { next } = graphemeSteps(t), k = cls(t[p])
  if (k > 0) while (p < t.length && cls(t[p]) === k) p = next(p)
  while (p < t.length && cls(t[p]) === 0) p = next(p)
  return p
}
function wEnd(t: string, p: number) {
  const { next, previous } = graphemeSteps(t)
  let i = next(p)
  while (i < t.length && cls(t[i]) === 0) i = next(i)
  if (i >= t.length) return previous(t.length)
  const k = cls(t[i])
  for (let j = next(i); j < t.length && cls(t[j]) === k; j = next(j)) i = j
  return i
}
function wBack(t: string, p: number) {
  const { previous } = graphemeSteps(t)
  let i = previous(p)
  while (i > 0 && cls(t[i]) === 0) i = previous(i)
  const k = cls(t[i])
  while (i > 0 && cls(t[previous(i)]) === k) i = previous(i)
  return i
}
const rep = (n: number, from: number, step: (p: number) => number) => { let p = from; for (let i = 0; i < n; i++) p = step(p); return p }
const vert = (t: string, p: number, d: number, want: number) => { const s = lOff(t, Math.max(0, Math.min(lCnt(t) - 1, lIdx(t, p) + d))); return graphemeSteps(t).start(Math.min(s + want, lc(t, s))) }
type MotionKey = "h" | "l" | "w" | "b" | "e" | "0" | "^" | "$" | "j" | "k"
const motions = new Set<string>(["h", "l", "w", "b", "e", "0", "^", "$", "j", "k"])
const mTarget = (t: string, p: number, k: MotionKey, n: number, op: boolean) => k === "h" ? Math.max(ls(t, p), moveGraphemes(t, p, -n)) : k === "l" ? Math.min(op ? le(t, p) : lc(t, p), moveGraphemes(t, p, n)) : k === "w" ? rep(n, p, (a) => wFwd(t, a)) : k === "b" ? rep(n, p, (a) => wBack(t, a)) : k === "e" ? rep(n, p, (a) => wEnd(t, a)) : k === "0" ? ls(t, p) : k === "^" ? fnb(t, p) : k === "$" ? lc(t, lOff(t, lIdx(t, p) + n - 1)) : vert(t, p, k === "j" ? n : -n, p - ls(t, p))
const vDone = (s: VimState, ex: { edit?: VimBuffer; cursor?: number; command?: "undo" | "redo" | "submit"; mode?: VimMode; register?: VimRegister; want?: number } = {}): VimResult => { const { operator: _o, prefix: _p, want: _w, ...rest } = s; return { type: "handled", state: { ...rest, count: "", operatorCount: "", pending: "", ...(ex.mode ? { mode: ex.mode } : {}), ...(ex.register ? { register: ex.register } : {}), ...(ex.want !== undefined ? { want: ex.want } : {}) }, ...(ex.edit ? { edit: ex.edit } : {}), ...(ex.cursor !== undefined ? { cursor: ex.cursor } : {}), ...(ex.command ? { command: ex.command } : {}) } }
const vWait = (s: VimState): VimResult => ({ type: "handled", state: { ...s, pending: `${s.operatorCount}${s.operator ?? ""}${s.count}${s.prefix ?? ""}` } })
const vSplice = (t: string, from: number, to: number, ins: string, cursor: number, mode: VimMode): VimBuffer => { const next = t.slice(0, from) + ins + t.slice(to); return { text: next, cursor: mode === "normal" ? clampN(next, cursor) : Math.max(0, Math.min(cursor, next.length)) } }
function vLinewise(s: VimState, { text, cursor }: VimBuffer, op: "d" | "c" | "y", count: number, lastLine?: number): VimResult {
  const here = lIdx(text, cursor), other = lastLine ?? Math.min(lCnt(text) - 1, here + count - 1), first = Math.min(here, other), last = Math.max(here, other), start = lOff(text, first), end = le(text, lOff(text, last)), register: VimRegister = { text: text.slice(start, end), linewise: true }
  if (op === "y") return vDone(s, { register, cursor: first === here ? cursor : vert(text, cursor, first - here, cursor - ls(text, cursor)) })
  if (op === "c") return vDone(s, { register, mode: "insert", edit: vSplice(text, start, end, "", start, "insert") })
  const from = end < text.length ? start : start > 0 ? start - 1 : 0, to = end < text.length ? end + 1 : end, next = text.slice(0, from) + text.slice(to)
  return vDone(s, { register, edit: { text: next, cursor: fnb(next, lOff(next, Math.min(first, lCnt(next) - 1))) } })
}
function vApplyOp(s: VimState, buf: VimBuffer, op: "d" | "c" | "y", key: MotionKey, count: number): VimResult {
  const { text, cursor } = buf; if (key === "j" || key === "k") return vLinewise(s, buf, op, count, lIdx(text, mTarget(text, cursor, key, count, true)))
  const motion: MotionKey = op === "c" && key === "w" && cls(text[cursor]) !== 0 ? "e" : key, target = mTarget(text, cursor, motion, count, true)
  let from = Math.min(cursor, target), to = Math.max(cursor, target)
  if (motion === "e") to = moveGraphemes(text, to, 1); if (motion === "$") to = le(text, target)
  if (motion === "w") { const lb = text.lastIndexOf("\n", to - 1); if (lb >= cursor && text.slice(lb, to).trim() === "") to = lb }
  if (from === to) return vDone(s); const register: VimRegister = { text: text.slice(from, to), linewise: false }
  return op === "y" ? vDone(s, { register, cursor: clampN(text, from) }) : op === "c" ? vDone(s, { register, mode: "insert", edit: vSplice(text, from, to, "", from, "insert") }) : vDone(s, { register, edit: vSplice(text, Math.max(0, from), to, "", Math.max(0, from), "normal") })
}
function vPut(s: VimState, { text, cursor }: VimBuffer, before: boolean, count: number): VimResult {
  const reg = s.register; if (!reg || (!reg.text && !reg.linewise)) return vDone(s)
  if (reg.linewise) { const blk = Array.from({ length: count }, () => reg.text).join("\n"), at = before ? ls(text, cursor) : le(text, cursor), next = before ? text.slice(0, at) + blk + "\n" + text.slice(at) : text.slice(0, at) + "\n" + blk + text.slice(at); return vDone(s, { edit: { text: next, cursor: fnb(next, before ? at : at + 1) } }) }
  const blk = reg.text.repeat(count), at = before || le(text, cursor) === cursor ? cursor : moveGraphemes(text, cursor, 1); return vDone(s, { edit: { text: text.slice(0, at) + blk + text.slice(at), cursor: at + moveGraphemes(blk, blk.length, -1) } })
}
export function vimKey(state: VimState, buf: VimBuffer, key: KeyLike): VimResult {
  const { text, cursor } = buf, esc = key.name === "escape" && !key.ctrl && !key.meta && !key.shift
  if (state.mode === "insert") return esc ? vDone(state, { mode: "normal", cursor: clampN(text, cursor > ls(text, cursor) ? moveGraphemes(text, cursor, -1) : cursor) }) : { type: "pass" }
  if (esc) return state.pending || state.operator || state.prefix || state.count ? vDone(state) : { type: "pass" }
  if (key.ctrl && !key.meta && key.name === "r") return vDone(state, { command: "redo" })
  if (key.name === "return" || key.name === "kpenter") return vDone(state, { command: "submit" })
  const ch = !key.ctrl && !key.meta ? (key.sequence.length === 1 && key.sequence >= " " && key.sequence !== "\x7f" ? key.sequence : key.name === "backspace" ? "h" : key.name === "delete" ? "x" : undefined) : undefined
  if (!ch) return { type: "pass" }
  if (/[0-9]/.test(ch) && (ch !== "0" || state.count !== "")) return vWait({ ...state, count: `${state.count}${ch}`.slice(0, 4) })
  const count = Math.max(1, Number(state.operatorCount || "1") * Number(state.count || "1")), counted = state.operatorCount !== "" || state.count !== ""
  if (state.prefix === "g") return ch === "g" && !state.operator ? vDone(state, { cursor: fnb(text, lOff(text, Math.min(counted ? count - 1 : 0, lCnt(text) - 1))) }) : vDone(state)
  if (state.operator) return ch === state.operator ? vLinewise(state, buf, state.operator, count) : motions.has(ch) ? vApplyOp(state, buf, state.operator, ch as MotionKey, count) : vDone(state)
  if (motions.has(ch)) return ch === "j" || ch === "k" ? (() => { const want = state.want ?? cursor - ls(text, cursor); return vDone(state, { cursor: vert(text, cursor, ch === "j" ? count : -count, want), want }) })() : vDone(state, { cursor: clampN(text, mTarget(text, cursor, ch as MotionKey, count, false)) })
  if (ch === "g") return vWait({ ...state, prefix: "g" })
  if (ch === "G") return vDone(state, { cursor: fnb(text, lOff(text, Math.min(counted ? count - 1 : lCnt(text) - 1, lCnt(text) - 1))) })
  if (ch === "d" || ch === "c" || ch === "y") return vWait({ ...state, operator: ch, operatorCount: state.count, count: "" })
  if (ch === "i" || ch === "a" || ch === "I" || ch === "A") return vDone(state, { mode: "insert", cursor: ch === "i" ? cursor : ch === "a" ? (cursor < le(text, cursor) ? moveGraphemes(text, cursor, 1) : cursor) : ch === "I" ? fnb(text, cursor) : le(text, cursor) })
  if (ch === "o" || ch === "O") { const at = ch === "o" ? le(text, cursor) : ls(text, cursor); return vDone(state, { mode: "insert", edit: vSplice(text, at, at, "\n", ch === "o" ? at + 1 : at, "insert") }) }
  if (ch === "x") { const end = Math.min(le(text, cursor), moveGraphemes(text, cursor, count)); return end <= cursor ? vDone(state) : vDone(state, { register: { text: text.slice(cursor, end), linewise: false }, edit: vSplice(text, cursor, end, "", cursor, "normal") }) }
  if (ch === "s") return vApplyOp(state, buf, "c", "l", count); if (ch === "S") return vLinewise(state, buf, "c", count)
  if (ch === "D" || ch === "C") return vApplyOp(state, buf, ch === "D" ? "d" : "c", "$", count)
  if (ch === "p" || ch === "P") return vPut(state, buf, ch === "P", count)
  return ch === "u" ? vDone(state, { command: "undo" }) : vDone(state)
}
