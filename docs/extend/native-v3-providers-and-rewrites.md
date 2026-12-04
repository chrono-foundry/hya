# Native ABI v3 providers and rewrites

## Introduction

A native v3 provider bundle translates between Hya's normalized transcript and
an upstream API. The host owns HTTP, credentials, and SSE framing. An encoder
can retain normalized messages and rendered body slices across rounds. A
decoder consumes all complete SSE frames from one upstream read in one call
and flushes its state at EOF.

A context rewriter can inspect transcript measurements, spill selected tool
output, and stage a durable summary or eviction record. A post-write
normalizer runs while the writing tool still holds its file reservation.
These interfaces use the [v3 C service bindings](native-v3-services.md).

## Usage

Declare the provider capability in the native bundle manifest. For a rewrite
export declare `rewriters`, and for a post-write export declare `tools`.

```yaml
runtime:
  kind: native
  abi_version: 3
  library: native/libexample.so
  capabilities: [providers, rewriters, tools]
```

Register a `ProtocolRegistration` in `Handshake.Describe` and give it a unique
`kind` such as `acme-messages`. After installing and enabling the bundle,
reference that kind in `models.toml`.

```toml
schema_version = 1

[providers.example]
kind = "acme-messages"
base_url = "https://api.example.com/v1"

[[providers.example.models]]
id = "example-model"
```

Hya runs the rewriter exports in registration order before model rounds and
invokes `RewriteNow` for an explicit summarization request. A bundle can use
`Measure` to select a completed tool part, use `Spill` to capture its output as
`artifact://…`, then append an eviction event and a system summary before
calling `Complete`. A normalizer export runs automatically after a filesystem
`write`, `edit`, or the v3 ToolHost post-write effect and before file readback.

## Interface definitions

The protobuf source under `proto/hya/native/v3/` defines field types,
presence, and method IDs. Attachment references index the attachment table
of their own call or record.

### Provider protocol

| Interface and methods | Contract |
| --- | --- |
| `provider.Protocol.Encode` | The first call has no encoder handle. The reply supplies a nonzero handle, which subsequent calls echo. Apply `SegmentInvalidation` before replacements. System and tools each occupy slot 0. History slots are zero-based positions in the normalized transcript. An invalidation removes history starting at its revision. The host starts a fresh handle when the model, compatibility settings, or image support change. |
| `provider.Protocol.ReleaseEncoder` | Discard the handle and any retained segments, including on a route switch or turn close. |
| `provider.Protocol.OpenDecoder` | Return a decoder handle and the ID of a generation-scoped, lossless bundle-to-host conduit. Use the call's scope token when opening it. |
| `provider.Protocol.DecodeRead` | Sends one batch for each upstream read, including reads with no complete frames. `data` is the concatenated UTF-8 SSE data payload. `frame_offsets` contains little-endian uint32 end offsets into that attachment. The first frame starts at zero. The bundle pushes `DecodeRecord` slabs and returns `records_emitted`. |
| `provider.Protocol.ReleaseDecoder` | Discard the decoder after EOF, stream failure, or cancellation. |
| `provider.Protocol.CatalogRequest`, `CatalogParse` | Build the first GET from `base_url`. Build subsequent GETs from the first endpoint and returned `next_cursor`. The host bounds HTTP responses and pagination. Return normalized `ModelDescriptor` rows and omit the cursor on the last page. |
| `provider.Protocol.CompactRequest`, `CompactReply` | Available with `ProtocolRegistration.compact`. Return an encoded POST and parse the successful response into a JSON array in `marker`. A persisted native compact marker stores the upstream items and can carry a todo list across turns. |

A bundle must revisit rendered segments whose output changes when a new turn
begins. For example, a Messages codec drops prior-turn signed thinking and
moves the final `cache_control` breakpoint. An image-capable codec replaces
aged-out tool images with its history omission notice. The corresponding
normalized message may still occupy the same history slot.

Return a complete ordered `body_slices` list for each successful encode.
`bytes` supplies a new JSON body slice. `previous_index` refers to a slice
from the preceding successful encode on the same handle. Concatenating the
slices must yield the upstream JSON request. For a one-shot body,
`json_body` can carry a single JSON attachment. Large normalized bodies,
including message text, media and tool payloads, arrive as attachments. Any
body kept beyond the call needs bundle-owned storage.

`EncodedRequest.headers` supplies post-encode header mutations.
`auth_headers` binds a header name and value prefix to the call's
`RequestAuthority.bearer_token`. The host checks the token and applies the
actual credential when sending the same-origin HTTP request. The host
suppresses provider session headers on foreign gateway partitions and applies
explicitly configured request headers on the transport side.

A `DecodeRecord` contains one `ObserverEvent` and its local attachment table.
Use it for opaque reasoning data as well as ordinary event payloads. Emit only
model events for the bound session and assistant message. Preserve event
order and coalesce adjacent deltas for the same part. Wait for a writable
edge under conduit backpressure. At normal stream end the host sends a
separate `DecodeRead` with `eof = true` so the peer can flush pending events,
including encrypted reasoning. On a generic SSE error, the host first
delivers any events from frames preceding the error in that read.

### OAuth

Register `OAuthRegistration` with the linked `protocol_handle`, OAuth
type, defaults, loopback support, and exact allowed `http_origins`.
The bundle owns the protocol and PKCE state. `OAuth.Start` starts a login or
refresh and returns a nonzero flow handle. `OAuth.Advance` processes the
prompt or poll outcome. Echo the same handle through every step.
`OAuth.Release` retires it.

