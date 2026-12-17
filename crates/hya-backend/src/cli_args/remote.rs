pub(crate) const DEFAULT_WEB_PORT: u16 = 3250;

#[derive(clap::Args)]
pub(crate) struct Args {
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
    #[arg(long)]
    pub(crate) qr: bool,
    #[arg(long)]
    pub(crate) require_confirmation: bool,
    #[arg(long, default_value_t = 120)]
    pub(crate) invite_ttl: u32,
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
    Enable {
        #[arg(long,default_value="server",value_parser=["server","cloudflare"])]
        provider: String,
        #[arg(long)]
        url: String,
        /// Read the Worker registration credential from stdin.
        #[arg(long)]
        key_stdin: bool,
    },
    Disable,
    Status,
    Diagnose,
    Devices,
    Me,
    Pair {
        #[arg(long,default_value="owner",value_parser=["owner"])]
        role: String,
        #[command(flatten)]
        invite: Invite,
    },
    Share {
        #[arg(long, conflicts_with = "project", required_unless_present = "project")]
        session: Option<String>,
        #[arg(long)]
        project: Option<String>,
        #[arg(long)]
        allow_shell: bool,
        #[arg(long)]
        allow_bash: bool,
        #[command(flatten)]
        invite: Invite,
    },
    Pairing {
        id: String,
    },
    Approve {
        id: String,
        request_id: String,
    },
    Cancel {
        id: String,
    },
    Revoke {
        // Base64url device fingerprints can begin with a hyphen.
        #[arg(allow_hyphen_values = true)]
        device_id: String,
    },
    /// Adjust a visitor grant. Use the revision returned by devices.
    Update {
        id: String,
        #[arg(long)]
        revision: u64,
        #[arg(long,action=clap::ArgAction::Set)]
        allow_shell: Option<bool>,
        #[arg(long,action=clap::ArgAction::Set)]
        allow_bash: Option<bool>,
        #[arg(long,value_parser=expiry,conflicts_with="no_expiry")]
        expires: Option<u32>,
        #[arg(long)]
        no_expiry: bool,
    },
    RevokeGrant {
        id: String,
    },
    RevokeAll {
        #[arg(long)]
        confirm: bool,
    },
    /// Read a pairing URL from a hidden prompt, or a single stdin line.
    Join {
        #[arg(default_value="-",value_parser=["-"])]
        input: String,
        #[arg(long, default_value = "workstation")]
        name: String,
        #[arg(long, default_value = "Hya CLI")]
        label: String,
        /// After pairing, serve the authenticated bridge until stdin closes.
        #[arg(long)]
        bridge: bool,
    },
    List,
    Forget {
        name: String,
    },
    Bridge {
        name: String,
        #[arg(long)]
        exit_with_stdin: bool,
    },
    Attach {
        name: String,
        #[arg(long,default_value_t=DEFAULT_WEB_PORT)]
        web_port: u16,
    },
}
