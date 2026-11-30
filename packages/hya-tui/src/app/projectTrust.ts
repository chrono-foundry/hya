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

  function exit(message?: string): void {
    exiting = true
    quit("background", message)
  }

  async function allow(paths: readonly string[], exitOnDecline: boolean): Promise<boolean> {
    if (checking || exiting) return false
    checking = true
    try {
      const decisions = await Promise.all(paths.map((path) => client.getProjectTrust(path)))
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
        if (info.trust === "all" || info.trust === "limited") continue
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
      for (const [path, choice] of pending) await client.setProjectTrust(path, choice)
      return true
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
    if (level === "none") {
      status("Project trust set to none in permissions.toml")
      exit()
      return
    }
    await Promise.all([refresh(), onScopeChanged?.()])
    status(`Project trust · ${info.trust} · ${stripTerminalControls(info.canonicalPath)}`)
  }

  return { allow, command, get exiting() { return exiting } }
}
