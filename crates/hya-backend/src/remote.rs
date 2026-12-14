//! CLI for typed device pairing. Credential material only crosses private
//! stdin/stdout pipes and the authenticated channel, never command arguments.
use crate::{
    cli_args::Cli, daemon, frontend, private_store::Vault, relay, relay_net::device::Device,
};
use anyhow::{Context as _, Result, bail, ensure};
use clap::Subcommand;
use reqwest::Method;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::BTreeMap, io::IsTerminal, time::Duration};

#[derive(clap::Args)]
pub(crate) struct Args {
    #[arg(long, global = true)]
    json: bool,
    /// Run management commands against a paired Owner target.
    #[arg(long, global = true)]
    on: Option<String>,
    /// Confirm one remote settings change (Owner only).
    #[arg(long, global = true, requires = "on")]
    unlock: bool,
    #[command(subcommand)]
    command: Action,
}
#[derive(clap::Args)]
struct Invite {
    #[arg(long)]
    qr: bool,
    #[arg(long)]
    require_confirmation: bool,
    #[arg(long, default_value_t = 120)]
    invite_ttl: u32,
    #[arg(long,value_parser=expiry)]
    expires: Option<u32>,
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
#[derive(Subcommand)]
enum Action {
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
        #[arg(long,default_value_t=crate::cli_args::DEFAULT_WEB_PORT)]
        web_port: u16,
    },
}
#[derive(Serialize, Deserialize, Clone)]
struct Target {
    host_id: String,
    grant_id: String,
    ticket: String,
}
#[derive(Serialize, Deserialize, Default)]
struct Devices {
    device: Option<Device>,
    targets: BTreeMap<String, Target>,
}
impl Devices {
    async fn bridge(&self, name: &str) -> Result<relay::Bridge> {
        let t = self
            .targets
            .get(name)
            .context("unknown paired workstation")?;
        relay::Bridge::paired(
            self.device.clone().context("missing device identity")?,
            t.ticket.clone(),
        )
        .await
    }
}
struct Admin {
    url: String,
    http: reqwest::Client,
    bridge: Option<relay::Bridge>,
    unlock: Option<String>,
}
impl Admin {
    async fn call(&self, method: Method, path: &str, body: Value) -> Result<Value> {
        let mut q = self
            .http
            .request(method, format!("{}/v2/remote/{path}", self.url));
        if let Some(b) = &self.bridge {
            q = q.header(relay::TOKEN_HEADER, b.token());
        }
        if let Some(token) = &self.unlock {
            q = q.header("x-hya-remote-unlock", token);
        }
        if !body.is_null() {
            q = q.json(&body)
        }
        let resp = q.send().await?;
        let status = resp.status();
        let data: Value = resp.json().await?;
        ensure!(
            status.is_success(),
            "remote {status}: {}",
            data.pointer("/error/message")
                .and_then(Value::as_str)
                .unwrap_or("request failed")
        );
        Ok(data)
    }
    async fn confirm(&mut self) -> Result<()> {
        let challenge = self
            .call(Method::POST, "unlock/challenge", json!({}))
            .await?;
        let reply = self
            .call(
                Method::POST,
                "unlock",
                json!({"challenge":challenge["challenge"]}),
            )
            .await?;
        self.unlock = Some(reply["token"].as_str().context("unlock denied")?.into());
        Ok(())
    }
}
fn show(data: Value, json: bool) {
    if json {
        println!("{data}")
    } else {
        println!("{data:#}")
    }
}
fn id(s: &str) -> Result<&str> {
    ensure!(
        !s.is_empty()
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-'),
        "invalid id"
    );
    Ok(s)
}
pub(crate) async fn run(args: Args, cli: &Cli, db: &str) -> Result<()> {
    let vault = Vault::new(crate::active_state_dir()?.join("remote-devices.v2"));
    let mut devices: Devices = vault.load()?.unwrap_or_default();
    let action = match args.command {
        Action::Join {
            name,
            label,
            bridge,
            ..
        } => {
            // This global flag may appear before or after the join subcommand.
            ensure!(!bridge || args.json, "--bridge requires --json");
            ensure!(
                !bridge || (!std::io::stdin().is_terminal() && !std::io::stdout().is_terminal()),
                "use private pipes for the invitation and bridge credentials"
            );
            ensure!(
                !devices.targets.contains_key(&name),
                "target already exists, choose a different --name"
            );
            ensure!(
                !name.trim().is_empty() && !name.chars().any(char::is_control),
                "invalid workstation name"
            );
            let url = zeroize::Zeroizing::new(relay::read_target_line("Pairing URL")?);
            if devices.device.is_none() {
                devices.device = Some(Device::new(label)?);
                vault.save(&devices)?;
            }
            let d = devices.device.as_ref().context("missing identity")?;
            // The private pipe owns the pairing attempt as well as the
            // resulting bridge. A closed TUI must not leave a pending claim.
            let stdin_closed = relay::watch_bridge_stdin(bridge);
            let grant = tokio::select! {
                biased;
                () = stdin_closed.cancelled() => bail!("pairing cancelled"),
                result = d.claim(&url, |code| eprintln!("Pairing code: {code}")) => result?,
            };
            devices.targets.insert(
                name.clone(),
                Target {
                    host_id: grant.host_id.clone(),
                    grant_id: grant.id.clone(),
                    ticket: grant.ticket,
                },
            );
            vault.save(&devices)?;
            let active = devices.bridge(&name).await?;
            if bridge {
                return relay::serve_bridge(active, args.json, stdin_closed).await;
            }
            show(
                json!({"name":name,"hostId":grant.host_id,"grantId":grant.id}),
                args.json,
            );
            return Ok(());
        }
        Action::List => {
            show(
                json!(
                    devices
                        .targets
                        .iter()
                        .map(
                            |(name, t)| json!({"name":name,"hostId":t.host_id,"grantId":t.grant_id})
                        )
                        .collect::<Vec<_>>()
                ),
                args.json,
            );
            return Ok(());
        }
        Action::Forget { name } => {
            devices.targets.remove(&name);
            vault.save(&devices)?;
            return Ok(());
        }
        Action::Bridge {
            name,
            exit_with_stdin,
        } => {
            return relay::serve_bridge(
                devices.bridge(&name).await?,
                args.json,
                relay::watch_bridge_stdin(exit_with_stdin),
            )
            .await;
        }
        Action::Attach { name, web_port } => {
            ensure!(
                std::io::stdin().is_terminal(),
                "remote attach requires a terminal"
            );
            let bridge = devices.bridge(&name).await?;
            let request = frontend::LaunchRequest {
                port: web_port,
                db: String::new(),
                backend: None,
                resume: None,
                flags: crate::run_flags(cli)?,
                state_dir: crate::active_state_dir()?,
                profile: Some(crate::app::config::state_profile()?),
                connect: None,
                connect_relay_ca: None,
                allow_hosts: vec![],
                resume_launch: frontend::ResumeLaunchSpec::from_bare_cli(cli),
            };
            return frontend::run_with_bridge(request, Some(bridge)).await;
        }
        a => a,
    };
    let bridge = match &args.on {
        Some(n) => Some(devices.bridge(n).await?),
        None => None,
    };
    let url = if let Some(b) = &bridge {
        b.url()
    } else if let Some(d) = daemon::running(db).await {
        d.url
    } else if matches!(action, Action::Enable { .. }) {
        let spec = daemon::DaemonSpec {
            db: db.into(),
            flags: crate::run_flags(cli)?,
            allow_hosts: vec![],
            exe: std::env::current_exe()?,
        };
        daemon::start(&spec, Duration::from_secs(30))
            .await?
            .discovery
            .url
    } else {
        bail!("start the local daemon with hya server start")
    };
    let mut client = Admin {
        url,
        http: reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(40))
            .build()?,
        bridge,
        unlock: None,
    };
    if args.unlock {
        client.confirm().await?
    }
    let mut qr = false;
    let (method, path, body) = match action {
        Action::Enable {
            provider,
            url,
            key_stdin,
        } => {
            let key = if key_stdin {
                relay::read_target_line("Worker registration key")?
            } else {
                String::new()
            };
            (
                Method::PUT,
                "settings".into(),
                json!({"enabled":true,"endpoint":url,"relayProvider":provider,"registrationKey":key.trim()}),
            )
        }
        Action::Disable => (Method::PUT, "settings".into(), json!({"enabled":false})),
        Action::Status => (Method::GET, "status".into(), Value::Null),
        Action::Me => (Method::GET, "me".into(), Value::Null),
        Action::Diagnose => (Method::POST, "diagnose".into(), json!({})),
        Action::Devices => (Method::GET, "devices?page.limit=500".into(), Value::Null),
        Action::Pairing { id: i } => (Method::GET, format!("pairings/{}", id(&i)?), Value::Null),
        Action::Approve { id: i, request_id } => (
            Method::POST,
            format!("pairings/{}/approve", id(&i)?),
            json!({"requestId":request_id}),
        ),
        Action::Cancel { id: i } => (Method::DELETE, format!("pairings/{}", id(&i)?), Value::Null),
        Action::Revoke { device_id } => (
            Method::DELETE,
            format!("devices/{}", id(&device_id)?),
            Value::Null,
        ),
        Action::Update {
            id: i,
            revision,
            allow_shell,
            allow_bash,
            expires,
            no_expiry,
        } => {
            let mut data = json!({"expectedRevision":revision.to_string()});
            if let Some(value) = allow_shell {
                data["allowShell"] = json!(value);
            }
            if let Some(value) = allow_bash {
                data["allowBash"] = json!(value);
            }
            if let Some(value) = expires.or(no_expiry.then_some(0)) {
                data["grantTtlSeconds"] = json!(value);
            }
            ensure!(
                data.as_object().is_some_and(|obj| obj.len() > 1),
                "choose a permission or expiry to update"
            );
            (Method::PATCH, format!("grants/{}", id(&i)?), data)
        }
        Action::RevokeGrant { id: i } => {
            (Method::DELETE, format!("grants/{}", id(&i)?), Value::Null)
        }
        Action::RevokeAll { confirm } => {
            ensure!(confirm, "pass --confirm to revoke all devices");
            (Method::POST, "revoke-all".into(), json!({}))
        }
        a @ (Action::Pair { .. } | Action::Share { .. }) => {
            ensure!(
                args.json || std::io::stdout().is_terminal(),
                "use --json for a private output pipe"
            );
            let (opts, mut body) = match a {
                Action::Pair { invite, .. } => (invite, json!({"role":"REMOTE_ROLE_OWNER"})),
                Action::Share {
                    session,
                    project,
                    allow_shell,
                    allow_bash,
                    invite,
                } => {
                    let scope = if let Some(s) = session {
                        json!({"sessionId":s})
                    } else {
                        json!({"projectId":project})
                    };
                    (
                        invite,
                        json!({"role":"REMOTE_ROLE_VISITOR","scope":scope,"allowShell":allow_shell,"allowBash":allow_bash}),
                    )
                }
                _ => unreachable!(),
            };
            qr = opts.qr;
            body["requireConfirmation"] = json!(opts.require_confirmation);
            body["inviteTtlSeconds"] = json!(opts.invite_ttl);
            body["grantTtlSeconds"] = json!(opts.expires.unwrap_or_default());
            (Method::POST, "pairings".into(), body)
        }
        _ => unreachable!(),
    };
    let result = client.call(method, &path, body).await?;
    if !args.json
        && let Some(url) = result["offer"].as_str()
    {
        if qr {
            let code = qrcode::QrCode::new(url.as_bytes())?;
            println!(
                "{}",
                code.render::<qrcode::render::unicode::Dense1x2>()
                    .dark_color(qrcode::render::unicode::Dense1x2::Light)
                    .light_color(qrcode::render::unicode::Dense1x2::Dark)
                    .build()
            );
        }
        println!(
            "One-time pairing URL (keep private)\n{url}\nInvitation {}",
            result["id"]
        );
    } else {
        show(result, args.json)
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli_args::Command;
    use clap::Parser as _;

    #[test]
    fn revoke_accepts_base64url_device_ids_without_losing_flags() {
        // The local identity provider returns an unpadded SHA-256 digest.
        // Include short option prefixes and a double hyphen.
        for prefix in ["-G", "-h", "-m", "--", "_a", "aB"] {
            let value = format!("{prefix}{}", "A".repeat(41));
            for argv in [
                ["hya", "remote", "--json", "revoke", &value],
                ["hya", "remote", "revoke", &value, "--json"],
            ] {
                let cli = Cli::try_parse_from(argv).unwrap_or_else(|e| panic!("{e}"));
                let Some(Command::Remote(Args {
                    json: true,
                    command: Action::Revoke { device_id },
                    ..
                })) = cli.command
                else {
                    panic!("missing revoke command or --json");
                };
                assert_eq!(device_id, value);
            }
        }
        for help in ["-h", "--help"] {
            assert!(matches!(
                Cli::try_parse_from(["hya", "remote", "revoke", help]),
                Err(e) if e.kind() == clap::error::ErrorKind::DisplayHelp
            ));
        }
    }
}
