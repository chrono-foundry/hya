---
kind: Bundle
schema_version: 2
identity:
  id: hya/docs-bun-transient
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
  - id: docs-bun-transient
    role: main
    resource_view:
      allow:
        - echo
---

Harness remains the agent and model loop; this activation sidecar supplies only the Bundle-local tools.
