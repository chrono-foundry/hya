/**
 * Bundle API mocks: `api.bundleApi` / `bundle.api` calls reach
 * `/v2/bundles/<id>/api/<path>` (global) or `/v2/sessions/<sid>/bundles/<id>/<path>`
 * (session-scoped), as built by `buildBundleApiUrlPath` in the SDK wire. Each
 * bundle registers handlers keyed `"<METHOD> <path>"`.
 */
import type { SessionInfo } from "../../src/client"
import { errorResponse, jsonResponse, type FakeBackend, type MockRequest } from "./backend"

export interface BundleApiCall {
  method: string
  /** The bundle-relative path, starting with `/`. */
  path: string
  query: URLSearchParams
  body: Record<string, unknown> | undefined
  /** Set for session-scoped calls; the session exists. */
  session?: SessionInfo
}

/** A non-Response result is served as JSON. */
export type BundleApiHandler = (call: BundleApiCall, backend: FakeBackend) => unknown

/** Handlers keyed `"GET /members"`. */
export type BundleApiRoutes = Record<string, BundleApiHandler>

const globalPattern = /^\/v2\/bundles\/([^/]+)\/api(\/.*)$/
const sessionPattern = /^\/v2\/sessions\/([^/]+)\/bundles\/([^/]+)(\/.*)$/

export async function bundleApiRoutes(b: FakeBackend, { method, url, pathname, body }: MockRequest): Promise<Response | undefined> {
  let bundleId: string
  let path: string
  let session: SessionInfo | undefined
  const global = globalPattern.exec(pathname)
  const scoped = global ? null : sessionPattern.exec(pathname)
  if (global) {
    bundleId = decodeURIComponent(global[1]!)
    path = global[2]!
  } else if (scoped) {
    const sessionId = decodeURIComponent(scoped[1]!)
    session = b.sessions.find((row) => row.id === sessionId)
    if (!session) return errorResponse(404, "not_found", `session ${sessionId} not found`)
    bundleId = decodeURIComponent(scoped[2]!)
    path = scoped[3]!
  } else {
    return undefined
  }
  const handler = b.bundleApi.get(bundleId)?.[`${method} ${path}`]
  if (!handler) {
    return errorResponse(404, "not_found", `no mock for ${method} ${path} of bundle ${bundleId}${session ? " (session-scoped)" : ""}: add it to a scenario's mocks[${JSON.stringify(bundleId)}].api, or register it with backend.mockBundleApi(${JSON.stringify(bundleId)}, { ${JSON.stringify(`${method} ${path}`)}: handler })`)
  }
  const result = await handler({ method, path, query: url.searchParams, body, ...(session ? { session } : {}) }, b)
  return result instanceof Response ? result : jsonResponse(result ?? {})
}
