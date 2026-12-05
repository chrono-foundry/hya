/**
 * Recording a real server as a scenario. With `bun run dev --proxy URL` the
 * dev server forwards the TUI's `/v2` requests to URL and notes what the TUI
 * looked at. Saving reads it back from that server: the sessions the TUI
 * opened with their parent and subagent sessions, their messages and todos,
 * pending asks, the catalogs, and the latest answer to each bundle API GET.
 * It writes `<name>.json` and a `<name>.scenario.ts` that loads it into
 * dev/scenarios/recorded/, which git ignores: a recording holds real paths
 * and content. Replay it with `bun run dev --scenario <name>`.
 */
import { mkdirSync, writeFileSync } from "node:fs"
import { join, relative } from "node:path"
import type { Interaction, SessionInfo } from "../src/client"
import type { FakeBackendSeed } from "./mock/backend"
import type { Scenario } from "./scenario"

export const recordedDir = join(import.meta.dir, "scenarios/recorded")

const sessionPath = /^\/v2\/sessions\/([^/]+)/
const globalBundleApi = /^\/v2\/bundles\/([^/]+)\/api(\/.*)$/
const sessionBundleApi = /^\/v2\/sessions\/[^/]+\/bundles\/([^/]+)(\/.*)$/
const namePattern = /^[a-z0-9]+(-[a-z0-9]+)*$/

export class Recorder {
  /** Sessions the TUI read or streamed. */
  readonly sessions = new Set<string>()
  /** Bundle API GETs: `"<bundleId> <path>"` → the last upstream path with its query. */
  readonly bundleGets = new Map<string, string>()

  constructor(readonly upstream: string) {}

  /** Note what a forwarded request looked at. */
  saw(method: string, url: URL): void {
    const session = sessionPath.exec(url.pathname)
    if (session) this.sessions.add(decodeURIComponent(session[1]!))
    const api = method === "GET" ? globalBundleApi.exec(url.pathname) ?? sessionBundleApi.exec(url.pathname) : null
    if (api) this.bundleGets.set(`${decodeURIComponent(api[1]!)} ${api[2]}`, `${url.pathname}${url.search}`)
  }

  private async get<T>(path: string): Promise<T> {
    const response = await fetch(`${this.upstream}${path}`)
    if (!response.ok) throw new Error(`GET ${this.upstream}${path}: ${response.status} ${await response.text()}`)
    return await response.json() as T
  }

  /** The repeated fields of `GET path`; proto3 JSON leaves empty ones out. */
  private async lists<K extends string>(path: string, ...fields: K[]): Promise<Record<K, any[]>> {
    const body = await this.get<Record<string, unknown>>(path)
    return Object.fromEntries(fields.map((field) => [field, (body[field] as unknown[] | undefined) ?? []])) as Record<K, any[]>
  }

  /** The scenario for what the TUI looked at, read from the upstream server now. */
  async scenario(name: string): Promise<Scenario> {
    if (!namePattern.test(name)) throw new Error(`name: expected lowercase words joined by "-", got ${JSON.stringify(name)}`)
    const all: SessionInfo[] = (await this.lists("/v2/sessions?includeArchived=true", "sessions")).sessions
    const keep = new Set(all.filter((s) => this.sessions.has(s.id)).map((s) => s.id))
    if (!keep.size) throw new Error("the TUI has opened no session yet; open one, then save")
    // Parents for breadcrumbs, then every descendant for subagent panes.
    for (const id of [...keep]) for (let row = all.find((s) => s.id === id); row?.parent; row = all.find((s) => s.id === row!.parent)) keep.add(row.parent)
    for (let grew = true; grew;) {
      grew = false
      for (const row of all) {
        if (row.parent && keep.has(row.parent) && !keep.has(row.id)) {
          keep.add(row.id)
          grew = true
        }
      }
    }
    // The mock's one project is `prj_work`, rooted at the TUI's --dir, so the recording opens wherever it replays.
    const sessions = all.filter((s) => keep.has(s.id)).map((s) => ({ ...s, projectId: "prj_work" }))

    const seed: FakeBackendSeed = { sessions, messages: {}, todos: {} }
    for (const { id } of sessions) {
      seed.messages![id] = (await this.lists(`/v2/sessions/${encodeURIComponent(id)}/messages`, "messages")).messages
      const { items } = await this.lists(`/v2/sessions/${encodeURIComponent(id)}/todo`, "items")
      if (items.length) seed.todos![id] = items
    }
    const workdir = sessions.find((s) => !s.parent)?.workdir ?? sessions[0]!.workdir
    if (workdir) seed.vcs = await this.get(`/v2/vcs?directory=${encodeURIComponent(workdir)}`)
    seed.interactions = (await this.lists("/v2/interactions", "interactions")).interactions.filter((ask: Interaction) => ask.session && keep.has(ask.session))
    seed.models = (await this.lists("/v2/models", "models")).models
    seed.agents = (await this.lists("/v2/agents", "agents")).agents
    const providers = await this.lists("/v2/providers", "providers", "protocols")
    Object.assign(seed, providers)
    const commands = await this.lists("/v2/commands", "commands", "diagnostics")
    Object.assign(seed, { commands: commands.commands, commandDiagnostics: commands.diagnostics })
    const skills = await this.lists("/v2/skills", "skills", "diagnostics")
    Object.assign(seed, { skills: skills.skills, skillDiagnostics: skills.diagnostics })
    seed.permissionModes = (await this.lists("/v2/permission-modes", "modes")).modes
    // `/v2/workflows` is the hya/workflow bundle's; a server without it answers 404.
    const workflows = await fetch(`${this.upstream}/v2/workflows`)
    if (workflows.status === 404) seed.workflowsUnavailable = true
    else if (!workflows.ok) throw new Error(`GET ${this.upstream}/v2/workflows: ${workflows.status} ${await workflows.text()}`)
    else seed.workflows = ((await workflows.json()) as Pick<FakeBackendSeed, "workflows">).workflows ?? []

    const mocks: NonNullable<Scenario["mocks"]> = {}
    for (const [key, path] of this.bundleGets) {
      const [bundleId, apiPath] = key.split(" ") as [string, string]
      ;(mocks[bundleId] ??= { api: {} }).api![`GET ${apiPath}`] = await this.get<Record<string, unknown>>(path)
    }
    const { extensions } = await this.lists("/v2/tui-extensions", "extensions")
    return {
      name,
      description: `Recorded from ${this.upstream} on ${new Date().toISOString().slice(0, 10)}: ${sessions.length} session${sessions.length === 1 ? "" : "s"}.`,
      bundles: extensions.map((row: { bundleId: string }) => row.bundleId).sort(),
      seed,
      ...(Object.keys(mocks).length ? { mocks } : {}),
    }
  }

  /** Write scenario `name` into `dir`; returns the `.scenario.ts` path. */
  async save(name: string, dir = recordedDir): Promise<string> {
    const scenario = await this.scenario(name)
    mkdirSync(dir, { recursive: true })
    writeFileSync(join(dir, `${name}.json`), `${JSON.stringify(scenario, null, 2)}\n`)
    const file = join(dir, `${name}.scenario.ts`)
    writeFileSync(file, `// Recorded by \`bun run dev --proxy\`; the data is in ${name}.json.
import { join } from "node:path"
import { defineScenario, type Scenario } from "${relative(dir, join(import.meta.dir, "scenario"))}"

export default defineScenario(await Bun.file(join(import.meta.dir, "${name}.json")).json() as Scenario)
`)
    return file
  }
}
