import { expect, test } from "bun:test"
import type { ApprovalScope, Interaction, PermissionGroupMember, SessionGrant } from "../src/client"
import { renderApp } from "./support/appHarness"

const session = {
  id: "hysec_group", agent: "hya-main", workdir: "/workspace", projectId: "prj_work",
  model: { providerId: "fake", modelId: "model" },
}

const members: PermissionGroupMember[] = ["one", "one", "two", "three", "four", "five", "six"].map((subject, index) => ({
  id: `member_${index}`,
  action: "read",
  resource: `/outside/${subject}.txt`,
  tool: "read",
}))

const scopes: ApprovalScope[] = ["APPROVAL_SCOPE_STEP", "APPROVAL_SCOPE_TURN", "APPROVAL_SCOPE_SESSION", "APPROVAL_SCOPE_ALWAYS"]

function group(index: number, effect = "irreversible", always = true): Interaction {
  const sampleMembers = members.slice(0, 3).map((member) => effect === "external_directory"
    ? { ...member, action: effect, resource: "/outside/*", input: { path: member.resource } }
    : member)
  return {
    id: `group_${index}`, session: session.id, type: "INTERACTION_TYPE_PERMISSION", title: "read",
    group: {
      groupKey: "test-group", groupPattern: "/outside/*", effectClass: effect, memberCount: members.length,
      sampleMembers, availableScopes: always ? scopes : scopes.slice(0, 3),
    },
  }
}

test("group renders at wide and 80-column widths and pages subjects with Space and x", async () => {
  const app = await renderApp({
    width: 132, height: 40,
    seed: {
      sessions: [session], interactions: [group(1)],
      onRequest(method, path) {
        if (method !== "GET" || !path.startsWith("/v2/interactions/group_1/members?")) return
        const params = new URLSearchParams(path.split("?")[1])
        expect(params.get("page.limit")).toBe("5")
        return params.get("page.cursor") === "page-2"
          ? Response.json({ members: members.slice(5) })
          : Response.json({ members: members.slice(0, 5), page: { hasMore: true, nextCursor: "page-2" } })
      },
    },
  })
  try {
    await app.waitForText("read · 7 calls")
    await app.waitForText("[irreversible]")
    await app.waitForText("/outside/*")
    await app.waitForText("/outside/two.txt")
    expect(app.lines().filter((line) => line.includes("/outside/one.txt"))).toHaveLength(1)
    await app.resize(80, 24)
    await app.waitForText("▸ 1  Allow for this step")
    await app.waitForText("6  Review individually")
    await app.waitForText("Space subjects · x next")
    await app.press(" ")
    await app.waitForText("Members 1–5 of 7")
    await app.waitForText("/outside/four.txt")
    await app.press("x")
    await app.waitForText("Members 6–7 of 7")
    await app.waitForText("/outside/six.txt")
    await app.press(" ")
    await app.waitForText("Sample subjects")
    await app.waitForGone("/outside/six.txt")
    expect(app.backend.calls.filter((call) => call.path.includes("/members?"))).toHaveLength(2)
  } finally {
    await app.dispose()
  }
})

test("group keeps fixed digits 1–6 and starts each high-risk prompt on step", async () => {
  const replies: Array<{ id: string; body: unknown }> = []
  const app = await renderApp({
    seed: {
      sessions: [session],
      interactions: [
        ...Array.from({ length: 6 }, (_, index) => group(index)),
        group(6, "network_external", false),
        group(7, "external_directory", false),
        group(8),
      ],
      onRespond(id, body) { replies.push({ id, body }) },
    },
  })
  const answer = async (key: string, index: number, decision: string, scope?: ApprovalScope) => {
    await app.press(key)
    await app.waitFor(() => replies.length === index + 1, `response to group_${index}`)
    expect(replies[index]).toEqual({
      id: `group_${index}`,
      body: { permissionGroup: { decision: `PERMISSION_GROUP_DECISION_${decision}`, ...(scope ? { scope } : {}) } },
    })
  }
  try {
    await app.waitForText("▸ 1  Allow for this step")
    for (const [index, scope] of scopes.entries()) await answer(String(index + 1), index, "ALLOW", scope)
    await answer("5", 4, "DENY_GROUP")
    await answer("6", 5, "SPLIT_INDIVIDUAL")
    await app.waitForText("[network_external]")
    await app.waitForText("▸ 1  Allow for this step")
    expect(app.find("Always allow")).toBeNull()
    await app.press("4")
    expect(replies).toHaveLength(6)
    await app.waitForText("5  Deny group")
    await answer("RETURN", 6, "ALLOW", scopes[0])

    await app.waitForText("[external_directory]")
    await app.waitForText("/outside/one.txt")
    await app.waitForText("/outside/two.txt")
    await app.waitForText("▸ 1  Allow for this step")
    await app.press("j")
    await app.waitForText("▸ 2  Allow for this turn")
    await app.press("ARROW_DOWN")
    await app.waitForText("▸ 3  Allow for this session")
    await app.press("k")
    await app.waitForText("▸ 2  Allow for this turn")
    await app.press("ARROW_UP")
    await app.waitForText("▸ 1  Allow for this step")
    await answer("ESCAPE", 7, "DENY_GROUP")
    await app.waitForText("[irreversible]")
    await app.waitForText("▸ 1  Allow for this step")
    await answer("RETURN", 8, "ALLOW", scopes[0])
  } finally {
    await app.dispose()
  }
})

