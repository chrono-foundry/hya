/**
 * Scenarios: a named mock world for the TUI. A scenario seeds the mock
 * backend, mocks bundle APIs and extension state, answers prompts, and offers
 * actions and a timeline that change the world while the TUI runs. The dev
 * server (`bun run dev --scenario NAME`) and `renderApp({ scenario })` use them.
 *
 * A scenario file default-exports one `defineScenario(...)` or an array of
 * them. Files are validated on load; every problem names the file and field.
 * Files outside this package (a bundle's `tui/*.scenario.ts`) import
 * `@hya/tui-dev` for these types and `@hya/tui-sdk`; both resolve to this
 * checkout (in the scenario file itself; a helper module it imports uses
 * relative paths).
 */
import { join } from "node:path"
import { FakeBackend, type FakeBackendSeed } from "./mock/backend"
import type { BundleApiHandler, BundleApiRoutes } from "./mock/bundleApi"
import { ScenarioContext } from "./scenarioContext"

export { ScenarioContext }

/** A bundle API route mock: a handler, or the JSON body to serve. */
export type ScenarioApiMock = BundleApiHandler | Record<string, unknown> | unknown[]

export interface ScenarioBundleMocks {
  /** Bundle API routes keyed `"GET /path"`; they replace the official defaults route by route. */
  api?: Record<string, ScenarioApiMock>
  /** The bundle's projected state per session ID (what `api.extensionState.read` returns). */
  state?: Record<string, unknown>
}

export interface PromptInfo {
  session: string
  /** The turn ID, which is also the user message ID. */
  turn: string
  text: string
}

export interface TimelineStep {
  label: string
  /** Wait this long after the previous step before running this one when playing. */
  delayMs?: number
  run(ctx: ScenarioContext): void | Promise<void>
}

export interface Scenario {
  /** Lowercase words joined by `-`; unique among loaded scenarios. */
  name: string
  description: string
  seed?: FakeBackendSeed
  /** IDs of the bundle TUIs the scenario is about (`owner/name`). */
  bundles?: string[]
  /** Per bundle ID. */
  mocks?: Record<string, ScenarioBundleMocks>
  /** Answers each prompt; the turn runs until a reply finishes with a reason other than `FINISH_REASON_TOOL_CALLS`. */
  onPrompt?(ctx: ScenarioContext, prompt: PromptInfo): void | Promise<void>
  /** Buttons on the dev page, by label. */
  actions?: Record<string, (ctx: ScenarioContext) => void | Promise<void>>
  timeline?: TimelineStep[]
}

export function defineScenario(scenario: Scenario): Scenario {
  return scenario
}

export class ScenarioError extends Error {
  constructor(readonly problems: string[]) {
    super(problems.join("\n"))
  }
}

const namePattern = /^[a-z0-9]+(-[a-z0-9]+)*$/
const bundleIdPattern = /^[a-z0-9][a-z0-9-]*\/[a-z0-9][a-z0-9-]*$/
const routePattern = /^(GET|POST|PUT|PATCH|DELETE) \/\S*$/

const isObject = (value: unknown): value is Record<string, unknown> =>
  typeof value === "object" && value !== null && !Array.isArray(value)

/** Problems with `value` as a scenario, each `field: problem`. */
function problems(value: unknown): string[] {
  if (!isObject(value)) return ["(scenario): expected an object from defineScenario({...})"]
  const out: string[] = []
  const known = new Set(["name", "description", "seed", "bundles", "mocks", "onPrompt", "actions", "timeline"])
  for (const key of Object.keys(value)) if (!known.has(key)) out.push(`${key}: unknown field`)
  if (typeof value.name !== "string" || !namePattern.test(value.name)) out.push(`name: expected lowercase words joined by "-", got ${JSON.stringify(value.name)}`)
  if (typeof value.description !== "string" || !value.description.trim()) out.push("description: expected a non-empty string")
  if (value.seed !== undefined && !isObject(value.seed)) out.push("seed: expected an object")
  const sessions = new Set(isObject(value.seed) && Array.isArray(value.seed.sessions) ? value.seed.sessions.map((s) => isObject(s) ? s.id : undefined) : [])
  if (value.bundles !== undefined) {
    if (!Array.isArray(value.bundles)) out.push("bundles: expected an array of bundle IDs")
    else value.bundles.forEach((id, i) => {
      if (typeof id !== "string" || !bundleIdPattern.test(id)) out.push(`bundles[${i}]: expected a bundle ID like "hya/workflow", got ${JSON.stringify(id)}`)
    })
  }
  if (value.mocks !== undefined) {
    if (!isObject(value.mocks)) out.push("mocks: expected an object keyed by bundle ID")
    else for (const [id, mocks] of Object.entries(value.mocks)) {
      const at = `mocks[${JSON.stringify(id)}]`
      if (!bundleIdPattern.test(id)) out.push(`${at}: expected a bundle ID like "hya/workflow"`)
      if (!isObject(mocks)) { out.push(`${at}: expected { api?, state? }`); continue }
      for (const key of Object.keys(mocks)) if (key !== "api" && key !== "state") out.push(`${at}.${key}: unknown field`)
      if (mocks.api !== undefined) {
        if (!isObject(mocks.api)) out.push(`${at}.api: expected an object keyed "GET /path"`)
        else for (const route of Object.keys(mocks.api)) if (!routePattern.test(route)) out.push(`${at}.api[${JSON.stringify(route)}]: expected "<METHOD> /path"`)
      }
      if (mocks.state !== undefined) {
        if (!isObject(mocks.state)) out.push(`${at}.state: expected an object keyed by session ID`)
        else for (const session of Object.keys(mocks.state)) if (!sessions.has(session)) out.push(`${at}.state[${JSON.stringify(session)}]: no such session in seed.sessions`)
      }
    }
  }
  if (value.onPrompt !== undefined && typeof value.onPrompt !== "function") out.push("onPrompt: expected a function")
  if (value.actions !== undefined) {
    if (!isObject(value.actions)) out.push("actions: expected an object of functions by label")
    else for (const [label, run] of Object.entries(value.actions)) if (typeof run !== "function") out.push(`actions[${JSON.stringify(label)}]: expected a function`)
  }
  if (value.timeline !== undefined) {
    if (!Array.isArray(value.timeline)) out.push("timeline: expected an array of steps")
    else value.timeline.forEach((step, i) => {
      if (!isObject(step)) return void out.push(`timeline[${i}]: expected { label, delayMs?, run }`)
      if (typeof step.label !== "string" || !step.label) out.push(`timeline[${i}].label: expected a non-empty string`)
      if (step.delayMs !== undefined && !(typeof step.delayMs === "number" && step.delayMs >= 0)) out.push(`timeline[${i}].delayMs: expected a number >= 0`)
      if (typeof step.run !== "function") out.push(`timeline[${i}].run: expected a function`)
    })
  }
  return out
}

