# 0.59.2

## Fixes

- **ChatGPT-plan sign-in and token refresh work again.**
  - Host OAuth token requests sent two `Content-Type` headers since 0.59.0, so OpenAI rejected refresh and sign-in with `400 invalid_request` and saved ChatGPT credentials stopped working once their access token expired. Token requests now send one header (#161).
- **`hya exec` and `hya -p` no longer fail after the reply with `projection reducer: hya/multi-agent: native status 14`.**
  - The headless runner shut down native bundles before it read the final transcript, so an uncached projection called a stopped reducer (often `hya/multi-agent` or `hya/compaction`). Bundles now stay loaded until headless shutdown (#162).
