import { afterEach, describe, expect, test } from "bun:test"
import { renderApp, type RenderedApp } from "./support/appHarness"

let app: RenderedApp | undefined
afterEach(async () => { await app?.dispose(); app = undefined })

async function runCmd(rendered: RenderedApp, text: string) {
  rendered.controller.ui.command?.open(text)
  await rendered.render()
  await rendered.press("RETURN")
  await rendered.waitForGone("Commands")
}

describe("UI ListDetail views (all 7 views)", () => {
  test("Providers view (/key): lists providers, opens detail models, and opens add-provider form", async () => {
    app = await renderApp({
      seed: {
        sessions: [{ id: "s1", agent: "hya-main", workdir: "/workspace", projectId: "prj_work", model: { providerId: "fake", modelId: "model" } }],
      },
    })
    await runCmd(app, "/key")
    await app.waitForText("Providers")
    expect(app.frame()).toContain("fake")
    await app.press("a")
    await app.waitForText("Add provider")
    await app.press("ESCAPE")
    await app.press("RETURN")
    await app.waitForText("Providers › fake")
    await app.press("ESCAPE")
    await app.press("ESCAPE")
    await app.waitForGone("Providers")
  })

  test("MCP view (/mcp): lists servers, opens tools detail, and closes with Esc", async () => {
    app = await renderApp({
      seed: {
        mcpServers: [{ name: "docs", state: "MCP_SERVER_STATE_CONNECTED", tools: ["mcp__docs__search", "mcp__docs__fetch"] }],
        sessions: [{ id: "s1", agent: "hya-main", workdir: "/workspace", projectId: "prj_work", model: { providerId: "fake", modelId: "model" } }],
      },
    })
    await runCmd(app, "/mcp")
    await app.waitForText("MCP servers")
    expect(app.frame()).toContain("docs")
    await app.press("RETURN")
    await app.waitForText("MCP › docs")
    expect(app.frame()).toContain("search")
    await app.press("ESCAPE")
    await app.press("ESCAPE")
    await app.waitForGone("MCP servers")
  })

  test("Skills view (/skills): lists skills, opens body detail, and inserts /skill:<name> via u", async () => {
    app = await renderApp({
      seed: {
        skills: [{ name: "review", description: "Code review checklist", source: "workspace", location: "/workspace/.hya/skills/review/SKILL.md", content: "# Review\nCheck tests first." }],
        sessions: [{ id: "s1", agent: "hya-main", workdir: "/workspace", projectId: "prj_work", model: { providerId: "fake", modelId: "model" } }],
      },
    })
    await runCmd(app, "/skills")
    await app.waitForText("Skills")
    expect(app.frame()).toContain("review")
    await app.press("RETURN")
    await app.waitForText("Check tests first.")
    await app.press("u")
    await app.waitForGone("Skills › review")
    expect(app.frame()).toContain("/skill:review")
  })

  test("Bundles view (/bundles): lists bundles, shows details, and opens install popup", async () => {
    app = await renderApp({
      seed: {
        bundles: [{ id: "hya/demo", version: "1.2.3", scope: "user", state: "active", enabled: true, removable: true, description: "Demo bundle" }],
        sessions: [{ id: "s1", agent: "hya-main", workdir: "/workspace", projectId: "prj_work", model: { providerId: "fake", modelId: "model" } }],
      },
    })
    await runCmd(app, "/bundles")
    await app.waitForText("Bundles")
    expect(app.frame()).toContain("hya/demo")
    await app.press("i")
    await app.waitForText(".hyabundle")
    await app.press("ESCAPE")
    await app.press("RETURN")
    await app.waitForText("Demo bundle")
    await app.press("ESCAPE")
    await app.press("ESCAPE")
    await app.waitForGone("1 bundle")
  })

  test("Agents view (/agent): lists agents and highlights current session agent", async () => {
    app = await renderApp({
      seed: {
        agents: [{ name: "hya-main", description: "Primary agent" }, { name: "explore", description: "Explorer" }],
        sessions: [{ id: "s1", agent: "hya-main", workdir: "/workspace", projectId: "prj_work", model: { providerId: "fake", modelId: "model" } }],
      },
    })
    await runCmd(app, "/agent")
    await app.waitForText("Agents")
    expect(app.frame()).toContain("hya-main")
    await app.press("ESCAPE")
    await app.waitForGone("Agents")
  })

  test("Rules view (/rules): lists saved rules and shows delete confirmation", async () => {
    app = await renderApp({
      seed: {
        savedRules: [{ id: "r1", permission: "RULE_PERMISSION_ALLOW", tool: "bash", pattern: "git status", timeCreated: new Date().toISOString() }],
        sessions: [{ id: "s1", agent: "hya-main", workdir: "/workspace", projectId: "prj_work", model: { providerId: "fake", modelId: "model" } }],
      },
    })
    await runCmd(app, "/rules")
    await app.waitForText("Saved Rules")
    expect(app.frame()).toContain("git status")
    await app.press("d")
    await app.waitForText("Enter confirms")
    await app.press("ESCAPE")
    await app.press("ESCAPE")
    await app.waitForGone("Saved Rules")
  })

  test("Diff view (/diff): splits multi-file git diff and navigates between files", async () => {
    app = await renderApp({
      seed: {
        diff: [
          "diff --git a/src/one.ts b/src/one.ts",
          "--- a/src/one.ts",
          "+++ b/src/one.ts",
          "@@ -1 +1 @@",
          "-beforeOne",
          "+afterOne",
          "diff --git a/src/two.ts b/src/two.ts",
          "--- a/src/two.ts",
          "+++ b/src/two.ts",
          "@@ -1 +1 @@",
          "-beforeTwo",
          "+afterTwo",
        ].join("\n"),
        sessions: [{ id: "s1", agent: "hya-main", workdir: "/workspace", projectId: "prj_work", model: { providerId: "fake", modelId: "model" } }],
      },
    })
    await runCmd(app, "/diff")
    await app.waitForText("src/one.ts")
    expect(app.frame()).toContain("afterOne")
    expect(app.frame()).toContain("▸ src/one.ts")
    expect(app.frame()).not.toContain("▸ src/two.ts")
    await app.press("n")
    await app.waitForText("afterTwo")
    expect(app.frame()).toContain("▸ src/two.ts")
    expect(app.frame()).not.toContain("▸ src/one.ts")
    await app.press("p")
    await app.waitForText("afterOne")
    expect(app.frame()).toContain("▸ src/one.ts")
    expect(app.frame()).not.toContain("▸ src/two.ts")
    await app.press("ESCAPE")
    await app.waitForGone("afterOne")
  })
})
