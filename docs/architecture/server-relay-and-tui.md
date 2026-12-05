# Server, Relay & Frontend Internals

This page explains how `hya_backend::server` serves HTTP and gRPC from one port, how `hya-relay` encrypts remote connections without trusting the proxy, and how `packages/hya-tui` and `packages/hya-tui-web` render the UI.

---

## 1. Single-Port Dual-Protocol Server (`crates/hya-backend/src/server`)

`hya_backend::server::build` constructs one Axum router backed by `AppState` that serves **both** HTTP (`/v2/*` JSON, SSE, WebSocket) and `tonic` gRPC (`V2Grpc`) on the same TCP listener:

- **Protocol dispatch:** Incoming requests with `content-type: application/grpc*` dispatch to `V2Grpc`; everything else routes to `/v2` HTTP handlers.
- **Shared handlers:** `V2Grpc` is one tower service for every `hya.v2` rpc. `cargo run -p xtask -- gen-api` generates its table of unary rpcs (`grpc_generated.rs`) from `proto/hya/v2/*.proto` (`// hya.http:` annotations); each table rpc encodes its path, query, and body as protojson and calls the Axum handler in-process (`RelayControl` rpcs first check for a loopback peer). Streaming RPCs, `Invoke*BundleApi`, and `WaitTurn` are served directly in `grpc.rs`. The `WaitTurn` adapter runs the shared request admission checks and calls the same typed operation as HTTP. Live completion uses the admitted run outcome and follows active engine leases and `NativeService::is_session_busy` work until idle. Follow-ups scheduled out of band after idle by services that did not report pending work are separate turns. Historical waits use the last settled assistant outcome before the next durable user prompt.
- **Host allowlist guard (`host.rs`):** Rejects any HTTP `Host` or gRPC `:authority` outside `localhost`, `127.0.0.1`, `[::1]`, a specific `--bind` IP, or `--allow-host` names before CORS or route dispatch—blocking DNS-rebinding attacks from browsers.
- **Ephemeral session reaper (`ephemeral.rs`):** Speculatively created unused sessions (`ephemeral: true`) are automatically reaped ~5 seconds after their last `StreamSessionEvents` watcher disconnects (or 30 seconds on startup recovery) if no message, title, archive, or fork ever touched them.
- **Attachment and terminal services:** `Process` stays in the serving surface because the launcher and reconnect paths use `Health` and `GetBootstrap` before opening a session. `Pty` stays there because its bidirectional `StreamPty` and WebSocket frame contract require a streaming transport. `BundleApi` exposes unary invocations.

### Live event routing

The event hub routes live frames by scope before converting them. SSE and gRPC share the converted frame. Each frame caches its SSE event and protobuf payload independently on first use. Every recipient of a format reuses that encoding, and formats with no recipients incur zero encodes. The gRPC encoder copies the cached protobuf payload into Tonic’s output buffer for framing. Session-keyed workers preserve publication order within each session and can dispatch different sessions concurrently. Global subscribers receive engine frames in publication order. Each stream snapshots its source positions when it subscribes and applies its optional unsigned `sinceSeq` (`since_seq` in gRPC) to durable engine events. Live events have `seq = 0`. Slow streams receive a `resync` frame with their requested watermark when a buffer overruns. Engine frames and notices occupy separate buffers, so a burst of deltas cannot evict a catalog update or interaction notice.

The hub caches session parents from creation events and projection reads. A missing parent entry delays only lineage-dependent delivery. Global and owning-session subscribers receive interactions before ancestor resolution, and session engine frames are delivered before a sidebar root lookup. Each engine worker has an independent pending-work limit. If it drops work, only streams that could have received the dropped frames get a resync. A gap in the permission, question, or session-list source emits a resync. A gap in the catalog or Project source triggers a refresh of that list. When a notice queue signals resync, it discards its previously buffered notices so an older ask cannot override the client's refreshed pending interactions.

