/**
 * The dev server's scenario runtime: which scenarios exist (built-in and
 * bundle-owned), which one runs, its backend, and its timeline.
 */
import { basename, join } from "node:path"
import type { BundleSource } from "./bundles"
import { FakeBackend, type FakeBackendSeed } from "./mock/backend"
import { loadScenarioFile, ScenarioError, scenarioBackend, type Scenario } from "./scenario"
import type { ScenarioContext } from "./scenarioContext"

export interface ScenarioEntry {
  /** The scenario name, prefixed `<bundle id>:` for a bundle-owned one. */
  id: string
  file: string
  /** The bundle whose `tui/` folder holds the file. */
  bundle?: string
  scenario?: Scenario
  /** Why the file did not load; the entry cannot be selected. */
  error?: string
}

export interface ScenarioFile {
  file: string
  bundle?: string
}

/** `*.scenario.ts` files in `builtinDir`, then under each bundle's `tui/` folder. */
export function scenarioFiles(builtinDir: string, bundles: BundleSource[]): ScenarioFile[] {
  // Includes recorded/, where dev/record.ts saves.
  const glob = new Bun.Glob("**/*.scenario.ts")
  const nested = new Bun.Glob("tui/**/*.scenario.ts")
  return [
    ...[...glob.scanSync({ cwd: builtinDir, absolute: true })].sort().map((file) => ({ file })),
    ...bundles.flatMap((b) => [...nested.scanSync({ cwd: b.dir, absolute: true })].sort().map((file) => ({ file, bundle: b.id }))),
  ]
}

/** Every scenario in `files`; a file that fails becomes one entry carrying the error. */
export async function loadScenarios(files: ScenarioFile[]): Promise<ScenarioEntry[]> {
  const entries: ScenarioEntry[] = []
  for (const { file, bundle } of files) {
    try {
      for (const scenario of await loadScenarioFile(file)) {
        const id = bundle ? `${bundle}:${scenario.name}` : scenario.name
        const clash = entries.find((e) => e.id === id)
        entries.push(clash
          ? { id, file, ...(bundle ? { bundle } : {}), error: `${file}: name: "${scenario.name}" is also defined in ${clash.file}` }
          : { id, file, ...(bundle ? { bundle } : {}), scenario })
      }
    } catch (error) {
      const message = error instanceof ScenarioError ? error.message : `${file}: ${error instanceof Error ? error.message : String(error)}`
      entries.push({ id: `${bundle ? `${bundle}:` : ""}${basename(file)}`, file, ...(bundle ? { bundle } : {}), error: message })
    }
  }
  return entries
}

export interface ScenarioRunState {
  id: string
  description: string
  bundles: string[]
  actions: string[]
  timeline: { steps: string[]; next: number; playing: boolean }
}

export type RunnerEvent =
  | { kind: "action" | "timeline"; label: string }
  | { kind: "error"; message: string }

export class ScenarioRunner {
  backend: FakeBackend
  private ctx: ScenarioContext | undefined
  private current: ScenarioEntry | undefined
  private next = 0
  /** Bumped by every play and pause, so a sleeping play loop knows it was superseded. */
  private run = 0
  private playing = false

  constructor(
    readonly entries: ScenarioEntry[],
    private readonly base: FakeBackendSeed,
    private readonly report: (event: RunnerEvent) => void,
    initial?: string,
  ) {
    this.backend = new FakeBackend(base)
    const start = initial ?? (entries.some((e) => e.id === "empty" && e.scenario) ? "empty" : undefined)
    if (start) this.select(start)
  }

  /** Start `id` over in a fresh backend; the caller restarts the TUI. */
  select(id: string): void {
    const entry = this.entries.find((e) => e.id === id)
    if (!entry) throw new Error(`no scenario ${id}; known: ${this.entries.map((e) => e.id).join(", ")}`)
    if (!entry.scenario) throw new Error(`scenario ${id} did not load: ${entry.error}`)
    this.pause()
    this.backend.closeAllStreams()
    const { backend, ctx } = scenarioBackend(entry.scenario, this.base, (error) => this.report({ kind: "error", message: error instanceof Error ? error.message : String(error) }))
    this.backend = backend
    this.ctx = ctx
    this.current = entry
    this.next = 0
  }

  private get scenario(): { scenario: Scenario; ctx: ScenarioContext } {
    if (!this.current?.scenario || !this.ctx) throw new Error("no scenario is running; pass --scenario or pick one on the dev page")
    return { scenario: this.current.scenario, ctx: this.ctx }
  }

  async action(label: string): Promise<void> {
    const { scenario, ctx } = this.scenario
    const run = scenario.actions?.[label]
    if (!run) throw new Error(`scenario ${this.current!.id} has no action ${JSON.stringify(label)}`)
    this.report({ kind: "action", label })
    await ctx.run(`action ${JSON.stringify(label)}`, () => run(ctx))
  }

  /** Run the next timeline step now. */
  async step(): Promise<void> {
    const { scenario, ctx } = this.scenario
    const step = scenario.timeline?.[this.next]
    if (!step) return
    this.next++
    this.report({ kind: "timeline", label: step.label })
    await ctx.run(`timeline step ${JSON.stringify(step.label)}`, () => step.run(ctx))
  }

  /** Run the remaining steps, each after its delay, until paused or done. */
  async play(): Promise<void> {
    const { scenario } = this.scenario
    if (this.playing) return
    const run = ++this.run
    this.playing = true
    const steps = scenario.timeline ?? []
    while (run === this.run && this.next < steps.length) {
      await Bun.sleep(steps[this.next]!.delayMs ?? 0)
      if (run !== this.run) return
      await this.step()
    }
    if (run === this.run) this.playing = false
  }

  pause(): void {
    this.run++
    this.playing = false
  }

  state(): ScenarioRunState | undefined {
    if (!this.current?.scenario) return undefined
    const s = this.current.scenario
    return {
      id: this.current.id,
      description: s.description,
      bundles: s.bundles ?? [],
      actions: Object.keys(s.actions ?? {}),
      timeline: { steps: (s.timeline ?? []).map((t) => t.label), next: this.next, playing: this.playing },
    }
  }
}

/** The built-in scenarios' folder. */
export const builtinScenarios = join(import.meta.dir, "scenarios")
