import { effectiveMode, modeRows } from "../../state/modes"
import { matchValues, type CommandContext, type CommandSpec } from "../registry"

async function respondAndReload(context: CommandContext, respond: Promise<unknown>): Promise<void> {
  await respond
  context.store.setInteractions(await context.client.listInteractions())
}

async function respondToPermission(context: CommandContext, id: string, allowed: boolean): Promise<void> {
  const group = context.store.state.interactions.find((interaction) => interaction.id === id)?.group
  const response = group
    ? context.client.respondInteraction(id, {
        permissionGroup: allowed
          ? { decision: "PERMISSION_GROUP_DECISION_ALLOW", scope: "APPROVAL_SCOPE_STEP" }
          : { decision: "PERMISSION_GROUP_DECISION_DENY_GROUP" },
      })
    : context.client.respondPermission(id, allowed)
  await respondAndReload(context, response)
}

export const permissionModeCommand: CommandSpec = {
  name: "/permissions",
  description: "Pick the session's permission mode (default, accept_edits, plan, dont_ask, bypass, bundle modes), or set one directly",
  argumentHint: "[mode]",
  complete: ({ words, current, head }, context) => words.length === 1 ? matchValues(head, current, context.permissionModes ?? []) : [],
  run: async ({ store, client, actions }, { args }) => {
    if (args[0]) {
      await actions.requestPermissionMode(args[0])
      return
    }
    const modes = await client.listPermissionModes()
    store.setPermissionModes(modes)
    actions.openPicker({
      title: "Permission mode",
      rows: modeRows(modes, effectiveMode(store.state)),
      onSelect: (row) => actions.requestPermissionMode(row.id),
    })
  },
}

export const interactionCommands: CommandSpec[] = [
  {
    name: "/trust",
    description: "Show Project trust and detected artifacts, or set trust in permissions.toml",
    argumentHint: "[all|limited|none]",
    complete: ({ words, current, head }) => words.length === 1 ? matchValues(head, current, ["all", "limited", "none"]) : [],
    run: ({ actions }, { args }) => actions.projectTrust(args),
  },
  {
    name: "/pending",
    description: "Open the oldest pending request in another session",
    run: async ({ actions }) => actions.reviewPending(),
  },
  {
    name: "/interactions",
    description: "Show pending permissions and questions",
    run: async ({ store, actions }) => { store.setView("interactions"); await actions.refresh() },
  },
  {
    name: "/approve",
    description: "Allow a pending permission request",
    argumentHint: "<interaction id>",
    complete: ({ words, current, head }, context) => words.length === 1 ? matchValues(head, current, context.interactions) : [],
    run: async (context, { args }) => {
      if (!args[0]) throw new Error("Usage: /approve <interaction id>")
      await respondToPermission(context, args[0], true)
    },
  },
  {
    name: "/deny",
    description: "Reject a pending permission request",
    argumentHint: "<interaction id>",
    complete: ({ words, current, head }, context) => words.length === 1 ? matchValues(head, current, context.interactions) : [],
    run: async (context, { args }) => {
      if (!args[0]) throw new Error("Usage: /deny <interaction id>")
      await respondToPermission(context, args[0], false)
    },
  },
  {
    name: "/answer",
    description: "Answer a pending question",
    argumentHint: "<interaction id> <text>",
    complete: ({ words, current, head }, context) => words.length === 1 ? matchValues(head, current, context.interactions) : [],
    run: async (context, { args }) => {
      if (!args[0] || args.length < 2) throw new Error("Usage: /answer <interaction id> <text>")
      await respondAndReload(context, context.client.respondQuestion(args[0], args.slice(1).join(" ")))
    },
  },
  {
    name: "/cancel",
    description: "Cancel current turn (Esc)",
    run: ({ actions }) => actions.cancelTurn(),
  },
]