/** `value` as a scenario, or a `ScenarioError` whose lines read `<where>: <field>: <problem>`. */
export function validateScenario(value: unknown, where: string): Scenario {
  const found = problems(value)
  if (found.length) throw new ScenarioError(found.map((p) => `${where}: ${p}`))
  return value as Scenario
}

let importsRegistered = false

function registerImports(): void {
  if (importsRegistered) return
  importsRegistered = true
  const targets: Record<string, string> = {
    "@hya/tui-dev": join(import.meta.dir, "scenario.ts"),
    "@hya/tui-sdk": join(import.meta.dir, "../../hya-tui-sdk/src/index.ts"),
  }
  // Bun 1.4 runs runtime onResolve callbacks for no bare package name, so rewrite the specifiers as the file loads.
  Bun.plugin({
    name: "hya-tui-dev scenario imports",
    setup(build) {
      build.onLoad({ filter: /\.scenario\.tsx?$/ }, async (args) => ({
        contents: (await Bun.file(args.path).text()).replace(/(["'])(@hya\/tui-(?:dev|sdk))\1/g, (_, quote: string, name: string) => `${quote}${targets[name]}${quote}`),
        loader: args.path.endsWith("x") ? "tsx" : "ts",
      }))
    },
  })
}

/** The scenarios a file default-exports (one, or an array). */
export async function loadScenarioFile(file: string): Promise<Scenario[]> {
  registerImports()
  const exported = (await import(file)).default as unknown
  if (exported === undefined) throw new ScenarioError([`${file}: default export: missing; export default defineScenario({...})`])
  if (!Array.isArray(exported)) return [validateScenario(exported, file)]
  const errors: string[] = []
  const scenarios = exported.flatMap((value, i) => {
    try {
      return [validateScenario(value, `${file} [${i}]`)]
    } catch (error) {
      errors.push(...(error as ScenarioError).problems)
      return []
    }
  })
  if (errors.length) throw new ScenarioError(errors)
  return scenarios
}

function apiRoutes(api: Record<string, ScenarioApiMock>): BundleApiRoutes {
  return Object.fromEntries(Object.entries(api).map(([route, mock]) => [route, typeof mock === "function" ? mock : () => structuredClone(mock)]))
}

/**
 * A backend in `scenario`'s world and the context its prompts, actions, and
 * timeline run with. `base` supplies what the scenario leaves unset (the dev
 * server's directory and echo reply, a test's seed).
 */
export function scenarioBackend(scenario: Scenario, base: FakeBackendSeed = {}, onError?: (error: unknown) => void): { backend: FakeBackend; ctx: ScenarioContext } {
  let ctx: ScenarioContext
  const seed: FakeBackendSeed = { ...base, ...scenario.seed }
  const bundleApi = { ...seed.bundleApi }
  for (const [id, mocks] of Object.entries(scenario.mocks ?? {})) if (mocks.api) bundleApi[id] = { ...bundleApi[id], ...apiRoutes(mocks.api) }
  seed.bundleApi = bundleApi
  const onRespond = seed.onRespond
  seed.onRespond = async (id, body, backend) => {
    ctx.answered(id, body)
    await onRespond?.(id, body, backend)
  }
  if (scenario.onPrompt) {
    const onPrompt = scenario.onPrompt
    seed.onTurn = (session, body, backend) => {
      const prompt = body.prompt as { text?: string } | undefined
      const command = body.command as { command?: string; arguments?: string } | undefined
      const shell = body.shell as { command?: string } | undefined
      const text = prompt?.text ?? (command ? `/${command.command}${command.arguments ? ` ${command.arguments}` : ""}` : `!${shell?.command ?? ""}`)
      const turn = `msg_u${++backend.messageCounter}`
      backend.busy.set(session, turn)
      queueMicrotask(() => {
        backend.emitUserMessage(session, text, turn)
        const own = ctx.forTurn(session, turn)
        void own.run(`onPrompt(${JSON.stringify(text)})`, () => onPrompt(own, { session, turn, text }))
      })
      return { id: turn, state: "TURN_STATE_RUNNING" }
    }
  }
  const backend = new FakeBackend(seed)
  for (const [id, mocks] of Object.entries(scenario.mocks ?? {})) {
    for (const [session, state] of Object.entries(mocks.state ?? {})) {
      const row = backend.sessions.find((s) => s.id === session)!
      row.extensions = { ...row.extensions, [id]: structuredClone(state) }
    }
  }
  ctx = new ScenarioContext(backend, onError)
  return { backend, ctx }
}
