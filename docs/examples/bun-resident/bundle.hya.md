---
kind: Bundle
schema_version: 2
identity:
  id: hya/docs-bun-resident
  version: 1.0.0
  publisher: hya
runtime:
  kind: js
  mode: managed
  entry: extensions/runtime.js
resources:
  tools:
    - id: echo
      path: tools/echo.json
agents:
  - id: docs-bun-resident
    role: main
    resource_view:
      allow:
        - echo
---

The healthy resident sidecar is activation-scoped and may keep volatile state; explicit stop and recovery semantics remain Harness-owned.
