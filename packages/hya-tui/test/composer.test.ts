import { afterEach, describe, expect, test } from "bun:test"
import { appendFileSync, chmodSync, mkdirSync, mkdtempSync, readFileSync, rmSync, statSync, writeFileSync } from "node:fs"
import { tmpdir } from "node:os"
import { dirname, join } from "node:path"
import { attachmentLabel, attachmentName, chipRow, chipRows, ChipTable, createQuitGuard, defaultPasteOptions, editorCommand, editText, escapeAction, fileHistory, historyMaxEntryBytes, historyTailBytes, promptHistoryPath, exceedsTurnBudget, findPattern, firstLine, foldAttachments, foldedAttachments, foldsPaste, formatBytes, imageMentionPaths, initialVimState, InputHistory, insertMention, isImagePath, isShellInput, looksLikeText, mentionAt, mentionPaths, mimeForPath, pastedImagePath, pastedPaths, prepareImage, quoteMentionPath, rankPaths, sanitizePaste, shellWords, sniffImage, spacedImageMentions, validateAttachmentBytes, vimKey } from "../src/composer/input"
import { graphemeSteps, limitGraphemes } from "../src/composer/text"
import { promptHistoryStateDir } from "../src/app/run"
import { hyaProfileStateDir } from "../src/paths"
import type { KeyLike } from "../src/keys"

const dirs: string[] = []
afterEach(() => { for (const d of dirs.splice(0)) rmSync(d, { recursive: true, force: true }) })
const tempDir = () => { const d = mkdtempSync(join(tmpdir(), "hya-tui-cmp-")); dirs.push(d); return d }
const k = (name: string, opts: Partial<KeyLike> = {}): KeyLike => ({ name, ctrl: false, meta: false, shift: false, sequence: name.length === 1 ? name : "", ...opts })

