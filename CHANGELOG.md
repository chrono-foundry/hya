# 0.61.0

## Highlights

- **OAuth flows and `oauth_type` credential forwarding for JS process providers (#189).**
  - Extended the JS process provider JSON-RPC 2.0 protocol with `provider/oauth_start`, `provider/oauth_exchange`, `provider/oauth_refresh`, and `provider/oauth_revoke`, plus `ProviderOAuthInfo` registration metadata and `oauth_type` on `ProviderCredentialWire`, enabling bundles such as `hya/provider-anthropic` to provide `hya auth login anthropic --oauth claude-plan`.
  - Added `ProcessProviderAuthFlow` with validated `https://` `authorize_origins`, ephemeral loopback callback handling, deadline-bounded `--no-browser` manual `code#state` / callback-URL entry, strict state & duplicate-parameter checks, automatic refresh-token rotation with metadata preservation, and RFC 3339 expiry validation.
  - Updated `xtask gen-plugin` and both generated TypeScript plugin adapter wire contracts (`hya-plugin-bun` and `hya-plugin-claude`) to expose all OAuth RPC types and `oauth_type`.

## Fixes

- **OAuth token refresh during catalog discovery & probes, secret redaction, and logout reporting (#189).**
  - Model catalog discovery (`hya model list --refresh`) and account probes now refresh expired OAuth access tokens via account-scoped `ensure_token_for` before calling `provider/models`, preserving `Credentialed` status on transient refresh outages while reporting `AuthRequired` on revoked grants.
  - Redacted secret fields across OAuth RPC and route credential `Debug` implementations, and distinguished unavailable provider flows from explicitly local-only (`supports_revoke: false`) logout flows.
