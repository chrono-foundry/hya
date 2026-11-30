---
kind: Bundle
schema_version: 2
identity:
  id: hya/docs-bun-disjoint
  version: 1.0.0
  publisher: hya
runtime:
  kind: js
  mode: managed
  entry: extensions/alpha.js
resources:
  tools:
    - id: echo
      path: tools/echo.json
  hooks:
    - id: event
      path: hooks/event.json
agents:
  - id: docs-bun-alpha
    role: main
    resource_view:
      allow:
        - echo
    hook_refs:
      - event
---

Disjoint activation closure: this agent selects exactly one Bundle-local tool
and one Bundle-local hook, both backed by the same JS extension entrypoint.

A bundle defines one agent, so a second specialist ships as a second bundle with
its own closure. Install both; neither can reach the other's tools.
