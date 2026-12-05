import { BoxRenderable, CodeRenderable, StyledText, SyntaxStyle, TextAttributes, TextRenderable, bold, fg, type MarkdownOptions, type MarkdownRenderable, type Renderable, type ScrollBoxRenderable } from "@opentui/core"
import { useRenderer } from "@opentui/solid"
import { createEffect, createMemo, createSignal, For, Match, on, onCleanup, Show, Switch, type JSX } from "solid-js"
import { startupInput, useApp, type TranscriptScroller } from "../app/controller"
import { foldAttachments, foldedAttachments, formatBytes } from "../composer/input"
import { extensionManager, type HookCard, type ToolCallInput } from "../extensions/manager"
import { hooked } from "../extensions/renderTree"
import { messageBlockGap, pageStep, parseSkillBlock, reasoningExpanded, reasoningLabel, ScrollFollow, skillBlockLabel, toolExpanded, transcriptViews, type Block, type MessageView, type Tone, type ToolStatus, mainContent, startupLines, type LineTone } from "../state/store"
import { colors, currentTheme, diffColors, syntaxStylesFor, themeName, toolColors } from "../theme"

export const spinnerFrames = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"] as const
const [spinnerFrame, setSpinnerFrame] = createSignal(0); let spinnerUsers = 0, spinnerTimer: ReturnType<typeof setInterval> | undefined
export function useSpinner(): () => string {
  if (spinnerUsers++ === 0) spinnerTimer = setInterval(() => setSpinnerFrame((v) => (v + 1) % spinnerFrames.length), 100)
  onCleanup(() => { if (--spinnerUsers === 0 && spinnerTimer) { clearInterval(spinnerTimer); spinnerTimer = undefined } })
  return () => spinnerFrames[spinnerFrame()]!
}
const paintedNodes = new WeakMap<Renderable, string>()
export function paintSelection(root: Renderable, color: string) { for (const stack: Renderable[] = [root]; stack.length;) { const n = stack.pop()!; if ("selectionBg" in n && paintedNodes.get(n) !== color) { (n as Renderable & { selectionBg: string | undefined }).selectionBg = color; paintedNodes.set(n, color) }; stack.push(...n.getChildren()) } }

const sharedSyntax = new Map<string, SyntaxStyle>()
export const markdownSyntaxStyle = () => { const t = currentTheme(); let s = sharedSyntax.get(t.name); if (!s) sharedSyntax.set(t.name, (s = SyntaxStyle.fromStyles(syntaxStylesFor(t)))); return s }
const mdRenderNode: NonNullable<MarkdownOptions["renderNode"]> = (token, context) => {
  if (token.type !== "code") return undefined; const code = context.defaultRender() as CodeRenderable | null; if (!code) return undefined
  code.drawUnstyledText = true; code.marginTop = code.marginBottom = 0
  const box = new BoxRenderable(code.ctx, { width: "100%", flexDirection: "column", flexShrink: 0, backgroundColor: colors.panel, paddingX: 1, marginBottom: 1 }), lang = typeof token.lang === "string" ? token.lang.trim().split(/\s+/)[0] : ""
  if (lang) box.add(new TextRenderable(code.ctx, { content: lang, fg: colors.muted, height: 1 })); box.add(code); return box
}
Object.assign(mdRenderNode, { codeBlockOnly: false })

