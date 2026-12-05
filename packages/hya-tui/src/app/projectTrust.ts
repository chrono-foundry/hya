import type { HyaClient, ProjectTrustInfo } from "../client"
import { stripTerminalControls } from "../sanitize"
import type { PickerSpec } from "../state/picker"

interface TrustOptions {
  client: HyaClient
  openPicker: (spec: PickerSpec) => void
  status: (text: string) => void
  quit: (mode: "background", message?: string) => void
  refresh: () => Promise<void>
  onScopeChanged: (() => void | Promise<void>) | undefined
}

function artifacts(info: ProjectTrustInfo): string {
  return stripTerminalControls(info.detectedArtifacts?.join(", ") || "none")
}

export function createProjectTrust({ client, openPicker, status, quit, refresh, onScopeChanged }: TrustOptions) {
  let checking = false
  let exiting = false
  // Paths already confirmed trusted ("all" | "limited") for the current backend URL,
  // avoiding redundant GET /v2/projects/trust calls when opening sessions during startup.
  let cachedBaseUrl = ""
  const approvedPaths = new Set<string>()

  function resetCacheIfServerChanged(): void {
    const base = client.baseUrl ?? ""
    if (base !== cachedBaseUrl) {
      cachedBaseUrl = base
      approvedPaths.clear()
    }
  }

  function exit(message?: string): void {
    exiting = true
    quit("background", message)
  }

  async function resolveDecisions(decisions: readonly ProjectTrustInfo[], exitOnDecline: boolean, inputPaths: readonly string[] = []): Promise<boolean> {
    const blocked = decisions.find((info) => info.trust === "none")
    if (blocked) {
      const path = stripTerminalControls(blocked.canonicalPath)
      const message = `Project blocked by permissions.toml · run hya trust "${path}" limited|all`
      status(message)
      if (exitOnDecline) exit(message)
      return false
    }
    const byPath = new Map(decisions.map((info) => [info.canonicalPath, info]))
    const pending: Array<[string, "all" | "limited"]> = []
    for (const info of byPath.values()) {
      if (info.trust === "all" || info.trust === "limited") {
        approvedPaths.add(info.canonicalPath)
        continue
      }
      if (info.trust) throw new Error(`Unknown Project trust level: ${info.trust}`)
      const choice = await new Promise<"all" | "limited" | undefined>((resolve) => {
        openPicker({
          title: "Project Trust",
          description: `${stripTerminalControls(info.canonicalPath)}\nDetected artifacts · ${artifacts(info)}`,
          rows: [
            { id: "limited", label: "Limited", detail: "Open with general-path resources only" },
            { id: "all", label: "Trust All", detail: "Load Project configuration and extensions" },
            { id: "none", label: "Do not trust", detail: "Decline this opening" },
          ],
          hint: "↑↓ select · Enter chooses · Esc declines",
          onSelect: (row) => resolve(row.id === "all" || row.id === "limited" ? row.id : undefined),
          onCancel: () => resolve(undefined),
        })
      })
      if (!choice) {
        status("Project opening cancelled")
        if (exitOnDecline) exit()
        return false
      }
      pending.push([info.canonicalPath, choice])
    }
    for (const [path, choice] of pending) {
      await client.setProjectTrust(path, choice)
      approvedPaths.add(path)
    }
    for (const p of inputPaths) approvedPaths.add(p)
    return true
  }

  async function allowDecisions(decisions: readonly ProjectTrustInfo[], exitOnDecline: boolean, inputPaths: readonly string[] = []): Promise<boolean> {
    if (checking || exiting) return false
    checking = true
    resetCacheIfServerChanged()
    try {
      return await resolveDecisions(decisions, exitOnDecline, inputPaths)
    } catch (error) {
      const message = `Could not check or save Project trust · ${stripTerminalControls(String(error))}`
      status(message)
      if (exitOnDecline) exit(message)
      return false
    } finally {
      checking = false
    }
  }

  async function allow(paths: readonly string[], exitOnDecline: boolean): Promise<boolean> {
    if (checking || exiting) return false
    resetCacheIfServerChanged()
    const unchecked = paths.filter((p) => !approvedPaths.has(p))
    if (unchecked.length === 0) return true
    checking = true
    try {
      const decisions = await Promise.all(unchecked.map((path) => client.getProjectTrust(path)))
      return await resolveDecisions(decisions, exitOnDecline, unchecked)
    } catch (error) {
      const message = `Could not check or save Project trust · ${stripTerminalControls(String(error))}`
      status(message)
      if (exitOnDecline) exit(message)
      return false
    } finally {
      checking = false
    }
  }

  async function command(path: string, args: readonly string[]): Promise<void> {
    if (checking || exiting) return
    if (!path) throw new Error("Choose a project first")
    const [level] = args
    if (!level) {
      const info = await client.getProjectTrust(path)
      status(`Project trust · ${info.trust || "undecided"} · ${stripTerminalControls(info.canonicalPath)} · detected artifacts: ${artifacts(info)}`)
      return
    }
    if (args.length !== 1 || (level !== "all" && level !== "limited" && level !== "none")) {
      throw new Error("Usage: /trust [all|limited|none]")
    }
    const info = await client.setProjectTrust(path, level)
    resetCacheIfServerChanged()
    if (level === "none") {
      approvedPaths.delete(path)
      approvedPaths.delete(info.canonicalPath)
      status("Project trust set to none in permissions.toml")
      exit()
      return
    }
    approvedPaths.add(path)
    approvedPaths.add(info.canonicalPath)
    await Promise.all([refresh(), onScopeChanged?.()])
    status(`Project trust · ${info.trust} · ${stripTerminalControls(info.canonicalPath)}`)
  }

  function clearCache(): void { approvedPaths.clear() }

  return { allow, allowDecisions, clearCache, command, get exiting() { return exiting } }
}
