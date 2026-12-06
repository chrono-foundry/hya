# Subagents & Multi-Agent Teams

When a job has several independent parts—like searching five folders at once, fixing two modules in parallel, or running a separate code review—Hya doesn't have to cram everything into one giant conversation. Instead, your main agent can spin up **helper agents** (*subagents*) to handle pieces of the job in their own clean context windows and report back.

![Subagent Lifecycle](../assets/hya-subagent-lifecycle.svg)

---

## Built-in agent roles

Out of the box, Hya comes with five user-facing agent roles:

| Agent ID | Role | What it can do |
| --- | --- | --- |
| **`hya-main`** *(default)* | Main chat | Full coding agent—can read, edit, run commands, and delegate to helpers. |
| **`hya-plan`** | Main chat | **Read-only planner.** Explores code and writes a plan without touching files or running shell commands. Switch to it anytime with `/agent hya-plan`. |
| **`hya-task`** | Helper (`task` default) | General-purpose worker that can read, edit, run tests, and spawn one more layer of helpers if needed. |
| **`hya-scout`** | Helper | **Fast read-only researcher.** Searches and reads files quickly so your main chat doesn't fill up with raw search logs. |
| **`hya-reviewer`** | Helper | **Code reviewer.** Reads diffs and runs check commands, but is blocked from editing files. |

> **Tip:** Want `hya-scout` to run on a fast, cheap model while `hya-main` uses your strongest reasoning model? Open **`/agent`**, select `hya-scout`, and press **`m`** to give it its own model! You can also pin it in `config.toml` under `agents.<id>.model`, which applies by Agent id whatever bundle provides the agent.

New sessions run the default agent: the `default_agent` of the enabled bundle that declares one (`hya-main`, from `hya/core-agents`), unless `default_agent` in `config.toml` picks another. With no such bundle enabled (for example `hya --bare`), the default is the core's minimal `hya-bare` agent.

---

## How helper agents work

You don't need special syntax to use helpers—just ask naturally:

```text
Use two scout subagents in parallel: have one trace how auth tokens are issued, and have the other check how rate limiting works. Then summarize both.
```

Behind the scenes:

1. **Each helper gets a name** like `main/hya-scout-suzuran` and its own session log.
2. **Helpers work in the background** while the parent waits with `wait` (or continues other work). Up to two nested layers of helpers are supported (`main` → child → grandchild).
3. **Sleeping costs zero tokens.** When a helper finishes and calls `report`, Hya saves a short state summary (*handoff*) and puts the helper to sleep (*archived*).
4. **Follow-ups wake the same helper back up.** If your main agent (or you!) sends a follow-up question to `main/hya-scout-suzuran`, Hya wakes that exact helper back up with its saved handoff summary instead of starting from scratch.

---

## Watching and steering helpers (`/subagents`)

A `task` tool card in your chat lists the helpers it started: each one's session title, its live status (running, waiting for approval, done, failed), and what it reports doing. Click a helper to open its session; **Esc** brings you back. Run **`/subagents`** to open the **Subagents panes** right beside your conversation.

- **Browse live & finished helpers:** Use **Up/Down** in the selector pane to read any helper's live transcript on the right. Press **`Ctrl+A`** (or `/subagents archived`) to show helpers that already finished and archived.
- **Steer a helper directly:** Press **`s`** (or run `/subagents steer <session> <message>`) to send a direct instruction to a helper—this works even if the helper already finished and went to sleep!
- **Stop a runaway helper:** Press **`Esc`** on an empty input box (or `/subagents interrupt <session>`) to stop a running helper without killing your main chat.

---

## How agents talk to each other (Vertical Channels)

To prevent a noisy free-for-all where ten helpers talk over each other, Hya keeps agent messaging strictly **parent ⇄ child**:

- **Direct message (`#DM-...`):** Every parent and child share a private 1-on-1 channel created when the child starts.
- **Unit broadcast (`#announce-...`):** A parent can broadcast one update to all of its direct children at once. Sibling helpers never message each other sideways—everything flows cleanly through their parent.

---

## Tuning subagent limits (`bundles/hya/multi-agent.toml`)

Multi-agent orchestration (`task`, `list_agents`, `search_agent`, `archive`, `wait`, the `hya-task`/`hya-scout`/`hya-reviewer` agents, and the `/members`, `/archive`, `/steer` Bundle APIs) is provided by the built-in `hya/multi-agent` native bundle. You can disable it in `~/.config/hya/config.toml` with `bundles.builtin.disable = ["hya/multi-agent"]` (or `--bare`), or adjust its team budgets in `~/.config/hya/bundles/hya/multi-agent.toml`:

```toml
[subagents]
per_run_budget = 1024        # Max live members under one team root, including parked actors
per_team_turn_budget = 1024  # Max resident turns per team root
per_team_message_budget = 1024 # Max mail events per team root
```

The host's `[admission]` policy controls simultaneous turns and provider
streams through separate pools for roots, children, and grandchildren.
With the default host policy, the depth-1 pool allows at least 200
simultaneous streams (reaching 256 at 16 or more available logical CPUs)
and retains queued descendant slots past the default 30 s root wait
timeout until admitted or cancelled. If a
bundle supplies a startup stream policy, explicitly setting
`admission.streams` takes precedence. The team budgets above govern
how many members, resident turns, and messages a team can accumulate.
See [Limits and Tuning](limits-and-tuning.md#configuration-interface)
for the admission tiers and benchmark commands.

### Programmatic control (`BundleApi`)

Clients (such as the TUI `/subagents` pane or `hya-sdk`) inspect and control subagents through `hya/multi-agent`'s native `BundleApi` routes:

- `GET /v2/sessions/{id}/bundles/hya%2Fmulti-agent/members` (or `GET /v2/bundles/hya%2Fmulti-agent/api/members?session={id}`): returns `{ "root", "roster", "archived", "members" }`.
- `POST /v2/sessions/{id}/bundles/hya%2Fmulti-agent/archive`: archives the subagent session and returns `{ "handle", "cancelledTurn", "descendants" }`.
- `POST /v2/sessions/{id}/bundles/hya%2Fmulti-agent/steer` with `{ "text": "..." }`: delivers a `[user] `-prefixed steer message on the parent DM (reviving archived children) and returns `{ "from" }`.
