//! String contracts with `hya/multi-agent` (the same literals live there;
//! one integration test with both bundles loaded pins them).

/// Bundle id of the team supervisor.
pub const MULTI_AGENT_BUNDLE_ID: &str = "hya/multi-agent";
/// Transient `(hya/multi-agent, root, key)`: handles the user stopped.
pub const USER_STOPPED_KEY: &str = "user_stopped";
/// Transient `(hya/multi-agent, session, key)`: the team's work counter.
pub const MAIL_MARK_KEY: &str = "mail_mark";
/// Transient `(hya/agent-channels, session, key)`: `{mark, incoming}`,
/// written when the session consumed mail in-turn.
pub const MAIL_CONSUMED_KEY: &str = "mail_consumed";
/// Transient `(hya/agent-channels, session, key)`: the session's policy snapshot.
pub const CHANNEL_POLICY_KEY: &str = "channel_policy";
/// `hya/multi-agent` session-scoped endpoint reviving an archived member:
/// body `{handle, channel, mail}` (`mail`: the `/send` body that wakes it,
/// committed with the revival), reply `{revived, sent}` (`sent`: the mail's
/// `/send` reply, absent when the member was already live).
pub const REVIVE_PATH: &str = "/members/revive";
/// This bundle's session-scoped endpoint deciding mail without sending it:
/// body `{pending, mails}` (`pending`: roster entries the caller's batch
/// registers with their fences; `mails`: `/send` bodies), reply
/// `{events, expect, replies}` for the caller's `append_batch`.
pub const SEND_PREPARE_PATH: &str = "/send/prepare";
