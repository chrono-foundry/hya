//! String contracts between `hya/multi-agent` and the bundles it works
//! with. Callers in other bundles use the same literals; one integration
//! test with both bundles loaded pins them.

/// Transient `(hya/multi-agent, root, key)`: handles the user stopped.
pub const USER_STOPPED_KEY: &str = "user_stopped";
/// Transient `(hya/multi-agent, session, key)`: the team's work counter.
pub const MAIL_MARK_KEY: &str = "mail_mark";
/// Transient `(hya/agent-channels, session, key)`: `{mark, incoming}`,
/// written when the session consumed mail in-turn.
pub const MAIL_CONSUMED_KEY: &str = "mail_consumed";
/// Transient `(hya/agent-channels, session, key)`: the session's channel
/// policy snapshot `{unit_leader, unit_member, dm_parent, dm_child}`.
pub const CHANNEL_POLICY_KEY: &str = "channel_policy";

/// `hya/agent-channels` session-scoped endpoint sending mail as the session:
/// body `{to, kind, body}` (`user_steer: true` passes a user stop), or
/// `{to, body, harness: true}` for a harness notice to a live member of the
/// session's team; reply `{from, to, recipients}`.
pub const SEND_PATH: &str = "/send";

/// `hya/agent-channels` session-scoped endpoint deciding mail as the session
/// without sending it: body `{pending, mails}` (`pending`: roster entries
/// the caller's batch registers with their fences; `mails`: `/send`
/// bodies), reply `{events, expect}` for the caller's own `append_batch`.
pub const SEND_PREPARE_PATH: &str = "/send/prepare";

/// Channel policy bit: `report`.
pub const BIT_REPORT: u8 = 1 << 1;
/// Channel policy bit: `follow_up`.
pub const BIT_FOLLOW_UP: u8 = 1 << 3;
/// Channel policy bit: `resident_mail`.
pub const BIT_RESIDENT_MAIL: u8 = 1 << 4;

/// Local name of the hook point this bundle declares; the host namespaces it
/// as [`SPAWN_POINT`].
pub const SPAWN_POINT_NAME: &str = "spawn";

/// Name of the declared hook point dispatched once per created member with
/// `{parent, child}`.
pub const SPAWN_POINT: &str = "hya/multi-agent:spawn";