function visibleStreamingText(text: string): string {
  const ls = text.lastIndexOf("\n") + 1; if (!/^ {0,3}#{1,6}[ \t]*$/.test(text.slice(ls))) return text
  let fence: { m: string; l: number } | undefined
  for (const line of text.slice(0, ls).split("\n")) { const f = /^ {0,3}(`{3,}|~{3,})(.*)$/.exec(line); if (!f) continue; if (!fence) fence = { m: f[1]![0]!, l: f[1]!.length }; else if (fence.m === f[1]![0]! && f[1]!.length >= fence.l && !f[2]?.trim()) fence = undefined }
  return fence ? text : text.slice(0, ls)
}
export function Markdown(props: { text: string; streaming?: boolean }) {
  let view: MarkdownRenderable | undefined; const previewed = new WeakMap<CodeRenderable, string>()
  createEffect(() => {
    const text = props.text, streaming = props.streaming ?? false; if (!view) return; view.streaming = streaming
    const visible = streaming ? visibleStreamingText(text) : text
    if (view.content !== visible) { if (!streaming) view._parseState = null; view.content = visible }
    if (streaming) for (const b of view._blockStates) if (b.token.type === "heading" && b.renderable instanceof CodeRenderable && b.token.text) { const sig = `${colors.heading}\0${b.token.text}`; if (previewed.get(b.renderable) !== sig) { previewed.set(b.renderable, sig); b.renderable.updateStreamingPreview(b.renderable.content, new StyledText([bold(fg(colors.heading)(b.token.text))])) } }
  })
  createEffect(on(themeName, () => { if (!view) return; view.syntaxStyle = markdownSyntaxStyle(); view.fg = colors.fg; view.clearCache() }, { defer: true }))
  return <markdown ref={(el: MarkdownRenderable) => (view = el)} syntaxStyle={markdownSyntaxStyle()} fg={colors.fg} conceal renderNode={mdRenderNode} internalBlockMode="top-level" width="100%" />
}

export function KeyedFor<T extends { id: string }>(props: { each: T[]; children: (item: () => T, index: () => number) => JSX.Element }) {
  const ids = createMemo(() => props.each.map((i) => i.id), [], { equals: (a, b) => a.length === b.length && a.every((id, i) => id === b[i]) }), byId = createMemo(() => new Map(props.each.map((i) => [i.id, i])))
  return <For each={ids()}>{(id, index) => { const item = createMemo((last: T | undefined) => byId().get(id) ?? last, undefined); return props.children(() => item()!, index) }}</For>
}
export const toneColor = (t: Tone) => t === "add" ? diffColors.add : t === "remove" ? diffColors.remove : t === "hunk" ? diffColors.hunk : t === "error" ? colors.error : t === "fg" ? colors.fg : colors.muted
const attachText = (b: Extract<Block, { kind: "attachment" }>) => { const n = b.size !== undefined ? Number(b.size) : undefined, d = [b.mime, n !== undefined && Number.isFinite(n) ? formatBytes(n) : undefined].filter(Boolean).join(" · "); return `↳ attachment · ${b.name}${d ? ` · ${d}` : ""}` }
const RunningIcon = () => { const f = useSpinner(); return <span style={{ fg: colors.activity }}>{f()}</span> }
const StatusIcon = (p: { status: ToolStatus | "waiting" }) => p.status === "running" ? <RunningIcon /> : <span style={{ fg: p.status === "done" ? toolColors.done : p.status === "failed" ? colors.error : p.status === "waiting" ? colors.warning : colors.muted }}>{p.status === "done" ? "✓" : p.status === "failed" ? "✗" : p.status === "waiting" ? "◌" : "○"}</span>

function BaseToolCard(props: { presentation?: HookCard | undefined; block: Extract<Block, { kind: "tool" }> }) {
  const { store } = useApp(), card = () => props.block.card, expanded = () => toolExpanded(store.state, props.block, props.presentation?.expandedByDefault)
  const waiting = () => card().status !== "done" && card().status !== "failed" && props.block.callId !== undefined && store.state.interactions.some((i) => i.payload?.callId === props.block.callId)
  return (
    <box width="100%" flexDirection="column" paddingLeft={1} paddingRight={1} onMouseDown={() => store.toggleTool(props.block.id, expanded())}>
      <text height={1} wrapMode="none" fg={colors.fg}>{card().tool}</text>
      <box width="100%" height={1} flexDirection="row"><text flexShrink={0} height={1} wrapMode="none"><StatusIcon status={waiting() ? "waiting" : card().status} /><span style={{ fg: colors.fg }}> </span></text><text flexGrow={1} flexShrink={1} height={1} wrapMode="none" fg={colors.muted}>{waiting() ? "awaiting approval" : props.presentation?.statusChip ?? ""}</text><text flexShrink={0} height={1} wrapMode="none" fg={colors.muted}>{card().duration ? ` ${card().duration}` : ""}</text></box>
      <Show when={!expanded()} fallback={<text width="100%" wrapMode="word" fg={colors.muted}>{props.presentation?.summary ?? (card().displayArgs || card().args || "{}")}</text>}><text width="100%" height={1} wrapMode="none" fg={colors.muted}>{props.presentation?.summary ?? (card().summary || card().displayArgs || card().args || "{}")}</text></Show>
      <Show when={expanded() && Boolean(props.presentation?.body || (!props.presentation && (card().output ?? card().body).length) || card().error)}><box width="100%" flexDirection="column" border={["left"]} borderColor={colors.border} paddingLeft={1}><text width="100%" height={1} wrapMode="none" fg={colors.border}>────────────────</text><Show keyed when={props.presentation?.body} fallback={<For each={props.presentation ? [] : card().output ?? card().body}>{(l) => <text width="100%" wrapMode="none" fg={toneColor(l.tone)}>{l.text || " "}</text>}</For>}>{(body) => hooked({ replace: body, decorators: [] }, () => null)}</Show><Show when={card().error}><text width="100%" wrapMode="word" fg={colors.error}>{card().error}</text></Show></box></Show>
    </box>
  )
}
function ToolCard(props: { block: Extract<Block, { kind: "tool" }> }) {
  const blockId = createMemo(() => props.block.id)
  createEffect(() => { const id = blockId(); extensionManager.retainToolSlot(id); onCleanup(() => extensionManager.releaseToolSlot(id)) })
  const input = createMemo((): ToolCallInput => { const c = props.block.card; let args: ToolCallInput["input"]; try { args = c.args ? JSON.parse(c.args) : undefined } catch { args = c.args }; const output = (c.output ?? c.body).map((l) => l.text).join("\n"); return { id: props.block.id, tool: c.tool, summary: c.summary, status: c.status === "done" ? "completed" : c.status === "failed" ? "error" : c.status, ...(args === undefined ? {} : { input: args }), ...(output ? { output } : {}), ...(c.error ? { error: c.error } : {}) } })
  const trees = createMemo(() => extensionManager.toolCall(input(), props.block.card.resultJson)), base = () => <BaseToolCard {...props} presentation={trees().card} />
  return <Show when={Boolean(trees().replace || trees().decorators.length)} fallback={base()}>{hooked(trees(), base)}</Show>
}
function UserMessage(props: { view: MessageView }) {
  const raw = () => props.view.blocks.map((b) => b.kind === "text" ? b.text : "").filter(Boolean).join("\n"), [unfolded, setUnfolded] = createSignal(false)
  const skill = createMemo(() => parseSkillBlock(raw())), plain = () => skill() ? (skill()?.request ?? "") : raw(), folds = createMemo(() => foldedAttachments(plain()).length > 0), text = () => folds() && !unfolded() ? foldAttachments(plain()) : plain()
  return (
    <box width="100%" flexDirection="column" border={["left"]} borderStyle="heavy" borderColor={props.view.queued ? colors.muted : colors.border} backgroundColor={colors.panel} paddingLeft={1} paddingRight={1}>
      <Show when={skill()}>{(b) => <box width="100%" flexDirection="column" onMouseDown={() => setUnfolded(!unfolded())}><text height={1} wrapMode="none" fg={colors.heading}>{skillBlockLabel(b(), unfolded())}</text><Show when={unfolded()}><text width="100%" wrapMode="word" fg={colors.muted}>{b().content}</text></Show></box>}</Show>
      <box width="100%" flexDirection="row" onMouseDown={() => { if (folds()) setUnfolded(!unfolded()) }}><Show when={text()}><text flexGrow={1} wrapMode="word" fg={props.view.queued ? colors.muted : colors.fg}>{text()}</text></Show><Show when={props.view.queued}><text flexShrink={0} fg={colors.muted}> queued</text></Show></box>
      <For each={props.view.blocks.filter((b): b is Extract<Block, { kind: "attachment" }> => b.kind === "attachment")}>{(b) => <text wrapMode="word" fg={colors.muted}>{attachText(b)}</text>}</For>
    </box>
  )
}
export function MessageItem(props: { view: MessageView; first: boolean }) {
  const { store } = useApp(), cardGap = (prev: Block | undefined, b: Block) => Boolean(prev && (messageBlockGap(prev, b) || ((prev.kind === "tool") !== (b.kind === "tool") && (prev.kind === "text" || b.kind === "text"))))
  return (
    <box width="100%" flexDirection="column" flexShrink={0} marginTop={props.first ? 0 : 1}>
      <Switch>
        <Match when={props.view.role === "user"}><UserMessage view={props.view} /></Match>
        <Match when={props.view.role === "system" || props.view.role === "divider"}><text width="100%" wrapMode="word" fg={props.view.tone === "warning" ? colors.warning : colors.muted}>{props.view.blocks.map((b) => b.kind === "text" ? b.text : "").filter(Boolean).join("\n")}</text></Match>
        <Match when={props.view.role !== "user" && props.view.role !== "system" && props.view.role !== "divider"}>
          <box width="100%" flexDirection="column">
            <text height={1} wrapMode="none"><Show when={props.view.streaming && props.view.blocks.length === 0} fallback={<span style={{ fg: colors.muted }}>● </span>}><RunningIcon /><span style={{ fg: colors.muted }}> </span></Show><b style={{ fg: colors.heading }}>{props.view.role === "assistant" ? props.view.agent || "assistant" : props.view.role}</b><span style={{ fg: colors.muted }}>{props.view.role === "assistant" && props.view.model ? ` · ${props.view.model}` : ""}</span></text>
            <KeyedFor each={props.view.blocks}>{(block, index) => (
              <box width="100%" flexDirection="column" marginTop={cardGap(props.view.blocks[index() - 1], block()) ? 1 : 0}>
                <Switch>
                  <Match when={block().kind === "text" && block()}>{(b) => <Markdown text={(b() as Extract<Block, { kind: "text" }>).text} streaming={props.view.streaming} />}</Match>
                  <Match when={block().kind === "reasoning" && block()}>{(b) => { const r = () => b() as Extract<Block, { kind: "reasoning" }>, exp = () => reasoningExpanded(store.state, r().id); return <box width="100%" flexDirection="column" marginBottom={exp() ? 1 : 0} onMouseDown={() => store.toggleReasoning(r().id)}><text height={1} wrapMode="none" fg={colors.muted}>{reasoningLabel(r(), exp())}</text><Show when={exp()}><box width="100%" border={["left"]} borderColor={colors.border} paddingLeft={1}><text wrapMode="word" fg={colors.muted} attributes={TextAttributes.ITALIC}>{r().text}</text></box></Show></box> }}</Match>
                  <Match when={block().kind === "tool" && block()}>{(b) => <ToolCard block={b() as Extract<Block, { kind: "tool" }>} />}</Match>
                  <Match when={block().kind === "attachment" && block()}>{(b) => <text fg={colors.muted}>{attachText(b() as Extract<Block, { kind: "attachment" }>)}</text>}</Match>
                </Switch>
              </box>
            )}</KeyedFor>
            <Show when={props.view.notice}>{(n) => <text wrapMode="word" fg={n().kind === "error" ? colors.error : colors.warning}>{n().text}</text>}</Show>
          </box>
        </Match>
      </Switch>
    </box>
  )
}

const startupTone = (t: LineTone) => t === "warning" ? colors.warning : t === "heading" ? colors.heading : colors.muted
export function StartupBlock() {
  const { store, controller } = useApp(), [width, setWidth] = createSignal(80); let box: BoxRenderable | undefined
  const lines = createMemo(() => { const s = store.state.structure.startup; return !s.enabled ? startupLines({ notices: store.state.startupNotices }, { ...s, sections: [] }, width()) : startupLines(startupInput(store.state, controller.registry.names()), s, width()) })
  return <Show when={lines().length > 0}><box ref={(el: BoxRenderable) => (box = el)} width="100%" flexDirection="column" flexShrink={0} paddingBottom={1} onSizeChange={() => { if (box && box.width > 0) setWidth(box.width) }}><For each={lines()}>{(l) => <text width="100%" wrapMode="word" fg={startupTone(l.tone)}><Show when={l.label && l.text.startsWith(l.label)} fallback={l.text}><span style={{ fg: colors.heading }}>{l.label}</span>{l.text.slice(l.label!.length)}</Show></text>}</For></box></Show>
}
export function Transcript(props: { secondary?: boolean; scroller?: (scroller: TranscriptScroller, mounted: boolean) => void } = {}) {
  const { store, controller, ui } = useApp(), renderer = useRenderer(), views = createMemo(() => transcriptViews(store.state)), empty = createMemo(() => mainContent(store.state))
  const [unseen, setUnseen] = createSignal(false), follow = new ScrollFollow(); let scroll: ScrollBoxRenderable | undefined
  const scroller: TranscriptScroller = { page(dir) { if (!scroll) return; scroll.scrollBy(dir * pageStep(scroll.viewport.height)); if (!props.secondary && dir < 0 && scroll.scrollTop <= 2 && store.state.hasOlderMessages) void controller.loadOlderMessages() }, top() { if (scroll) scroll.scrollTop = 0; if (!props.secondary && store.state.hasOlderMessages) void controller.loadOlderMessages() }, bottom() { if (scroll) scroll.scrollTop = scroll.scrollHeight } }
  if (!props.secondary) ui.transcript = scroller; props.scroller?.(scroller, true)
  const onFrame = async () => { if (!scroll || scroll.isDestroyed) return; const st = follow.observe({ scrollTop: scroll.scrollTop, scrollHeight: scroll.scrollHeight, viewportHeight: scroll.viewport.height }); if (st.unseen !== unseen()) setUnseen(st.unseen); if (!props.secondary && store.state.hasOlderMessages && scroll.scrollHeight > scroll.viewport.height && scroll.scrollTop <= 2) void controller.loadOlderMessages() }
  renderer.setFrameCallback(onFrame); onCleanup(() => { renderer.removeFrameCallback(onFrame); if (ui.transcript === scroller) ui.transcript = undefined; props.scroller?.(scroller, false) })
  createEffect(on(() => store.state.followTick, () => scroller.bottom(), { defer: true }))
  createEffect(on(createMemo(() => store.state.selected?.id), () => { follow.reset(); setUnseen(false); scroller.bottom() }, { defer: true }))
  return (
    <box width="100%" flexGrow={1} flexBasis={0} flexDirection="column" backgroundColor={colors.bg}>
      <Show when={!props.secondary && store.state.selected?.parent}><box width="100%" height={1} flexShrink={0} backgroundColor={colors.panel} paddingX={1}><text height={1} wrapMode="none"><span style={{ fg: colors.warning }}>Viewing child session</span><span style={{ fg: colors.muted }}> · Esc returns · read-only</span></text></box></Show>
      <scrollbox ref={(el: ScrollBoxRenderable) => (scroll = el)} width="100%" flexGrow={1} stickyScroll stickyStart="bottom" paddingLeft={1} paddingRight={1} paddingTop={1} verticalScrollbarOptions={{ trackOptions: { backgroundColor: colors.bg, foregroundColor: colors.border } }}>
        <Show when={!props.secondary}><StartupBlock /></Show>
        <Show when={empty()}><text width="100%" fg={colors.muted}>{empty()}</text></Show>
        <Show when={!props.secondary && store.state.hasOlderMessages}><text width="100%" fg={colors.muted}>↑ Scroll up for earlier messages</text></Show>
        <KeyedFor each={views()}>{(view, index) => <MessageItem view={view()} first={index() === 0} />}</KeyedFor>
      </scrollbox>
      <Show when={unseen()}><box position="absolute" bottom={0} right={2} height={1} backgroundColor={colors.panel} paddingX={1}><text fg={colors.muted} wrapMode="none">↓ New messages below · End jumps</text></box></Show>
    </box>
  )
}
