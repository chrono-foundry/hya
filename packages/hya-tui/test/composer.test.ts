import { afterEach, describe, expect, test } from "bun:test"
import { mkdtempSync, rmSync, writeFileSync } from "node:fs"
import { tmpdir } from "node:os"
import { join } from "node:path"
import { attachmentLabel, attachmentName, chipRow, chipRows, ChipTable, createQuitGuard, defaultPasteOptions, editorCommand, editText, escapeAction, exceedsTurnBudget, findPattern, firstLine, foldAttachments, foldedAttachments, foldsPaste, formatBytes, imageMentionPaths, initialVimState, InputHistory, insertMention, isImagePath, isShellInput, looksLikeText, mentionAt, mentionPaths, mimeForPath, pastedImagePath, pastedPaths, prepareImage, quoteMentionPath, rankPaths, sanitizePaste, shellWords, sniffImage, spacedImageMentions, validateAttachmentBytes, vimKey } from "../src/composer/input"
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
