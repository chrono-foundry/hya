# 0.57.2

## Changes

- **Every bundle hot-reloads.** Installing, upgrading, enabling, or disabling any bundle takes effect in a running backend, with no `hya server stop` and no restart. This covers native bundles with tools, hooks, rewriters, services, reducers, drivers, or the stream governor (such as `hya/multi-agent`), and provider bundles (such as `hya/openai-oauth`).
  - If a new version fails to load, the bundle command reports the error and the backend keeps the last working version.
  - `hya bundle install` with a running backend no longer fails with "required interface hya.native.v3.host.StreamGovernor revision 1 unavailable".
- **When a session uses new bundles.** A new session starts on the newest bundles.
  - An existing session keeps the stateless bundles it started with until you run `/reload` (or `/reload-bundles`) in it, or until it starts a turn after being idle longer than `bundles.session_idle_secs` (default 3600 seconds).
  - The TUI shows "newer bundles installed · /reload to use them" while a session is on older bundles.
  - Work that is already running keeps the bundle versions it started with.
- **Stateful bundles and provider bundles switch together.** Bundles with background services, reducers, drivers, shared storage, the governor, or model providers run one version at a time. Every session uses a new version from its next turn, or for providers from its next model request.
- **`hya server` in messages.** Hints, errors, and docs that still said `hya serve …` now name the current commands: `hya server start|stop|restart|status`, `hya server run`, and `hya relay …`.
