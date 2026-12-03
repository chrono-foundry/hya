/**
 * Shows the oldest permission or question for the open session tree.
 * Composer routes the keys and a click chooses an option.
 */
import type { ScrollBoxRenderable } from "@opentui/core"
import { createEffect, For, on, onCleanup, Show } from "solid-js"
import { useApp } from "../app/context"
import { effectiveMode, modeDisplay } from "../state/modes"
import { currentPrompt, type PromptView } from "../state/prompts"
import { pageStep } from "../state/scroll"
import { colors } from "../theme"
import { toneColor } from "./MessageView"

/** The hint row; a permission prompt's ends with the permission mode, after the id so a narrow box clips the mode, not the id. */
function hint(view: PromptView, draft: boolean, mode: string): string {
  if (view.group && !draft) return "1–6 or j/k ↑↓ Enter · Esc denies · Space subjects · x next · PgUp/Dn details"
  const count = view.group ? 6 : view.options.length
  if (draft) {
    return view.kind === "question"
      ? `Enter sends the input as the answer · ${view.id}`
      : `Clear the input to answer with 1-${count} · or /approve ${view.id}`
  }
  return view.kind === "question"
    ? `1-${count} or ↑↓ Enter · type an answer + Enter · Esc rejects · ${view.id}`
    : `1-${count} or ↑↓ Enter · Esc denies · ${view.id} · mode ${mode}`
}

function GroupDetails(props: { view: PromptView; group: NonNullable<PromptView["group"]> }) {
  const { ui } = useApp()
  let scroll: ScrollBoxRenderable | undefined
  const page = (direction: -1 | 1): boolean => {
    if (!scroll || scroll.scrollHeight <= scroll.viewport.height) return false
    scroll.scrollBy(direction * pageStep(scroll.viewport.height))
    return true
  }
  ui.pageApprovalDetails = page
  onCleanup(() => { if (ui.pageApprovalDetails === page) delete ui.pageApprovalDetails })
  createEffect(on([() => props.view.id, () => props.group.subjectsLabel], () => {
    if (scroll) scroll.scrollTop = 0
  }))
  return (
    <scrollbox
      ref={(element: ScrollBoxRenderable) => { scroll = element }}
      width="100%"
      height={2 + props.view.body.length}
      flexShrink={0}
      scrollX={false}
    >
      <text width="100%" wrapMode="char" fg={colors.fg}>{props.group.pattern || " "}</text>
      <text height={1} wrapMode="none" fg={colors.muted}>{props.group.subjectsLabel}</text>
      <Show when={props.view.body.length > 0}>
        <box width="100%" flexDirection="column" border={["left"]} borderColor={colors.border} paddingLeft={1}>
          <For each={props.view.body}>
            {(line) => <text width="100%" wrapMode="char" fg={toneColor(line.tone)}>{line.text}</text>}
          </For>
        </box>
      </Show>
    </scrollbox>
  )
}

export function PromptDock() {
  const { store, controller } = useApp()
  const prompt = () => currentPrompt(store.state)
  return (
    <Show when={prompt()}>
      {(shown) => {
        const view = () => shown().view
        const index = () => store.promptIndex(view().id)
        const heading = () => `${view().kind === "question" ? "Question" : "Permission"}${view().total > 1 ? ` · ${view().position + 1} of ${view().total}` : ""}`
        return (
          <box
            width="100%"
            flexShrink={0}
            backgroundColor={colors.panel}
            flexDirection="column"
            paddingX={1}
          >
            <text height={1} wrapMode="none" fg={colors.warning}>{heading()}</text>
            <text height={1} wrapMode="none">
              <b style={{ fg: colors.fg }}>{view().headline}</b>
              <Show when={view().group}>{(group) => <span style={{ fg: colors.warning }}>{` · [${group().effect}]`}</span>}</Show>
            </text>
            <text height={1} wrapMode="none" fg={colors.muted}>{`asked by ${view().asker}`}</text>
            <Show when={view().group} fallback={
              <Show when={view().body.length > 0}>
                <box width="100%" flexDirection="column" border={["left"]} borderColor={colors.border} paddingLeft={1}>
                  <For each={view().body}>
                    {(line) => <text width="100%" height={1} wrapMode="none" fg={toneColor(line.tone)}>{line.text || " "}</text>}
                  </For>
                </box>
              </Show>
            }>
              {(group) => <GroupDetails view={view()} group={group()} />}
            </Show>
            <For each={view().options}>
              {(option, row) => (
                <text height={1} wrapMode="none" onMouseDown={() => controller.answer(shown().interaction, option.choice)}>
                  <span style={{ fg: row() === index() ? colors.focus : colors.fg }}>{`${row() === index() ? "▸" : " "} ${option.digit ?? row() + 1}  ${option.label}`}</span>
                  <span style={{ fg: colors.muted }}>{option.detail ? `  ${option.detail}` : ""}</span>
                </text>
              )}
            </For>
            <text height={1} wrapMode="none" fg={colors.muted}>{hint(view(), store.state.draft, modeDisplay(effectiveMode(store.state), store.state.permissionModes).text)}</text>
          </box>
        )
      }}
    </Show>
  )
}