`OAuthHost.Post` sends form or JSON requests to declared origins. The host
removes access, refresh, ID, and explicitly selected secret response fields
before returning the public JSON. Use secret tokens in form fields and in
`OAuthHost.SaveCredential`. Return its receipt as the terminal
`OAuthStepResponse.credential`. Hya's login and refresh runners persist the
result through the existing serialized `auth.json` store.

OAuth and OAuthHost revision 2 carry issued client IDs and a stable host ID.
Set `SaveCredentialRequest.client_id` (optional string) when the issuer
returns a client ID. An empty value is treated as absent. The host saves it
in `auth.json` and passes it in `StartRequest.client_id` on refresh and when
`hya auth login --account <id>` signs in again to that saved account; other
logins start without a client ID. A refresh that omits the
client ID retains the previously stored one. Each login also receives
`StartRequest.host_id`, a string in lowercase `urn:uuid:<uuidv4>` form; a
refresh does not. The host creates `oauth-host-id` atomically on the first
login in the Hya data root with mode `0600` on Unix. An invalid file causes
login to fail with the file path in the error.

When a JSON HTTP response contains an `id_token` with a JWT object payload,
`PostResponse.public_body` includes its decoded claims as `id_token_claims`.
The raw token remains opaque. The claims are unverified, so the bundle
applies its issuer's validation rules.

Set `OAuthRegistration.loopback_only` to `true` for a flow that always uses
the localhost callback. Such a registration must also set `supports_loopback`
to `true` and accepts an explicit `--loopback`. For loopback-only flows and
other flows invoked with `--loopback`, the host binds `127.0.0.1:1455` and
passes `http://127.0.0.1:1455/auth/callback` as `redirect_uri` for OAuth revision 3.
Earlier revisions receive `http://localhost:1455/auth/callback`. A loopback
prompt supplies the expected callback state. The host validates it, mints a
token for the authorization code, and passes it as `redirect_token` on
`Advance`. `AdvanceRequest.redirect_params` is a string-to-string map of the
remaining callback query parameters after removing `code` and `state`.
For example, a bundle can read the issued `client_id` and granted `scope`
from that map before exchanging the code. If the callback has valid state
and no code, the host includes the provider's `error` value when present.
Canceling the login or reaching its deadline closes the listener.

OAuth revision 3 uses a `Describe` export with interface
`hya.native.v3.provider.OAuth` (ID 202), revision 3, and the same handle as
the `OAuthRegistration`. Set `supports_revoke` on that registration to
opt into `OAuth.Revoke` (method 4). The request carries the issued
`client_id` and a host-scoped `credential_token` for the saved refresh
token. Use the token as a secret form value in `OAuthHost.Post`. During
revocation this call returns the HTTP status, including for empty or
non-JSON responses. Return `revoked` on confirmation or `poll_after_millis`
to retry through `Advance`. The host bounds the revoke to 60 seconds
and releases the flow once its handle is known.

On a revision 3 login with `--account <id>`, `StartRequest.login_hint`
contains the saved email when available. `StartRequest.id_token_hint`
is an opaque token supplied only if the account still has a retained
ID token. In the prompt, put the query name and its opaque token in
`OAuthPrompt.secret_query`. The host requires exactly one entry
named `id_token_hint` with the current flow's hint token. The prompt URL must
carry `response_type=code` and the same `client_id` that was sent to `Start`. It URL-encodes the resolved value in
the browser URL, and prints the base URL without the secret parameters.
The ID-token hint token is scoped to the browser prompt.

### Rewriter and post-write normalizer

| Interface and methods | Contract |
| --- | --- |
| `bundle.Rewriter.BeforeRound`, `RewriteNow` | `RewriteContext` gives session, model, revision, workdir, pressure, and a `rewrite_token`. Echo the scope token in reverse call headers. Return `log_changed` for a successful staged mutation. |
| `host.RewriteHost.Measure` | Takes the rewrite token. Returns message and part identifiers, body sizes and estimated message tokens with the transcript revision. The reply covers the whole scoped transcript and is not bound by the 64 KiB control-message cap. |
| `host.RewriteHost.ReadTranscript` | Reads up to 64 normalized messages per page. Use `next_cursor` for further pages. The default mask and `messages` return content and attachments. `messages.message_id` selects identifiers. |
| `host.RewriteHost.Spill` | Takes the rewrite token and a message and part ID. Stores a completed tool output under `.hya/tool-output` and returns its `artifact://` URI and byte count. |
| `host.RewriteHost.Append`, `Complete` | Stage events in call order and seal the batch. The host appends them together through the originating actor's session log if the callback succeeds and reports a changed log. The batch can include the caller's extension events, new system summary events, and context-compaction markers. |
| `host.RewriteHost.CompactWindow` | Takes the rewrite token. Use the current transcript and the bound model for route-native compaction. The returned text attachment contains the self-contained marker with any carried todos. An absent marker indicates that the route has no native compact window. |
| `host.RewriteHost.BeforeCompaction`, `AfterCompaction` | Invoke the existing hooks in the rewrite session. The host issues the after hook after committing the staged events. |
| `bundle.PostWrite.Normalize` | Receives its export handle, reservation token, workdir, and file path. Mutate only the supplied file and return `modified` and any `warnings`. Do not acquire that file's host lock. The host signals cancellation at the tool's cancellation or after at most 30 seconds, capped by the run's remaining time, and retains the reservation until the peer acknowledges termination. |