| Stream | Routing |
| --- | --- |
| `GET /v2/sessions/:id/events/stream` or gRPC `StreamSessionEvents` | The session's engine frames and interactions, plus process-wide notices. Set `includeDescendants=true` (`include_descendants` in gRPC) to include descendant interactions up to 32 parent links. |
| `GET /v2/events/stream` or gRPC `StreamGlobalEvents` | Engine frames from all sessions, interactions, and global notices. Set `interactionsOnly=true` (`interactions_only` in gRPC) for interactions, notices, and durable root-session list changes. Live engine deltas do not wake this stream. |

For example, `curl -N 'http://127.0.0.1:8080/v2/events/stream?interactionsOnly=true'` follows the updates used by the TUI sidebar. Both methods stream `hya.v2.StreamFrame` as protojson in SSE `data:` fields or as protobuf messages in gRPC response frames.

---

## 2. Blind Zero-Trust Relay (`crates/hya-backend/src/relay_net`)

`hya-relay` (`proto/hya/relay/v1`) has zero dependency on runtime crates and splits remote access into three roles:

```mermaid
sequenceDiagram
    participant TUI as Local TUI + Bridge<br/>(127.0.0.1:port + bridge token)
    participant Proxy as Untrusted hya proxy<br/>(Stateless Room Map)
    participant Host as Backend relay_host<br/>(inside hya server)

    Host->>Proxy: RegisterRoom (Ed25519 challenge signature + open_token hash)
    TUI->>Proxy: OpenStream (room_id + HMAC open_token over gRPC or WS)
    Proxy->>Host: Splice raw encrypted byte streams
    TUI<<->>Host: Noise_NKpsk0_25519_ChaChaPoly_BLAKE2s handshake
    TUI<<->>Host: Encrypted HTTP/1.1, SSE, PTY WS, or gRPC stream (Origin::Relay)
```

1. **Identity & Link (`hya://host/room?t=auto#x25519_pub.psk`):** Derived from `<db>.relay-identity.json` (`0600`). `room_id` is `base32(sha256(ed25519_pub))[..26]`. Rotating the link (`hya relay rotate`) swaps `psk` and updates the proxy's open-token hash live, cutting off old links at the proxy before they even reach your machine.
2. **Stateless `hya proxy`:** Verifies Ed25519 room ownership and HMAC open tokens, enforces room/stream/bandwidth caps, and splices ciphertext bytes over either HTTP/2 gRPC or WebSocket (`t=auto` probes gRPC first and falls back to WebSocket behind proxies that strip trailers).
3. **Loopback `hya bridge` & `Origin::Relay`:** The client bridge requires a random 256-bit `x-hya-bridge-token` on every local TCP connection so arbitrary local processes or web pages cannot hijack the tunnel. On the backend, decrypted requests carry `Origin::Relay`, which blocks browser `Origin`/`Sec-Fetch-*` headers, `Process.DisposeProcess`/`UpgradeProcess`, and loopback-only `RelayControl` RPCs.

---

## 3. OpenTUI Frontend (`packages/hya-tui`)

`packages/hya-tui` (Solid + `@opentui/solid` on Bun) is Hya's sole interactive UI:

- **Pure `hya.v2` transport:** Both `HyaClient` (HTTP/JSON+SSE under `/v2/*`) and `GrpcHyaClient` (`src/proto/hya/v2/*.proto`) speak exclusively `hya.v2`. Domain-specific endpoints (multi-agent roster/steer/archive, workflow listing/state/commands, channel inboxes) are never hardcoded in `packages/hya-tui`; bundles invoke their own endpoints through confined `BundleApi` calls.
- **Server projection is authoritative.** The TUI folds live text, durable part starts, and tool state changes into an overlay indexed by part ID. It publishes one shared, memoized transcript at most once every 16 ms. Within a projection revision, a sparse update replaces only the changed part objects in the ordered display array. A new projection or an ordered removal rebuilds the array. For example, `partStarted` creates a tool card, `tokensRecorded` records usage while the calls are pending, and `toolStateChanged` updates the cards as results arrive. Message boundaries and billed rounds request a `ListMessages` read (`GET /v2/sessions/{session}/messages`) once the stream is quiet and its known calls have finished. Updates that require the authoritative projection, such as a tool change on a finished message, can still request an independent read. On reconnect or a `resync` frame, the TUI drops suffixes of interrupted live parts and replays durable events with `ListEvents` (`GET /v2/sessions/{session}/events?sinceSeq=<cursor>`) from the last applied sequence. The curated session feed can skip sequence values belonging to other sessions or internal events. See [the stream contract](../protocol/README.md#step-2-subscribe-to-the-live-sse-event-stream).

- **Minimal core panes + dynamic bundle pane dispatch:** `src/state/panes.ts` and `src/components/paneRegistry.tsx` render only the five core panes (`conversation`, `composer`, `activity`, `status`, `layout`), delegate workspace slots (`projects`, `sessions`, `todos`, `context`, `jobs`) to `hya/basic-tui-components`, and dispatch all domain panes (`hya/multi-agent#subagents`, `hya/multi-agent#subagent-viewer`, `hya/workflow#workflows`, or third-party `<bundleId>#<paneId>`) generically via the `extension` pane kind.
- **v2-only layout persistence:** Saved `tui-state.json` `paneLayout` trees strictly require schema `version: 4` (n-ary containers with core/bundled/extension leaf kinds). Legacy v1→v2 `tui.json`/`tui.toml` migration lives exclusively in `crates/hya-backend/src/migration`, never in `packages/hya-tui`.
- **Hot supervisor reload:** Bare `hya` launches `packages/hya-tui` under a tiny wrapper (`src/supervisor.ts`). After `hya server restart` (or `/reload-tui`), the TUI restarts its own JS bundle in place while keeping your open session ID and unsent composer draft intact.
- **Confined TUI extensions:** Bundle `tui:` extensions (`api_version: 2`, `sdk: "2.0.0"`) run in a separate child process (`packages/hya-tui-sdk`) inside QuickJS WebAssembly VMs (64 MiB cap, 2s call deadline) or trusted JSC realms, wrapped in Linux Landlock + seccomp or macOS `sandbox_init`.
- **Zero-bundle bare startup (`hya --bare`):** When `GET /v2/tui-extensions` advertises an empty catalog, `ExtensionManager.settled()` resolves immediately without waiting for `hya/basic-tui-components`. `visiblePaneRoot` and `statusLineShown` gracefully collapse unavailable bundled sidebar panes (`projects`, `sessions`, `todos`, `context`, `jobs`, and `extension` panes) back to `chatPaneLayout()` (`conversation` + `activity` + `composer` + status line) with zero `"Loading…"` or missing-pane placeholders, while core overlays (`ProviderView`, `McpView`, `SkillsView`, `BundlesView`, `RulesView`, `DiffView`) remain operational.

---

## 4. Browser WebUI & PTY Host (`packages/hya-tui-web`)

`packages/hya-tui-web` is intentionally **generic**: it knows nothing about Hya's domain logic.

- For each browser tab on `http://127.0.0.1:3250`, it spawns `bun packages/hya-tui/src/main.ts ... --web-tab` on a real OS PTY (`Bun.spawn({ terminal })`) and exchanges `PtyClientFrame` / `PtyServerFrame` WebSocket messages with `xterm.js` in the browser.
- Standard terminal escape sequences drive browser features naturally: **OSC 0/2** sets `document.title`, **OSC 9/777** triggers deduplicated browser desktop `Notification`s when the tab is unfocused, **OSC 52** copies text to the clipboard, and dropped/pasted files upload to a `0700` temp directory and paste their quoted local paths into the PTY.