describe("Paste chips, folding, and attachments", () => {
  test("ChipTable creates paste, file, and image chips, expands tokens, and extracts images", () => {
    const t = new ChipTable()
    const p = t.addPaste("line1\nline2\nline3\nline4\nline5")
    expect(p.token).toContain("[paste #1")
    const f = t.addFile("src/app.ts", "const x = 1\n")
    expect(f.token).toContain("[file #2")
    const img = t.addImage("shot.png", { mime: "image/png", data: "AAAA", size: 4 })
    expect(img.token).toContain("[image #3")
    const draft = `check ${p.token} and ${f.token} and ${img.token}`
    expect(t.present(draft)).toHaveLength(3)
    expect(chipRow(p).tag).toBe("[paste #1]")
    expect(chipRows(t.present(draft), [])).toHaveLength(3)
    const built = t.expand(draft, { wrap: true })
    expect(built.text).toContain("line1\nline2")
    expect(built.text).toContain("const x = 1")
    expect(built.images).toHaveLength(1)
    expect(built.images[0]?.name).toBe("shot.png")
    expect(t.tokenStartingAt(draft, draft.indexOf(p.token))?.chip.id).toBe(p.id)
  })

  test("paste folding, sanitization, and attachment folding", () => {
    expect(sanitizePaste("a\r\nb\x1b[31m\x00c")).toBe("a\nbc")
    expect(firstLine("\n  hello world  \nsecond")).toBe("hello world")
    expect(foldsPaste("short", defaultPasteOptions)).toBe(false)
    expect(foldsPaste("1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n11", defaultPasteOptions)).toBe(true)
    const msg = 'see\n<attachment kind="paste" id="1" lines="2">\na\nb\n</attachment>\n<attachment kind="file" name="a.ts" lines="1">\nx\n</attachment>'
    expect(foldedAttachments(msg)).toHaveLength(2)
    expect(foldAttachments(msg)).toContain("[paste #1 · 2 lines]")
    expect(foldAttachments(msg)).toContain("[file a.ts · 1 line]")
  })

  test("attachment helpers, mentions, budget validation, and image sniffing", async () => {
    expect(mimeForPath("a.PNG")).toBe("image/png")
    expect(isImagePath("photo.webp")).toBe(true)
    expect(isImagePath("notes.md")).toBe(false)
    expect(attachmentName("/a/b/c.png")).toBe("c.png")
    expect(quoteMentionPath("a b.ts")).toBe('"a b.ts"')
    expect(formatBytes(1536)).toBe("2 KB")
    expect(validateAttachmentBytes("a.png", 1024)).toBeUndefined()
    expect(validateAttachmentBytes("a.png", 50 * 1024 * 1024)).toBeDefined()
    expect(exceedsTurnBudget([5_000_000], 20_000_000)).toBe(true)
    expect(attachmentLabel({ name: "a.png", size: 12 })).toContain("a.png")
    expect(mentionPaths('look at @src/a.ts and @"dir/b c.png"')).toEqual(["src/a.ts", "dir/b c.png"])
    expect(imageMentionPaths('look at @src/a.ts and @"dir/b c.png"')).toEqual(["dir/b c.png"])
    expect(spacedImageMentions("@my photo.png")[0]?.path).toBe("my photo.png")
    const png = new Uint8Array([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0, 0])
    expect(sniffImage(png)).toBe("image/png")
    expect(looksLikeText(new TextEncoder().encode("hello world\n"))).toBe(true)
    expect(looksLikeText(new Uint8Array([0, 1, 2, 3]))).toBe(false)
    const prep = await prepareImage(png, { resize: false })
    expect(prep.image?.mime).toBe("image/png")
  })

  test("shellWords, pastedPaths, and pastedImagePath resolve dropped files", () => {
    const d = tempDir(), img = join(d, "pic.png"), txt = join(d, "note.txt")
    writeFileSync(img, new Uint8Array([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]))
    writeFileSync(txt, "hi")
    expect(shellWords(`'a b' "c d" e\\ f`)?.map((w) => w.word)).toEqual(["a b", "c d", "e f"])
    expect(pastedImagePath(img)).toBe(img)
    expect(pastedPaths(`"${img}" "${txt}"`, d)?.map((p) => p.path)).toEqual([img, txt])
    expect(pastedPaths("plain prose sentence", d)).toBeUndefined()
  })

  test("file mention completion ranks paths and inserts quoted mentions", () => {
    expect(mentionAt("open @src/ap", 12)).toEqual({ start: 5, end: 12, query: "src/ap" })
    expect(mentionAt("foo@bar.com", 11)).toBeUndefined()
    expect(insertMention("open @src/ap now", { start: 5, end: 12, query: "src/ap" }, "src/app.ts")).toEqual({
      text: "open @src/app.ts now",
      cursor: 16,
    })
    expect(findPattern("foo")).toBe("**/*foo*")
    expect(rankPaths(["z/foo.ts", "foo.ts", "a/b/foo.ts"], "foo")[0]).toBe("foo.ts")
  })
})

