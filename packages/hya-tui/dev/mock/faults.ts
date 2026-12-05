/**
 * Fault injection for the mock backend: request latency, failing routes, and
 * an unreachable server. `FakeBackend.fetcher` consults `before()` for every
 * request.
 */
export interface RouteFailure {
  /** A substring of `METHOD /path?query`, or a pattern tested against it. */
  match: string | RegExp
  status: number
  /** How many matching requests fail; unset fails them all until `clear()`. */
  times?: number
}

/** Thrown for every request while the server is down: what `fetch` throws when nothing listens. */
export class MockUnreachable extends TypeError {
  constructor(path: string) {
    super(`fetch failed: mock server unreachable (${path})`)
  }
}

export class Faults {
  latencyMs = 0
  private failures: RouteFailure[] = []
  private downUntil = 0

  /** Fail requests matching `failure.match` with `failure.status`. */
  failRoute(failure: RouteFailure): void {
    this.failures.push({ ...failure })
  }

  /** Every request fails as unreachable for `ms` (`Infinity` until `clear()`). */
  down(ms: number): void {
    this.downUntil = Date.now() + ms
  }

  /** Any fault set; without one the fetcher skips `before()` and keeps its timing. */
  get active(): boolean {
    return this.latencyMs > 0 || this.failures.length > 0 || this.downUntil > 0
  }

  get isDown(): boolean {
    return Date.now() < this.downUntil
  }

  clear(): void {
    this.latencyMs = 0
    this.failures = []
    this.downUntil = 0
  }

  /** The injected outcome for one request, or undefined to serve it normally. */
  async before(method: string, path: string): Promise<Response | undefined> {
    if (this.latencyMs > 0) await Bun.sleep(this.latencyMs)
    if (this.isDown) throw new MockUnreachable(path)
    const line = `${method} ${path}`
    const failure = this.failures.find((f) => typeof f.match === "string" ? line.includes(f.match) : f.match.test(line))
    if (!failure) return undefined
    if (failure.times !== undefined && --failure.times <= 0) this.failures.splice(this.failures.indexOf(failure), 1)
    const error = { code: failure.status === 409 ? "session_busy" : "mock_failure", message: `injected failure for ${line}` }
    return new Response(JSON.stringify({ error }), { status: failure.status, headers: { "content-type": "application/json" } })
  }
}
