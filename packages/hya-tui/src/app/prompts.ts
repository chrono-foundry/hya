/**
 * Answering a permission or question prompt (state/prompts.ts): send the
 * choice's `RespondInteraction` body, hide the ask at once, and say what was
 * decided. A failed answer shows the ask again.
 */
import type { HyaClient, Interaction } from "../client"
import { respondBody, type PromptChoice } from "../state/prompts"
import type { AppStore } from "../state/store"

function decided(interaction: Interaction, choice: PromptChoice): string {
  const title = interaction.title
  switch (choice.kind) {
    case "group": {
      const { response } = choice
      if (response.decision === "PERMISSION_GROUP_DECISION_DENY_GROUP") return `Denied group · ${title}`
      if (response.decision === "PERMISSION_GROUP_DECISION_SPLIT_INDIVIDUAL") return `Reviewing individually · ${title}`
      return `Allowed · ${response.scope.slice("APPROVAL_SCOPE_".length).toLowerCase()} · ${title}`
    }
    case "allowOnce": return `Allowed once · ${title}`
    case "allowAlways": return `Always allowed · ${title}`
    case "deny": return `Denied · ${title}`
    case "answer": return `Answered · ${choice.answer}`
    case "reject": return "Rejected the question"
    case "other": return "Type the answer in the input · Enter sends it"
  }
}

export async function answerPrompt({ store, client }: { store: AppStore; client: HyaClient }, interaction: Interaction, choice: PromptChoice): Promise<void> {
  const body = respondBody(choice)
  if (!body) {
    store.setStatus(decided(interaction, choice))
    return
  }
  store.resolveInteraction(interaction.id)
  try {
    const result = await client.respondInteraction(interaction.id, body)
    store.setStatus(result.applied === false ? `Already answered elsewhere · ${interaction.title}` : decided(interaction, choice))
  } catch (error) {
    store.unresolveInteraction(interaction.id)
    store.setStatus(`Answer failed: ${String(error)}`)
    await client.listInteractions().then((rows) => store.setInteractions(rows)).catch(() => undefined)
  }
}

export async function pagePromptMembers(
  { store, client }: { store: AppStore; client: HyaClient },
  id: string,
  action: "toggle" | "next",
): Promise<void> {
  const previous = store.state.promptMemberPage
  const page = previous?.id === id ? previous : undefined
  if (action === "toggle" && page) {
    store.setPromptMemberPage(undefined)
    return
  }
  if (page && (page.loading || !page.next)) return

  const offset = page ? page.offset + page.members.length : 0
  const pending = { id, members: page?.members ?? [], offset: page?.offset ?? 0, loading: true }
  store.setPromptMemberPage(pending)
  const request = store.state.promptMemberPage
  const isCurrent = () => store.state.promptMemberPage === request
  try {
    const result = await client.listInteractionMembers(id, 5, page?.next)
    if (isCurrent()) store.setPromptMemberPage({ id, offset, members: result.members ?? [], next: result.page?.nextCursor, loading: false })
  } catch (error) {
    if (isCurrent()) {
      store.setPromptMemberPage(page)
      store.setStatus(`Could not list group members: ${String(error)}`)
    }
  }
}
