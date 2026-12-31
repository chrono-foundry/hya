# 0.69.0

## Breaking changes

- **`hya exec` prints only the reply (#769).** Text output no longer contains `[Assistant]` or `[tool:...]` lines. Scripts that parse them need `--json`. A resumed `--json` run starts at its own events and no longer repeats `session_created`.
- **Fully trusted projects start their MCP servers (#769).** The `mcp`, `default_model` and `default_agent` keys in a project's `.hya/config.toml` now take effect, for that project only and only with trust `all`. Other allowed keys that have no effect print a warning.
- **`deny` and `ask` rules cover more spellings of a command (#764).** They also match a program given by path (`/bin/rm`), a command behind `env`, `sudo`, `timeout` and similar, and literal scripts such as `bash -c '...'`. File denies also cover what `tee`, `mv`, `cp`, `sed -i` and similar write. A deny for `Bash(python *)` now also blocks `./.venv/bin/python`. [What rules cannot cover](https://hyagent.ai/docs/guide/projects-and-permissions/) is listed in the guide.
- **Exit codes report failure (#767, #771).** `hya goal` and `hya loop` exit 1 when they did not reach the target. `hya doctor` exits 1 when an enabled bundle failed to load.
- **`hya bus` needs a running server (#758).** Without one, every subcommand fails and changes no file.

## First setup

- **Use a new provider at once (#766).** After you add the first provider with `/key` and pick a model, the open session answers without `/new` or `/reload`.
- **Scripted setup leaves a working provider (#766).** `hya auth login <provider> --api-key-stdin` and the Codex migration add the missing provider entry. `hya provider add -y` takes the suggested name, and `hya model default` prints the model in use.
- **Bundles load on older ARM64 Linux (#763).** `ls`, `glob`, `find`, `lsp` and `/loop` were missing on Ubuntu 22.04 and Debian 12. `hya update` installs the fixed bundles.
- **Quickstart (#757, #762).** A guided tutorial with a practice project. Its setup script also runs in zsh.

## Faster start and turns

- **Large session stores open quickly (#759).** The session list no longer reads the whole event log. A 3.8 GB store that never started now opens. The first start after the update can take longer while the database is upgraded.
- **Less waiting per turn (#760).** The daemon starts faster, and a turn saves its events in fewer steps.

## Tools and bundles

- **Every tool comes from the bus (#758).** Built-in tools, Code Mode, bundles, plugins and MCP servers appear in one table in `hya bus tree`. Turn off built-in tools with `disable` or `disable_all` in `[tools.builtin]`.
- **Bundle tools can work like built-in ones (#758).** A tool can declare which argument names a file. It then gets file permission rules, snapshots and undo.
- **Subagents use the model of the session that starts them (#767).** Pin a role model to keep a cheaper one. The handoff of a finished subagent now contains its tool calls and report.
- **Imported Claude Code plugins apply to every agent (#771).** A plugin that contained an agent lost its hooks and skills on the main agent. Import plugins again to also restore the names of unnamed commands and executable scripts.
- **Failed bundles are reported (#771).** `hya doctor` names them, and `hya exec` prints a warning.

## Fixes

- `hya exec -c -m <model>` switches the model and refuses an unknown one. `/name args` runs a command or skill, and a declined tool names the flag that allows it (#769).
- `--pure` keeps the official model providers (#769).
- Bypass mode chosen in the TUI stays in its project (#765).
- `/diff` shows non-ASCII file names, and `/undo` and `/fork` give back a `!` command (#765).
- `ask_user` and `plan_exit` show the question or plan without asking for a tool approval first (#767).
- A second window reports that the web port is in use (#765).
- A rollback across a database change stops before it changes anything and prints the command to run (#771).