describe("History, editor, escape, quit guard, and Vim mode", () => {
  test("InputHistory navigates up/down and preserves live draft", () => {
    const h = new InputHistory()
    h.push("first"); h.push("second"); h.push("second")
    expect(h.previous("draft")).toBe("second")
    expect(h.previous("second")).toBe("first")
    expect(h.previous("first")).toBeUndefined()
    expect(h.next()).toBe("second")
    expect(h.next()).toBe("draft")
    expect(h.next()).toBeUndefined()
  })

  test("InputHistory from a ! draft walks only shell entries and returns the draft", () => {
    const h = new InputHistory()
    for (const t of ["!ls", "explain", "!git status", "fix it"]) h.push(t)
    expect(h.previous("!")).toBe("!git status")
    expect(h.previous("!git status")).toBe("!ls")
    expect(h.previous("!ls")).toBeUndefined()
    expect(h.next()).toBe("!git status")
    expect(h.next()).toBe("!")
    expect(h.previous("")).toBe("fix it")
  })

  test("fileHistory persists per directory, rebuilds same-size/colliding paste and updated file chips, deduplicates repeats, and drops images", () => {
    const dir = tempDir(), path = promptHistoryPath(dir, "/work/a"), chips = new ChipTable(), errors: string[] = []
    expect(promptHistoryPath(dir, "/work/b")).not.toBe(path)
    const paste = chips.addPaste("line 1\nline 2"), image = chips.addImage("shot.png", { mime: "image/png", data: "AA==", size: 1 })
    const first = new InputHistory(200, fileHistory(path, chips, (e) => errors.push(e)))
    first.push("first"); first.push(`see ${paste.token} and ${image.token}`); first.push(image.token)
    expect(readFileSync(path, "utf8").split("\n").filter(Boolean).map((l) => JSON.parse(l).text)).toEqual(["first", `see ${paste.token} and `])
    const fresh = new ChipTable(), second = new InputHistory(200, fileHistory(path, fresh, (e) => errors.push(e)))
    second.push("this run")
    expect(second.previous("")).toBe("this run")
    const recalled = second.previous("this run")!, rebuilt = fresh.present(recalled)
    expect(rebuilt.map((c) => [c.kind, c.text])).toEqual([["paste", "line 1\nline 2"]])
    expect(recalled).toBe(`see ${rebuilt[0]!.token} and `)
    expect(second.previous(recalled)).toBe("first")

    // Same-size and token-colliding paste chips + updated file chips across restarts
    const chipPath = promptHistoryPath(dir, "/work/chips")
    const c1 = new ChipTable(), pA = c1.addPaste("AAAAA"), pB = c1.addPaste("BBBBB"), f1 = c1.addFile("src/app.ts", "export const v = 1\n")
    const h1 = new InputHistory(200, fileHistory(chipPath, c1, (e) => errors.push(e)))
    h1.push(`x ${pA.token} y ${pB.token} z ${pA.token}`)
    h1.push(pA.token)
    h1.push(`check ${f1.token}`)

    const c2 = new ChipTable(), h2 = new InputHistory(200, fileHistory(chipPath, c2, (e) => errors.push(e)))
    const pC = c2.addPaste("CCCCC"), f2 = c2.addFile("src/app.ts", "export const v = 2\n")
    h2.push(pC.token)
    h2.push(`check ${f2.token}`)
    expect(readFileSync(chipPath, "utf8").split("\n").filter(Boolean)).toHaveLength(5)

    // Identical paste content (even with shifted #N token) and plain-text repeats deduplicate across restarts
    const c3 = new ChipTable(); c3.addPaste("unrelated")
    const h3 = new InputHistory(200, fileHistory(chipPath, c3, (e) => errors.push(e)))
    const rFile2 = h3.previous("")!, rPasteC = h3.previous(rFile2)!, rFile1 = h3.previous(rPasteC)!, rPasteA = h3.previous(rFile1)!, rMixed = h3.previous(rPasteA)!
    expect(c3.expand(rFile2, { wrap: false }).text).toBe("check export const v = 2\n")
    expect(c3.expand(rPasteC, { wrap: false }).text).toBe("CCCCC")
    expect(c3.expand(rFile1, { wrap: false }).text).toBe("check export const v = 1\n")
    expect(c3.expand(rPasteA, { wrap: false }).text).toBe("AAAAA")
    expect(c3.expand(rMixed, { wrap: false }).text).toBe("x AAAAA y BBBBB z AAAAA")
    h3.push("plain repeat")
    const h4 = new InputHistory(200, fileHistory(chipPath, new ChipTable(), (e) => errors.push(e)))
    h4.push("plain repeat")
    expect(readFileSync(chipPath, "utf8").split("\n").filter(Boolean)).toHaveLength(6)
    expect(errors).toEqual([])
  })

  test("fileHistory reads only the tail window, keeps exact-boundary first lines, skips malformed entries, and recovers after an unterminated corrupt tail", () => {
    const dir = tempDir(), errors: string[] = []
    const tailPath = promptHistoryPath(dir, "/work/tail"), chips = new ChipTable()
    new InputHistory(200, fileHistory(tailPath, chips, (e) => errors.push(e))).push("old")
    appendFileSync(tailPath, `${JSON.stringify({ text: "x".repeat(historyTailBytes) })}\nnot json\n{"text":7}\n${JSON.stringify({ text: "kept", chips: [{ token: "[bad]", kind: "image" }] })}\n`)
    const tailHist = new InputHistory(200, fileHistory(tailPath, chips, (e) => errors.push(e)))
    expect(tailHist.previous("")).toBe("kept")
    expect(tailHist.previous("kept")).toBeUndefined()

    const boundaryPath = promptHistoryPath(dir, "/work/boundary"), firstLineJson = `${JSON.stringify({ text: "first in window" })}\n`
    mkdirSync(dirname(boundaryPath), { recursive: true })
    writeFileSync(boundaryPath, `${JSON.stringify({ text: "before window" })}\n${firstLineJson}${JSON.stringify({ text: "y".repeat(historyTailBytes - firstLineJson.length - 12) })}\n`)
    const boundaryHist = new InputHistory(200, fileHistory(boundaryPath, new ChipTable(), (e) => errors.push(e)))
    boundaryHist.previous("")
    expect(boundaryHist.previous("")).toBe("first in window")
    expect(boundaryHist.previous("")).toBeUndefined()

    const corruptPath = promptHistoryPath(dir, "/work/corrupt")
    writeFileSync(corruptPath, '{"text":')
    const writer = new InputHistory(200, fileHistory(corruptPath, new ChipTable(), (e) => errors.push(e)))
    writer.push("first valid"); writer.push("second valid"); writer.push("third valid")
    const bounded = new InputHistory(2, fileHistory(corruptPath, new ChipTable(), (e) => errors.push(e)))
    expect(bounded.previous("")).toBe("third valid")
    expect(bounded.previous("third valid")).toBe("second valid")
    expect(bounded.previous("second valid")).toBeUndefined()
    expect(errors).toEqual([])
  })

  test("fileHistory keeps relay links and oversized entries off disk and enforces 0700/0600 permissions", () => {
    const dir = tempDir(), path = promptHistoryPath(dir, "/work"), chips = new ChipTable(), errors: string[] = []
    const h = new InputHistory(200, fileHistory(path, chips, (e) => errors.push(e)))
    h.push("kept")
    h.push(chips.addPaste("config\nhya://relay.example/room#topsecret\nend").token)
    h.push(chips.addPaste("x".repeat(historyMaxEntryBytes)).token)
    const disk = readFileSync(path, "utf8")
    expect(disk).not.toContain("topsecret")
    expect(disk.split("\n").filter(Boolean)).toHaveLength(2)
    expect(h.previous("")).toStartWith("[paste #2")

    if (process.platform !== "win32") {
      expect(statSync(path).mode & 0o777).toBe(0o600)
      const loosePath = promptHistoryPath(tempDir(), "/work"), parent = dirname(loosePath)
      mkdirSync(parent, { recursive: true, mode: 0o755 }); chmodSync(parent, 0o755)
      writeFileSync(loosePath, `${JSON.stringify({ text: "restored" })}\n`, { mode: 0o644 }); chmodSync(loosePath, 0o644)
      const tightened = new InputHistory(200, fileHistory(loosePath, new ChipTable(), (e) => errors.push(e)))
      tightened.push("after tighten")
      expect(statSync(parent).mode & 0o777).toBe(0o700)
      expect(statSync(loosePath).mode & 0o777).toBe(0o600)
      expect(tightened.previous("")).toBe("after tighten")
      expect(tightened.previous("after tighten")).toBe("restored")
    }
    expect(errors).toEqual([])
  })

  test("fileHistory preserves entries appended by two independent instances", () => {
    const dir = tempDir(), path = promptHistoryPath(dir, "/work"), errors: string[] = []
    const a = new InputHistory(200, fileHistory(path, new ChipTable(), (e) => errors.push(e)))
    const b = new InputHistory(200, fileHistory(path, new ChipTable(), (e) => errors.push(e)))
    a.push("from a 1"); b.push("from b 1"); a.push("from a 2"); b.push("from b 2")
    expect(a.previous("")).toBe("from a 2")
    expect(a.previous("from a 2")).toBe("from a 1")
    expect(a.previous("from a 1")).toBeUndefined()

    const reloaded = new InputHistory(200, fileHistory(path, new ChipTable(), (e) => errors.push(e)))
    expect(reloaded.previous("")).toBe("from b 2")
    expect(reloaded.previous("from b 2")).toBe("from a 2")
    expect(reloaded.previous("from a 2")).toBe("from b 1")
    expect(reloaded.previous("from b 1")).toBe("from a 1")
    expect(reloaded.previous("from a 1")).toBeUndefined()
    expect(errors).toEqual([])
  })

  test("promptHistoryStateDir isolates default and non-default profile history for the same working directory", () => {
    const home = tempDir(), workdir = "/work/shared-repo", errors: string[] = []
    const defaultEnv = { HYA_HOME: home }, autoEnv = { HYA_HOME: home, HYA_PROFILE: "auto" }, launcherAutoEnv = { HYA_HOME: home, HYA_STATE_PROFILE: "auto" }
    const defaultStateDir = promptHistoryStateDir(defaultEnv), autoStateDir = promptHistoryStateDir(autoEnv)
    expect(defaultStateDir).toBe(join(home, "state"))
    expect(defaultStateDir).toBe(hyaProfileStateDir(defaultEnv))
    expect(autoStateDir).toBe(join(home, "state", "profiles", "auto"))
    expect(autoStateDir).toBe(hyaProfileStateDir(autoEnv))
    expect(promptHistoryStateDir(launcherAutoEnv)).toBe(autoStateDir)

    const defaultPath = promptHistoryPath(defaultStateDir, workdir)
    const autoPath = promptHistoryPath(autoStateDir, workdir)
    expect(dirname(defaultPath)).toBe(join(home, "state", "prompt-history"))
    expect(dirname(autoPath)).toBe(join(home, "state", "profiles", "auto", "prompt-history"))
    expect(defaultPath).not.toBe(autoPath)

    const defaultChips = new ChipTable(), defaultFile = defaultChips.addFile("secret.txt", "default-only-secret")
    new InputHistory(200, fileHistory(defaultPath, defaultChips, (e) => errors.push(e))).push(`default prompt ${defaultFile.token}`)
    const autoChips = new ChipTable(), autoFile = autoChips.addFile("secret.txt", "auto-only-secret")
    new InputHistory(200, fileHistory(autoPath, autoChips, (e) => errors.push(e))).push(`auto prompt ${autoFile.token}`)

    // Reloading each profile across restarts recalls only that profile's history and chip contents.
    const reloadedDefaultChips = new ChipTable()
    const reloadedDefault = new InputHistory(200, fileHistory(promptHistoryPath(promptHistoryStateDir({ HYA_HOME: home, HYA_PROFILE: "default" }), workdir), reloadedDefaultChips, (e) => errors.push(e)))
    const defaultRecalled = reloadedDefault.previous("")!
    expect(reloadedDefaultChips.expand(defaultRecalled, { wrap: false }).text).toBe("default prompt default-only-secret")
    expect(reloadedDefault.previous(defaultRecalled)).toBeUndefined()

    // Also verify config.toml `profile = "auto"` resolves to the same non-default profile path.
    mkdirSync(join(home, "config"), { recursive: true })
    writeFileSync(join(home, "config", "config.toml"), 'profile = "auto"\n')
    const reloadedAutoChips = new ChipTable()
    const reloadedAuto = new InputHistory(200, fileHistory(promptHistoryPath(promptHistoryStateDir({ HYA_HOME: home }), workdir), reloadedAutoChips, (e) => errors.push(e)))
    const autoRecalled = reloadedAuto.previous("")!
    expect(reloadedAutoChips.expand(autoRecalled, { wrap: false }).text).toBe("auto prompt auto-only-secret")
    expect(reloadedAuto.previous(autoRecalled)).toBeUndefined()
    expect(errors).toEqual([])
  })

  test("editorCommand and editText invoke external editor cleanly", async () => {
    expect(editorCommand({ VISUAL: "code --wait" })).toEqual(["code", "--wait"])
    expect(editorCommand({ EDITOR: "nano" })).toEqual(["nano"])
    expect(editorCommand({})).toEqual(["vi"])
    let suspended = 0, resumed = 0
    const res = await editText("before", {
      env: { EDITOR: "fake-ed" },
      suspend: () => { suspended++ },
      resume: () => { resumed++ },
      spawn: async (argv) => { writeFileSync(argv.at(-1)!, "after\n"); return 0 },
    })
    expect(res).toEqual({ ok: true, text: "after" })
    expect(suspended).toBe(1)
    expect(resumed).toBe(1)
  })

  test("escapeAction, isShellInput, and createQuitGuard enforce priority and double-press window", () => {
    expect(isShellInput("!ls -la")).toBe(true)
    expect(isShellInput("hello")).toBe(false)
    expect(escapeAction({ menuOpen: true, running: true, inputEmpty: true, childView: true, prompt: true })).toBe("closeMenu")
    expect(escapeAction({ menuOpen: false, running: true, inputEmpty: true, childView: false, prompt: true })).toBe("declinePrompt")
    expect(escapeAction({ menuOpen: false, running: true, inputEmpty: false, childView: true, prompt: false })).toBe("returnToParent")
    expect(escapeAction({ menuOpen: false, running: true, inputEmpty: false, childView: false, prompt: false })).toBe("cancelTurn")
    expect(escapeAction({ menuOpen: false, running: false, inputEmpty: false, childView: false, prompt: false })).toBe("clearInput")
    expect(escapeAction({ menuOpen: false, running: false, inputEmpty: true, childView: false, prompt: false })).toBe("none")
    let now = 1000
    const q = createQuitGuard({ windowMs: 2000, now: () => now })
    expect(q.press(false)).toBe("clear")
    now = 1500
    expect(q.press(true)).toBe("quit")
    now = 5000
    expect(q.press(true)).toBe("hint")
  })

  test("grapheme boundaries agree on both halves of consecutive surrogate pairs", () => {
    const text = "中🌕👩🏽‍💻é"
    const { start, previous, next } = graphemeSteps(text)
    for (const at of [1, 2]) expect(start(at)).toBe(1)
    for (let at = 3; at < 10; at++) {
      expect(start(at)).toBe(3)
      expect(next(at)).toBe(10)
      expect(limitGraphemes(text, at)).toBe("中🌕")
    }
    expect(previous(10)).toBe(3)
    expect(previous(3)).toBe(1)
  })

  test("vim motions, deletion and put preserve whole graphemes", () => {
    const emoji = "👩🏽‍💻", text = "中" + emoji + "é"
    let buf = { text, cursor: text.length }, state = initialVimState()
    const run = (name: string) => {
      const r = vimKey(state, buf, k(name))
      if (r.type !== "handled") throw new Error("unhandled " + name)
      state = r.state
      buf = r.edit ?? { ...buf, cursor: r.cursor ?? buf.cursor }
    }
    run("escape")
    expect(buf.cursor).toBe(1 + emoji.length)
    run("h")
    expect(buf.cursor).toBe(1)
    run("x")
    expect(buf.text).toBe("中é")
    run("P")
    expect(buf).toEqual({ text, cursor: 1 })
    run("l"); run("x")
    expect(buf.text).toBe("中" + emoji)
  })

  test("vimKey handles insert/normal switching, motions, operators, counts, and put", () => {
    let text = "hello world", cursor = 0, st = initialVimState()
    const run = (key: KeyLike) => {
      const r = vimKey(st, { text, cursor }, key)
      if (r.type === "handled") {
        st = r.state
        if (r.edit) { text = r.edit.text; cursor = r.edit.cursor }
        else if (r.cursor !== undefined) cursor = r.cursor
      }
      return r
    }
    expect(run(k("escape")).type).toBe("handled")
    expect(st.mode).toBe("normal")
    run(k("w"))
    expect(cursor).toBe(6)
    run(k("d")); run(k("w"))
    expect(text).toBe("hello ")
    run(k("p"))
    expect(text).toContain("world")
    run(k("0")); run(k("x"))
    expect(text.startsWith("ello")).toBe(true)
    run(k("i"))
    expect(st.mode).toBe("insert")
    expect(run(k("a")).type).toBe("pass")
  })
})
