import { TextAttributes, type ScrollBoxRenderable } from "@opentui/core"
import { useTerminalDimensions } from "@opentui/solid"
import { createEffect, createMemo, createSignal, Index, Match, onCleanup, Show, Switch, untrack, type JSX } from "solid-js"
import { AppContext, useApp } from "../app/context"
import type { TranscriptScroller } from "../app/controller"
import type { SessionView } from "../app/sessionViews"
import { Transcript } from "../components/Transcript"
import { colors } from "../theme"
import { extensionManager, type HookTree, type HookTrees, type PanelEntry, type SurfaceView } from "./manager"
import { isTranscriptNode, type ExtensionAction, type JsonValue, type RenderNode, type TranscriptRenderNode } from "./wire"

export interface TreeHost { readonly slot?: () => JSX.Element; readonly onAction?: (action: ExtensionAction, point: { readonly x: number; readonly y: number }) => void; readonly transcript?: (node: TranscriptRenderNode) => JSX.Element }
export const containsTranscript = (n: RenderNode | undefined): boolean => Boolean(n && (isTranscriptNode(n) || ("children" in n && Array.isArray(n.children) && n.children.some(containsTranscript))))
const themed = (c: string | undefined) => c === undefined || c.startsWith("#") ? c : colors[c as "fg" | "focus" | "heading" | "link" | "activity" | "muted" | "error" | "warning" | "success" | "border"]
export function RenderTree(props: { node: RenderNode; host?: TreeHost; inRow?: boolean }): JSX.Element {
  const kind = () => isTranscriptNode(props.node) ? "transcript" : props.node.kind
  const renderChild = (item: () => RenderNode, inRow: boolean) => <RenderTree node={item()} {...(props.host ? { host: props.host } : {})} inRow={inRow} />
  return (
    <Switch>
      <Match when={kind() === "transcript"}>
        {(() => {
          const tn = () => props.node as TranscriptRenderNode
          return <Show when={props.host?.transcript} fallback={<box flexDirection="column" width="100%"><text wrapMode="none" fg={colors.muted}>{`[transcript: ${tn().sessionId} · ${tn().follow === false ? `scroll:${tn().scrollOffset ?? 0}` : "follow"}${tn().compact ? " · compact" : ""}]`}</text></box>}>{props.host!.transcript!(tn())}</Show>
        })()}
      </Match>
      <Match when={kind() === "slot"}>{props.host?.slot?.() ?? null}</Match>
      <Match when={kind() === "text"}>
        {(() => {
          const tn = () => props.node as Extract<RenderNode, { kind: "text" }>
          const link = () => (tn().action !== undefined && tn().style === undefined) || tn().style?.color === "link"
          const onMouseDown = (e: { button: number; x: number; y: number; stopPropagation(): void }) => {
            const a = tn().action, onA = props.host?.onAction
            if (a && onA && (e.button === 0 || e.button === 2)) { e.stopPropagation(); onA({ ...a, data: a.data ?? null, button: e.button === 2 ? "right" : "left" }, { x: e.x, y: e.y }) }
          }
          return (
            <text
              wrapMode={props.inRow ? "none" : "word"}
              flexShrink={props.inRow ? 0 : undefined}
              fg={themed(tn().style?.color) ?? (link() ? colors.link : colors.fg)}
              bg={tn().style?.background ? themed(tn().style?.background) : undefined}
              attributes={(tn().style?.bold ? TextAttributes.BOLD : 0) | (tn().style?.italic ? TextAttributes.ITALIC : 0) | (tn().style?.underline || link() ? TextAttributes.UNDERLINE : 0)}
              onMouseDown={onMouseDown}
            >
              {tn().text}
            </text>
          )
        })()}
      </Match>
      <Match when={kind() === "row"}>
        {(() => {
          const rn = () => props.node as Extract<RenderNode, { kind: "row" | "column" }>
          return <box flexDirection="row" gap={rn().gap ?? 0} width="100%" flexShrink={0}><Index each={rn().children}>{(item) => renderChild(item, true)}</Index></box>
        })()}
      </Match>
      <Match when={kind() === "column"}>
        {(() => {
          const cn = () => props.node as Extract<RenderNode, { kind: "row" | "column" }>
          const hasTr = createMemo(() => containsTranscript(cn()))
          return <box flexDirection="column" gap={cn().gap ?? 0} width="100%" flexGrow={hasTr() ? 1 : undefined} height={hasTr() ? "100%" : undefined}><Index each={cn().children}>{(item) => renderChild(item, false)}</Index></box>
        })()}
      </Match>
      <Match when={kind() === "box"}>
        {(() => {
          const bn = () => props.node as Extract<RenderNode, { kind: "box" }>
          return <box flexDirection="column" width="100%" padding={bn().padding ?? 0}><Show when={bn().title}>{(t) => <text height={1} flexShrink={0} wrapMode="none" fg={colors.heading}>{t()}</text>}</Show><Index each={bn().children}>{(item) => renderChild(item, false)}</Index></box>
        })()}
      </Match>
      <Match when={kind() === "table"}>
        {(() => {
          const tb = () => props.node as Extract<RenderNode, { kind: "table" }>
          const widths = createMemo(() => { const n = tb(); return n.columns.map((c, i) => Math.max(c.length, ...n.rows.map((r) => r[i]!.length))) })
          const line = (cells: readonly string[]) => { const w = widths(); return cells.map((c, i) => c.padEnd(w[i]!)).join("  ").trimEnd() }
          return <box flexDirection="column" width="100%"><text wrapMode="none" fg={colors.muted} attributes={TextAttributes.BOLD}>{line(tb().columns)}</text><Index each={tb().rows}>{(r) => <text wrapMode="none" fg={colors.fg}>{line(r())}</text>}</Index></box>
        })()}
      </Match>
      <Match when={kind() === "progress"}>
        {(() => {
          const pn = () => props.node as Extract<RenderNode, { kind: "progress" }>
          const label = () => { const n = pn(), share = n.total > 0 ? Math.max(0, Math.min(1, n.value / n.total)) : 0, filled = Math.round(share * 20); return `${n.label ? `${n.label} ` : ""}${"█".repeat(filled)}${"░".repeat(20 - filled)} ${Math.round(share * 100)}%` }
          return <text wrapMode="none" fg={colors.fg}>{label()}</text>
        })()}
      </Match>
    </Switch>
  )
}
export function hooked(trees: HookTrees, base: () => JSX.Element): JSX.Element {
  const tree = (h: HookTree, slot?: () => JSX.Element) => <RenderTree node={h.node} host={{ ...(slot ? { slot } : {}), onAction: (a, p) => void extensionManager.action(h.extension, { kind: "renderer", id: h.renderer }, a, p) }} />
  let content = trees.replace ? () => tree(trees.replace!) : base; for (const d of trees.decorators) { const slot = content; content = () => tree(d, slot) }; return content()
}
export function EmbeddedTranscript(props: { node: TranscriptRenderNode; scrollRef?: (el: ScrollBoxRenderable) => void; scroller?: (scroller: TranscriptScroller, mounted: boolean) => void }) {
  const app = useApp(), [view, setView] = createSignal<SessionView>(), isCur = () => app.store.state.selected?.id === props.node.sessionId, target = createMemo(() => !props.node.sessionId || isCur() ? undefined : JSON.stringify([app.store.state.serverUrl, app.store.state.selected?.id ?? "root", props.node.sessionId]))
  createEffect(() => { const k = target(); if (!k) { setView(undefined); return } const [srv, root, sid] = JSON.parse(k) as [string, string, string], next = untrack(() => app.controller.sessionViews.acquire(JSON.stringify([srv, root]), sid)); setView(next); onCleanup(next.release) })
  return <Show when={!isCur()} fallback={<Transcript secondary loadOlderMessages={app.controller.loadOlderMessages} {...(props.scrollRef ? { scrollRef: props.scrollRef } : {})} {...(props.scroller ? { scroller: props.scroller } : {})} />}><Show when={view()} keyed fallback={<text wrapMode="word" fg={colors.muted}>{`Loading transcript for ${props.node.sessionId}…`}</text>}>{(cur) => <AppContext.Provider value={{ ...app, store: cur.store, ui: {} }}><box width="100%" flexGrow={1} flexDirection="column"><Transcript secondary loadOlderMessages={cur.loadOlderMessages} {...(props.scrollRef ? { scrollRef: props.scrollRef } : {})} {...(props.scroller ? { scroller: props.scroller } : {})} /></box></AppContext.Provider>}</Show></Show>
}
function ExtensionSurface(props: { kind: "panel" | "pane"; keyId: string; instance?: string; view: () => SurfaceView; paddingX?: number; scrollRef?: (el: ScrollBoxRenderable) => void; transcript?: (n: TranscriptRenderNode) => JSX.Element }) {
  const at = props.keyId.lastIndexOf("#"), [ext, id] = [props.keyId.slice(0, at), props.keyId.slice(at + 1)], host: TreeHost = { onAction: (a, pt) => void extensionManager.action(ext, { kind: props.kind, id, ...(props.instance ? { instance: props.instance } : {}) }, a, pt), transcript: props.transcript ?? ((n) => <EmbeddedTranscript node={n} {...(props.scrollRef ? { scrollRef: props.scrollRef } : {})} />) }
  const hasTr = createMemo(() => containsTranscript(props.view().node))
  return <Show when={!hasTr()} fallback={<box width="100%" height="100%" flexGrow={1} flexDirection="column" paddingX={props.paddingX ?? 1}><Show when={props.view().node}>{(n) => <RenderTree node={n()} host={host} />}</Show></box>}><scrollbox {...(props.scrollRef ? { ref: props.scrollRef } : {})} width="100%" flexGrow={1} paddingX={props.paddingX ?? 1}><Show when={props.view().node} fallback={<text wrapMode="word" fg={props.view().error ? colors.error : colors.muted}>{props.view().error ?? "Loading…"}</text>}>{(n) => <RenderTree node={n()} host={host} />}</Show></scrollbox></Show>
}
export const ExtensionPanel = (p: { panelKey: string; width: number; height: number; paddingX?: number; scrollRef?: (el: ScrollBoxRenderable) => void; transcript?: (n: TranscriptRenderNode) => JSX.Element }) => <ExtensionSurface kind="panel" keyId={p.panelKey} view={() => extensionManager.panelView(p.panelKey, Math.max(1, Math.floor(p.width)), Math.max(1, Math.floor(p.height)))} {...p} />
export const ExtensionPane = (p: { paneKey: string; width: number; height: number; instance?: string; params?: JsonValue; paddingX?: number; scrollRef?: (el: ScrollBoxRenderable) => void; transcript?: (n: TranscriptRenderNode) => JSX.Element }) => <ExtensionSurface kind="pane" keyId={p.paneKey} view={() => extensionManager.paneView(p.paneKey, Math.max(1, Math.floor(p.width)), Math.max(1, Math.floor(p.height)), { ...(p.instance ? { instance: p.instance } : {}), ...(p.params !== undefined ? { input: p.params } : {}) })} {...p} />
export function ExtensionOverlay() {
  const { store } = useApp(), size = useTerminalDimensions()
  return <Show when={store.state.extensionOverlay} keyed>{(k) => { const isPane = () => extensionManager.panes().some((p) => p.key === k), title = () => extensionManager.panels().find((p) => p.key === k)?.title ?? extensionManager.panes().find((p) => p.key === k)?.title ?? k; return <box position="absolute" top={0} left={0} width="100%" height="100%" zIndex={50} border borderColor={colors.focus} titleColor={colors.heading} title={title()} backgroundColor={colors.bg} flexDirection="column"><Show when={isPane()} fallback={<ExtensionPanel panelKey={k} width={size().width - 4} height={size().height - 2} />}><ExtensionPane paneKey={k} width={size().width - 4} height={size().height - 2} /></Show></box> }}</Show>
}
export const ExtensionPanelBox = (p: { panel: PanelEntry | undefined; panelKey: string; width: number; height: number; highlighted?: boolean; scrollRef?: (el: ScrollBoxRenderable) => void }) => <box width="100%" height="100%" flexGrow={1} flexBasis={0} flexDirection="column" backgroundColor={colors.bg}><text height={1} flexShrink={0} wrapMode="none" fg={colors.heading}>{p.panel?.title ?? p.panelKey}</text><ExtensionPanel panelKey={p.panelKey} width={p.width - 2} height={p.height - 1} {...(p.scrollRef ? { scrollRef: p.scrollRef } : {})} /></box>
