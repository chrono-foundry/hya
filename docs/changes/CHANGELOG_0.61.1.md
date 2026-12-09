# 0.61.1

## Fixes

- **`hya auth login --help` lists the available OAuth types (#191).**
  - `--oauth <TYPE>` now shows the OAuth types the enabled bundles provide (for example `[available: chatgpt-plan, grok-build]`), resolved for the same `--bare`/`--bundles`/`--pure`/`--profile` selection a login would use. Provider bundles load only for this help request; every other command and help screen is unchanged.
  - Help requests now print their help even when a selection flag is invalid or a provider bundle fails to load; the reason goes to stderr.
