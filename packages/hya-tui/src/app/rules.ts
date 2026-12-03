/**
 * The Saved Rules view's calls (docs/tui.md "Saved Rules"; the pure state is
 * state/rules.ts, the rendering components/RulesView.tsx).
 */
import type { HyaClient, SessionGrant } from "../client"
import type { KeyLike } from "../keys/bindings"
import type { AppStore } from "../state/store"
import { createDebounce } from "./debounce"
import { errorText } from "../state/providers"
import { initialRulesView, rulesViewKey, settleRulesView, type RulesNotice, type RulesViewState } from "../state/rules"

export interface RulesControllerOptions {
  store: AppStore
  client: HyaClient
}

export function createRulesController({ store, client }: RulesControllerOptions) {
  let abort: AbortController | undefined
  let grantRead = 0

  const view = (): RulesViewState | undefined => store.state.rulesView
  const patch = (change: (current: RulesViewState) => RulesViewState): void => {
    const current = view()
    if (current) store.setRulesView(change(current))
  }
  const notify = (notice: RulesNotice | undefined): void => patch((current) => ({ ...current, notice }))
  const refreshFailed = (error: unknown) => notify({ tone: "error", text: `Refresh failed: ${errorText(error)}` })

  async function loadSavedRules(): Promise<void> {
    const rules = await client.listSavedRules()
    store.setSavedRules(rules)
    patch((current) => settleRulesView(current, rules))
  }

  async function loadGrants(): Promise<void> {
    const session = view()?.grantSession
    if (!session) return
    const read = ++grantRead
    const grants = await client.listSessionGrants(session)
    if (read === grantRead && view()?.grantSession === session) {
      patch((current) => settleRulesView({ ...current, grants }, store.state.savedRules))
    }
  }

  async function reload(): Promise<void> {
    await Promise.all([loadSavedRules(), loadGrants()])
  }

  const reloadGrants = createDebounce(() => {
    void loadGrants().catch((error) => notify({ tone: "error", text: `Grant refresh failed: ${errorText(error)}` }))
  }, { wait: 40, maxWait: 120 })

  function grantsChanged(session?: string): void {
    const openSession = view()?.grantSession
    if (openSession && (!session || session === openSession)) reloadGrants.schedule()
  }

  function open(): void {
    store.setRulesView({ ...initialRulesView(store.state.savedRules), grantSession: store.state.selected?.id })
    void reload().catch(refreshFailed)
  }

  function close(): void {
    abort?.abort()
    reloadGrants.cancel()
    grantRead++
    abort = undefined
    store.setRulesView(undefined)
  }

  async function deleteRule(id: string): Promise<void> {
    const controller = new AbortController()
    abort = controller
    patch((current) => ({ ...current, confirm: undefined, busy: { kind: "delete", label: `Deleting ${id}`, startedAt: Date.now() } }))
    try {
      await client.deleteSavedRule(id, controller.signal)
      patch((current) => ({ ...current, busy: undefined, notice: { tone: "ok", text: `Deleted rule ${id}` } }))
      await loadSavedRules().catch(refreshFailed)
    } catch (error) {
      patch((current) => ({ ...current, busy: undefined }))
      if (!controller.signal.aborted) notify({ tone: "error", text: `Delete failed: ${errorText(error)}` })
      else await loadSavedRules().catch(refreshFailed)
    } finally {
      if (abort === controller) abort = undefined
    }
  }

  async function refresh(): Promise<void> {
    const controller = new AbortController()
    abort = controller
    patch((current) => ({ ...current, busy: { kind: "refresh", label: "Refreshing", startedAt: Date.now() } }))
    try {
      await reload()
      patch((current) => ({ ...current, busy: undefined, notice: { tone: "ok", text: "Refreshed" } }))
    } catch (error) {
      patch((current) => ({ ...current, busy: undefined }))
      refreshFailed(error)
    } finally {
      if (abort === controller) abort = undefined
    }
  }

  async function revoke(grant: SessionGrant): Promise<void> {
    const controller = new AbortController()
    abort = controller
    patch((current) => ({ ...current, busy: { kind: "revoke", label: "Revoking grant", startedAt: Date.now() } }))
    try {
      const result = await client.revokeSessionGrant(grant.session, grant.id, controller.signal)
      grantRead++
      patch((current) => settleRulesView({
        ...current,
        grants: current.grants?.filter((row) => row.id !== grant.id),
        notice: { tone: "ok", text: result.revoked ? "Revoked grant" : "Grant already inactive" },
      }, store.state.savedRules))
    } catch (error) {
      if (!controller.signal.aborted) notify({ tone: "error", text: `Revoke failed: ${errorText(error)}` })
    } finally {
      grantsChanged(grant.session)
      if (abort === controller) {
        abort = undefined
        patch((current) => ({ ...current, busy: undefined }))
      }
    }
  }

  function key(pressed: KeyLike): void {
    const current = view()
    if (!current) return
    const outcome = rulesViewKey(current, pressed, store.state.savedRules)
    switch (outcome.type) {
      case "update": store.setRulesView(outcome.view); return
      case "close": close(); return
      case "cancelBusy": abort?.abort(); return
      case "refresh": void refresh(); return
      case "delete": void deleteRule(outcome.rule); return
      case "revoke": void revoke(outcome.grant); return
    }
  }

  return { open, close, key, grantsChanged, dispose: close }
}