test("/rules lists and immediately revokes active grants and updates live", async () => {
  const step: SessionGrant = {
    id: "step", session: session.id, scope: "APPROVAL_SCOPE_STEP", toolOrEffect: "read", pattern: "/outside/*", remainingBudget: 3,
  }
  const turn: SessionGrant = { ...step, id: "turn", scope: "APPROVAL_SCOPE_TURN", pattern: "/turn/*", remainingBudget: 1 }
  const sessionGrant: SessionGrant = { ...step, id: "session", scope: "APPROVAL_SCOPE_SESSION", pattern: "/session/*", remainingBudget: undefined }
  let grants = [step, turn]
  const app = await renderApp({
    width: 80, height: 24,
    seed: {
      sessions: [session],
      savedRules: [{ id: "saved", permission: "RULE_PERMISSION_ALLOW", tool: "read", pattern: "/saved/*" }],
      onRequest(method, path) {
        const url = new URL(path, "http://example.test")
        if (!url.pathname.startsWith("/v2/permissions/grants")) return
        expect(url.searchParams.get("session")).toBe(session.id)
        if (method === "GET") return Response.json({ grants })
        expect(method).toBe("DELETE")
        expect(url.pathname).toBe("/v2/permissions/grants/step")
        grants = grants.filter((grant) => grant.id !== step.id)
        return Response.json({ revoked: true })
      },
    },
  })
  try {
    await app.submit("/rules")
    await app.waitForText("read(/saved/*)")
    await app.waitForText("step · 3 left · read(/outside/*)")
    await app.press("/")
    await app.type("step")
    await app.press("RETURN")
    await app.waitForText("▸ step · 3 left")
    await app.press("ESCAPE")
    await app.waitForText("turn · 1 left · read(/turn/*)")
    grants = [...grants, sessionGrant]
    app.backend.emitGlobal({ session: session.id, sessionGrantChanged: { change: "SESSION_GRANT_CHANGE_CREATED", grant: sessionGrant } })
    await app.waitForText("session · unlimited · read(/session/*)")
    grants = grants.map((grant) => grant.id === step.id ? { ...step, remainingBudget: 2 } : grant)
    app.backend.emitGlobal({ session: session.id, sessionGrantChanged: { change: "SESSION_GRANT_CHANGE_UPDATED", grant: grants[0] } })
    await app.waitForText("▸ step · 2 left")
    await app.press("d")
    await app.waitForText("Revoked grant")
    await app.waitForGone("read(/outside/*)")
    grants = grants.filter((grant) => grant.id !== turn.id)
    app.backend.emitGlobal({ session: session.id, sessionGrantChanged: { change: "SESSION_GRANT_CHANGE_EXHAUSTED", grant: turn } })
    await app.waitForGone("read(/turn/*)")
    await app.waitForText("1 saved rules · 1 active grants")
    expect(app.backend.calls.filter((call) => call.method === "DELETE")).toHaveLength(1)
  } finally {
    await app.dispose()
  }
})

test("long approval details can be scrolled at 80 columns with all decisions visible", async () => {
  const ask = group(1, "process_exec")
  const prefix = "nested-directory/".repeat(18)
  const subject = (id: number, suffix: string): PermissionGroupMember => ({
    id: `long_${id}`, action: "bash", tool: "bash", resource: `bash /outside/${prefix}${suffix}`,
  })
  const sample = [subject(0, "sample-target.sh")]
  const expanded = [...sample, subject(1, "second-target.sh"), subject(2, "third-target.sh")]
  ask.group = {
    ...ask.group!,
    groupPattern: `bash /outside/${prefix}normalized-pattern-suffix *`,
    memberCount: expanded.length,
    sampleMembers: sample,
  }
  const app = await renderApp({
    width: 80, height: 24,
    seed: {
      sessions: [session], interactions: [ask],
      onRequest(method, path) {
        if (method === "GET" && path.startsWith("/v2/interactions/group_1/members?")) return Response.json({ members: expanded })
      },
    },
  })
  const assertChoices = () => {
    for (const label of ["1  Allow for this step", "2  Allow for this turn", "3  Allow for this session",
      "4  Always allow", "5  Deny group", "6  Review individually"]) expect(app.frame()).toContain(label)
  }
  const scrollTo = async (text: string) => {
    for (let i = 0; i < 20 && !app.find(text); i++) {
      await app.press("\x1b[6~")
      assertChoices()
    }
    await app.waitForText(text)
  }
  try {
    await app.waitForText("bash · 3 calls")
    await app.waitForText("PgUp/Dn details")
    assertChoices()
    expect(app.frame()).not.toContain("normalized-pattern-suffix *")
    await scrollTo("normalized-pattern-suffix *")
    await scrollTo("sample-target.sh")
    await app.press(" ")
    await scrollTo("Members 1–3 of 3")
    await scrollTo("second-target.sh")
    await scrollTo("third-target.sh")
    await app.press("\x1b[5~")
    await app.waitForGone("third-target.sh")
    assertChoices()
    await app.press("ESCAPE")
    await app.waitForGone("Review individually")
    expect(app.backend.calls.find((call) => call.path.endsWith("/respond"))?.body).toEqual({
      permissionGroup: { decision: "PERMISSION_GROUP_DECISION_DENY_GROUP" },
    })
  } finally {
    await app.dispose()
  }
})
