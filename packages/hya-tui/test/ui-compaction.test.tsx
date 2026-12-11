import { expect, test } from "bun:test"
import { renderApp } from "./support/appHarness"

test("the activity area shows live compaction and clears at the end of compaction or the turn", async () => {
  const app = await renderApp()
  try {
    const sid = app.store.state.selected!.id
    const progress = (active: boolean, manual = false) => app.backend.emitSession(sid, {
      seq: "0", compactionProgress: { active, manual },
    })
    const indicator = "Compacting context…"
    expect(app.frame()).not.toContain(indicator)
    progress(true, true)
    await app.waitForText(indicator)
    // Proto JSON may omit the default value of active.
    app.backend.emitSession(sid, { seq: "0", compactionProgress: { manual: true } })
    await app.waitForGone(indicator)

    progress(true)
    await app.waitForText(indicator)
    app.backend.emitSession(sid, { messageStarted: { message: "interrupted", role: "ROLE_ASSISTANT" } })
    app.backend.emitSession(sid, { messageFinished: { message: "interrupted", finish: "FINISH_REASON_CANCELLED" } })
    await app.waitForGone(indicator)
  } finally {
    await app.dispose()
  }
})

for (const command of ["/compact", "/summarize"]) {
  test(`${command} posts to CompactSession and refreshes messages`, async () => {
    const app = await renderApp({ seed: {
      onRequest(method, path, _body, backend) {
        if (method !== "POST" || !path.endsWith("/compact")) return
        const sid = backend.sessions[0]!.id
        backend.messages.set(sid, [{ id: "new", role: "ROLE_ASSISTANT", parts: [{ id: "new_text", text: { text: "Fresh projected message" } }] }])
        // Do not emit CompactionApplied: this refresh must come from the command.
        return Response.json({ strategy: "rewrite" })
      },
    } })
    try {
      const sid = app.store.state.selected!.id
      await app.submit(command)
      await app.waitForText("Fresh projected message")
      expect(app.backend.calls.filter((c) => c.method === "POST" && c.path.startsWith(`/v2/sessions/${sid}/`)).map((c) => c.path)).toEqual([`/v2/sessions/${sid}/compact`])
    } finally {
      await app.dispose()
    }
  })
}

test("a failed CompactSession clears manual progress without a stream end frame", async () => {
  const response = Promise.withResolvers<Response>()
  const app = await renderApp({ seed: {
    onRequest(method, path, _body, backend) {
      if (method !== "POST" || !path.endsWith("/compact")) return
      backend.emitSession(backend.sessions[0]!.id, { seq: "0", compactionProgress: { active: true, manual: true } })
      return response.promise
    },
  } })
  const failure = () => Response.json({ error: { code: "internal", message: "Compaction failed" } }, { status: 500 })
  try {
    await app.submit("/compact")
    await app.waitForText("Compacting context…")
    response.resolve(failure())
    await app.waitForGone("Compacting context…")
    await app.waitForText("Compaction failed")
  } finally {
    response.resolve(failure())
    await app.dispose()
  }
})
