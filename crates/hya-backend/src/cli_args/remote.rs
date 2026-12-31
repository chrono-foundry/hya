pub(crate) const DEFAULT_WEB_PORT: u16 = 3250;

#[derive(clap::Args)]
pub(crate) struct Args {
    /// Print the result as JSON.
    #[arg(long, global = true)]
    pub(crate) json: bool,
    /// Run management commands against a paired Owner target.
    #[arg(long, global = true)]
    pub(crate) on: Option<String>,
    /// Confirm one remote settings change (Owner only).
    #[arg(long, global = true, requires = "on")]
    pub(crate) unlock: bool,
    #[command(subcommand)]
    pub(crate) command: Action,
}
#[derive(clap::Args)]
pub(crate) struct Invite {
    /// Show the invitation as a QR code.
    #[arg(long)]
    pub(crate) qr: bool,
    /// Ask you to approve the device before it is paired.
    #[arg(long)]
    pub(crate) require_confirmation: bool,
    /// Seconds the invitation stays valid (at most 600).
    #[arg(long, default_value_t = 120)]
    pub(crate) invite_ttl: u32,
    /// End the access after this time, such as 12h or 7d [default: never].
    #[arg(long,value_parser=expiry)]
    pub(crate) expires: Option<u32>,
}
fn expiry(s: &str) -> Result<u32, String> {
    let (n, unit) = match s.chars().last() {
        Some('d') => (&s[..s.len() - 1], 86400),
        Some('h') => (&s[..s.len() - 1], 3600),
        Some('m') => (&s[..s.len() - 1], 60),
        _ => (s, 1),
    };
    n.parse::<u32>()
        .ok()
        .and_then(|n| n.checked_mul(unit))
        .filter(|n| *n > 0)
        .ok_or_else(|| "expected positive seconds, minutes (m), hours (h) or days (d)".into())
}
#[derive(clap::Subcommand)]
pub(crate) enum Action {
    /// Turn on paired access through a relay.
    Enable {
        /// Kind of relay.
        #[arg(long,default_value="server",value_parser=["server","cloudflare"])]
        provider: String,
        /// URL of the relay.
        #[arg(long)]
        url: String,
        /// Read the Worker registration credential from stdin.
        #[arg(long)]
        key_stdin: bool,
    },
    /// Suspend paired access.
    Disable,
    /// Show the public settings of paired access.
    Status,
    /// Test paired access through a temporary room.
    Diagnose,
    /// List grants with their devices and revisions.
    Devices,
    /// Show what you may do on the target of --on.
    Me,
    /// Invite a device with full access.
    Pair {
        /// Role of the device.
        #[arg(long,default_value="owner",value_parser=["owner"])]
        role: String,
        #[command(flatten)]
        invite: Invite,
    },
    /// Invite a visitor to one session or project.
    Share {
        /// Session to share.
        #[arg(long, conflicts_with = "project", required_unless_present = "project")]
        session: Option<String>,
        /// Project to share.
        #[arg(long)]
        project: Option<String>,
        /// Allow terminal access.
        #[arg(long)]
        allow_shell: bool,
        /// Allow turns to run shell commands.
        #[arg(long)]
        allow_bash: bool,
        #[command(flatten)]
        invite: Invite,
    },
    /// Show an open invitation and its claim.
    Pairing {
        /// ID of the invitation.
        id: String,
    },
    /// Accept a device that claimed an invitation.
    Approve {
        /// ID of the invitation.
        id: String,
        /// ID of the request to accept.
        request_id: String,
    },
    /// Withdraw an invitation.
    Cancel {
        /// ID of the invitation.
        id: String,
    },
    /// Remove all grants of a device.
    Revoke {
        /// ID of the device.
        // Base64url device fingerprints can begin with a hyphen.
        #[arg(allow_hyphen_values = true)]
        device_id: String,
    },
    /// Adjust a visitor grant. Use the revision returned by devices.
    Update {
        /// ID of the grant.
        id: String,
        /// Current revision of the grant.
        #[arg(long)]
        revision: u64,
        /// Allow terminal access.
        #[arg(long,action=clap::ArgAction::Set)]
        allow_shell: Option<bool>,
        /// Allow turns to run shell commands.
        #[arg(long,action=clap::ArgAction::Set)]
        allow_bash: Option<bool>,
        /// End the access after this time, such as 12h or 7d.
        #[arg(long,value_parser=expiry,conflicts_with="no_expiry")]
        expires: Option<u32>,
        /// Never end the access by time.
        #[arg(long)]
        no_expiry: bool,
    },
    /// Remove one grant.
    RevokeGrant {
        /// ID of the grant.
        id: String,
    },
    /// Remove all grants and open invitations.
    RevokeAll {
        /// Confirm the removal.
        #[arg(long)]
        confirm: bool,
    },
    /// Read a pairing URL from a hidden prompt, or a single stdin line.
    Join {
        /// Read the URL from the prompt or stdin.
        #[arg(default_value="-",value_parser=["-"])]
        input: String,
        /// Name to save the target under.
        #[arg(long, default_value = "workstation")]
        name: String,
        /// Name the target shows for this device.
        #[arg(long, default_value = "Hya CLI")]
        label: String,
        /// After pairing, serve the authenticated bridge until stdin closes.
        #[arg(long)]
        bridge: bool,
    },
    /// List the saved targets.
    List,
    /// Delete a saved target from this computer.
    Forget {
        /// Name of the target.
        name: String,
    },
    /// Open a local bridge to a target.
    Bridge {
        /// Name of the target.
        name: String,
        /// Stop when stdin closes.
        #[arg(long)]
        exit_with_stdin: bool,
    },
    /// Open the TUI and WebUI on a target.
    Attach {
        /// Name of the target.
        name: String,
        /// Local WebUI port; 0 picks a free one.
        #[arg(long,default_value_t=DEFAULT_WEB_PORT)]
        web_port: u16,
    },
}
