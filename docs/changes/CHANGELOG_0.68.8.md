# 0.68.8

## Fixes

- **Project settings refresh sooner.** Hya checks for edits to project configuration and tool provider order on the next call, even if the file notification hasn't arrived.
- **Signing in again can renew the right account (#753).** When a provider rejects a refresh token, Hya shows the login command for that account. Signing back into the same ChatGPT account keeps its settings. The CLI reports model discovery failures and retries a temporary failure once.
- **Model lists stay available during refresh (#750).** A slow provider no longer holds up reads or edits to other providers. A late response cannot overwrite a newer model list or restore a provider you removed.
- **ACP editors pick up account changes (#746, #747).** Open sessions refresh their model options after sign-in changes. A failed initialization can be retried without restarting the agent.
- **ACP history loads faster after compaction (#745).** Editors can identify summaries without replaying the full event log. Older daemons still use event replay.
- **Auto checks the original path as well as the link target (#743, #744).** Auto also checks paths inside quoted shell commands.
- **Cloudflare Relay checks host authentication when accepting a connection (#742).** If you run your own Worker, upgrade the hosts before deploying the new Worker. Paired clients do not need the registration key.

## Changes

- **Auto can skip model review for foreground `bash` commands the host recognizes as read-only (#755).** Background commands still need review. With `hya/auto-review` 0.2.0, you can also [set the reviewer's reasoning effort](https://hyagent.ai/docs/guide/auto-review/) separately from the session model (#754).
- **Less work on each request (#748, #749, #751, #752).** Hya reuses hook ordering, pages extension events through a database index, batches child-session cost calculations and avoids repeated skill scans when watched configuration has not changed.
