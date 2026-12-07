import { afterEach, describe, expect, test } from "bun:test"
import { appendFileSync, chmodSync, mkdirSync, mkdtempSync, readFileSync, rmSync, statSync, writeFileSync } from "node:fs"
import { tmpdir } from "node:os"
import { dirname, join } from "node:path"
import { attachmentLabel, attachmentName, chipRow, chipRows, ChipTable, createQuitGuard, defaultPasteOptions, editorCommand, editText, escapeAction, fileHistory, historyMaxEntryBytes, historyTailBytes, promptHistoryPath, exceedsTurnBudget, findPattern, firstLine, foldAttachments, foldedAttachments, foldsPaste, formatBytes, imageMentionPaths, initialVimState, InputHistory, insertMention, isImagePath, isShellInput, looksLikeText, mentionAt, mentionPaths, mimeForPath, pastedImagePath, pastedPaths, prepareImage, quoteMentionPath, rankPaths, sanitizePaste, shellWords, sniffImage, spacedImageMentions, validateAttachmentBytes, vimKey } from "../src/composer/input"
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

  test("fileHistory persists prompts per directory, rebuilds paste chips, and drops images", () => {
    const dir = tempDir(), path = promptHistoryPath(dir, "/work/a"), chips = new ChipTable(), errors: string[] = []
    expect(promptHistoryPath(dir, "/work/b")).not.toBe(path)
    const paste = chips.addPaste("line 1\nline 2"), image = chips.addImage("shot.png", { mime: "image/png", data: "AA==", size: 1 })
    const first = new InputHistory(200, fileHistory(path, chips, (e) => errors.push(e)))
    first.push("first"); first.push(`see ${paste.token} and ${image.token}`); first.push(image.token)
    expect(statSync(path).mode & 0o777).toBe(0o600)
    expect(readFileSync(path, "utf8").split("\n").filter(Boolean).map((l) => JSON.parse(l).text)).toEqual(["first", `see ${paste.token} and `])
    const fresh = new ChipTable(), second = new InputHistory(200, fileHistory(path, fresh, (e) => errors.push(e)))
    second.push("this run")
    expect(second.previous("")).toBe("this run")
    const recalled = second.previous("this run")!, rebuilt = fresh.present(recalled)
    expect(rebuilt.map((c) => [c.kind, c.text])).toEqual([["paste", "line 1\nline 2"]])
    expect(recalled).toBe(`see ${rebuilt[0]!.token} and `)
    expect(second.previous(recalled)).toBe("first")
    expect(errors).toEqual([])
  })

  test("fileHistory rebuilds same-size paste chips without mixing them up", () => {
    const dir = tempDir(), path = promptHistoryPath(dir, "/work"), saved = new ChipTable(), a = saved.addPaste("AAAAA"), b = saved.addPaste("BBBBB")
    new InputHistory(200, fileHistory(path, saved, () => undefined)).push(`x ${a.token} y ${b.token} z ${a.token}`)
    const live = new ChipTable(); live.addPaste("other")
    const h = new InputHistory(200, fileHistory(path, live, () => undefined))
    expect(live.expand(h.previous("")!, { wrap: false }).text).toBe("x AAAAA y BBBBB z AAAAA")
  })

  test("fileHistory keeps relay links and oversized entries off disk", () => {
    const dir = tempDir(), path = promptHistoryPath(dir, "/work"), chips = new ChipTable()
    const h = new InputHistory(200, fileHistory(path, chips, () => undefined))
    h.push("kept"); h.push(chips.addPaste("config\nhya://relay.example/room#topsecret\nend").token); h.push(chips.addPaste("x".repeat(historyMaxEntryBytes)).token)
    const disk = readFileSync(path, "utf8")
    expect(disk).not.toContain("topsecret"); expect(disk.split("\n").filter(Boolean)).toHaveLength(2)
    expect(h.previous("")).toStartWith("[paste #2")
  })

  test("fileHistory reads only the file tail and skips malformed lines", () => {
    const dir = tempDir(), path = promptHistoryPath(dir, "/work"), chips = new ChipTable()
    new InputHistory(200, fileHistory(path, chips, () => undefined)).push("old")
    appendFileSync(path, `${JSON.stringify({ text: "x".repeat(historyTailBytes) })}\nnot json\n{"text":7}\n${JSON.stringify({ text: "kept", chips: [{ token: "[bad]", kind: "image" }] })}\n`)
    const h = new InputHistory(200, fileHistory(path, chips, () => undefined))
    expect(h.previous("")).toBe("kept")
    expect(h.previous("kept")).toBeUndefined()
  })

  test("fileHistory keeps a whole first line that starts exactly at the tail window", () => {
    const dir = tempDir(), path = promptHistoryPath(dir, "/work"), first = `${JSON.stringify({ text: "first in window" })}\n`
    mkdirSync(dirname(path), { recursive: true }); writeFileSync(path, `${JSON.stringify({ text: "before window" })}\n${first}${JSON.stringify({ text: "y".repeat(historyTailBytes - first.length - 12) })}\n`)
    const h = new InputHistory(200, fileHistory(path, new ChipTable(), () => undefined))
    h.previous(""); expect(h.previous("")).toBe("first in window"); expect(h.previous("")).toBeUndefined()
  })

  test("fileHistory does not drop different paste chips with colliding tokens across restarts", () => {
    const dir = tempDir(), path = promptHistoryPath(dir, "/work"), errors: string[] = []
    const chips1 = new ChipTable(), p1 = chips1.addPaste("AAAAA")
    new InputHistory(200, fileHistory(path, chips1, (e) => errors.push(e))).push(p1.token)

    const chips2 = new ChipTable(), h2 = new InputHistory(200, fileHistory(path, chips2, (e) => errors.push(e)))
    const p2 = chips2.addPaste("BBBBB")
    expect(p2.token).toBe(p1.token)
    h2.push(p2.token)
    expect(readFileSync(path, "utf8").split("\n").filter(Boolean)).toHaveLength(2)

    const first = h2.previous("")!, second = h2.previous(first)!
    expect(chips2.expand(first, { wrap: false }).text).toBe("BBBBB")
    expect(chips2.expand(second, { wrap: false }).text).toBe("AAAAA")
    expect(h2.previous(second)).toBeUndefined()

    const chips3 = new ChipTable(), h3 = new InputHistory(200, fileHistory(path, chips3, (e) => errors.push(e)))
    // Identical paste content across restart (even with a different #N token) still deduplicates cleanly.
    chips3.addPaste("unrelated")
    const dup = chips3.addPaste("BBBBB")
    h3.push(dup.token)
    expect(readFileSync(path, "utf8").split("\n").filter(Boolean)).toHaveLength(2)
    const r1 = h3.previous("")!, r2 = h3.previous(r1)!
    expect(chips3.expand(r1, { wrap: false }).text).toBe("BBBBB")
    expect(chips3.expand(r2, { wrap: false }).text).toBe("AAAAA")
    // Genuine identical plain-text repeats still deduplicate across restarts.
    h3.push("plain repeat")
    const h4 = new InputHistory(200, fileHistory(path, new ChipTable(), (e) => errors.push(e)))
    h4.push("plain repeat")
    expect(readFileSync(path, "utf8").split("\n").filter(Boolean)).toHaveLength(3)
    expect(h4.previous("")).toBe("plain repeat")
    expect(errors).toEqual([])
  })

  test("fileHistory does not drop updated file chips with the same path across restarts", () => {
    const dir = tempDir(), path = promptHistoryPath(dir, "/work"), errors: string[] = []
    const chips1 = new ChipTable(), f1 = chips1.addFile("src/app.ts", "export const v = 1\n")
    new InputHistory(200, fileHistory(path, chips1, (e) => errors.push(e))).push(`check ${f1.token}`)

    const chips2 = new ChipTable(), h2 = new InputHistory(200, fileHistory(path, chips2, (e) => errors.push(e)))
    const f2 = chips2.addFile("src/app.ts", "export const v = 2\n")
    expect(f2.token).toBe(f1.token)
    h2.push(`check ${f2.token}`)
    expect(readFileSync(path, "utf8").split("\n").filter(Boolean)).toHaveLength(2)

    const latest = h2.previous("")!, older = h2.previous(latest)!
    expect(chips2.expand(latest, { wrap: false }).text).toBe("check export const v = 2\n")
    expect(chips2.expand(older, { wrap: false }).text).toBe("check export const v = 1\n")

    const chips3 = new ChipTable(), h3 = new InputHistory(200, fileHistory(path, chips3, (e) => errors.push(e)))
    expect(chips3.expand(h3.previous("")!, { wrap: false }).text).toBe("check export const v = 2\n")
    expect(chips3.expand(h3.previous("")!, { wrap: false }).text).toBe("check export const v = 1\n")
    expect(errors).toEqual([])
  })

  test("fileHistory recovers entries written after an unterminated corrupt tail without blank-line drift", () => {
    const dir = tempDir(), path = promptHistoryPath(dir, "/work"), errors: string[] = []
    mkdirSync(dirname(path), { recursive: true })
    writeFileSync(path, '{"text":')

    const writer = new InputHistory(200, fileHistory(path, new ChipTable(), (e) => errors.push(e)))
    writer.push("first valid")
    writer.push("second valid")

    const reloaded = new InputHistory(200, fileHistory(path, new ChipTable(), (e) => errors.push(e)))
    expect(reloaded.previous("")).toBe("second valid")
    expect(reloaded.previous("second valid")).toBe("first valid")
    expect(reloaded.previous("first valid")).toBeUndefined()

    // Blank separator lines must not consume entries from the history limit.
    writer.push("third valid")
    const bounded = new InputHistory(2, fileHistory(path, new ChipTable(), (e) => errors.push(e)))
    expect(bounded.previous("")).toBe("third valid")
    expect(bounded.previous("third valid")).toBe("second valid")
    expect(bounded.previous("second valid")).toBeUndefined()
    expect(errors).toEqual([])
  })

  test.skipIf(process.platform === "win32")("fileHistory tightens loose permissions on pre-existing history file and directory", () => {
    const dir = tempDir(), path = promptHistoryPath(dir, "/work"), parent = dirname(path), errors: string[] = []
    mkdirSync(parent, { recursive: true, mode: 0o755 }); chmodSync(parent, 0o755)
    writeFileSync(path, `${JSON.stringify({ text: "restored" })}\n`, { mode: 0o644 }); chmodSync(path, 0o644)
    expect(statSync(parent).mode & 0o777).toBe(0o755)
    expect(statSync(path).mode & 0o777).toBe(0o644)

    const h = new InputHistory(200, fileHistory(path, new ChipTable(), (e) => errors.push(e)))
    h.push("after tighten")
    expect(statSync(parent).mode & 0o777).toBe(0o700)
    expect(statSync(path).mode & 0o777).toBe(0o600)
    expect(h.previous("")).toBe("after tighten")
    expect(h.previous("after tighten")).toBe("restored")
    expect(errors).toEqual([])
  })

  test("fileHistory preserves entries appended by two independent instances", () => {
    const dir = tempDir(), path = promptHistoryPath(dir, "/work"), errors: string[] = []
    const a = new InputHistory(200, fileHistory(path, new ChipTable(), (e) => errors.push(e)))
    const b = new InputHistory(200, fileHistory(path, new ChipTable(), (e) => errors.push(e)))
    a.push("from a 1")
    b.push("from b 1")
    a.push("from a 2")
    b.push("from b 2")

    // Open instances keep independent in-memory lists and do not live-sync.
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
