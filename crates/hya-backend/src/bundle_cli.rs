//! `hya` commands contributed by enabled bundles (`cli:` in `bundle.yaml`).
use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStrExt as _;

use anyhow::{Context as _, Result, bail, ensure};
use clap::{Arg, ArgAction, ArgMatches, Command as ClapCommand, CommandFactory, FromArgMatches};
use serde_json::{Map, Value};

use crate::app::CliContribution;
use crate::bundle::{
    CliCommand, CliDatabase, CliGlobalFlag, CliRoutedRefusal, CliValue, is_reserved_long_flag,
    is_reserved_short_flag,
};
use crate::cli_args::{Cli, FlagCaps};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Route {
    Driver(String),
    Api {
        bundle: String,
        api: String,
        database: Option<Database>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Database {
    pub(crate) command: String,
    pub(crate) read: bool,
    session_arg: Option<String>,
    refuse: Vec<CliRoutedRefusal>,
}

impl Database {
    pub(crate) fn session<'a>(&self, args: &'a Value) -> Option<&'a str> {
        self.session_arg
            .as_ref()
            .and_then(|id| args[id.as_str()].as_str())
    }
    pub(crate) fn refusal(&self, args: &Value, cli: &Cli) -> Option<&str> {
        self.refuse
            .iter()
            .find(|r| match (&r.arg, r.flag) {
                (Some(a), _) => {
                    !matches!(&args[a.as_str()], Value::Null | Value::Bool(false))
                        && !matches!(&args[a.as_str()], Value::Array(v) if v.is_empty())
                }
                (None, Some(CliGlobalFlag::Pure)) => cli.pure,
                (None, Some(CliGlobalFlag::Yolo)) => cli.yolo,
                (None, None) => false,
            })
            .map(|r| r.reason.as_str())
    }
}

impl Route {
    pub(crate) fn label(&self) -> &str {
        match self {
            Self::Driver(n) => n.rsplit_once(':').map_or(n.as_str(), |(_, l)| l),
            Self::Api { api, .. } => api,
        }
    }
    pub(crate) fn flag_caps(&self) -> FlagCaps {
        match self {
            Self::Api {
                bundle,
                database: Some(db),
                ..
            } => {
                let base = if db.read {
                    FlagCaps::BUNDLES_AND_DB
                } else {
                    FlagCaps::FULL_RUNTIME
                };
                base.with_trust(bundle == "hya/workflow")
            }
            _ => FlagCaps::DRIVER_RUNTIME,
        }
    }
}

#[allow(clippy::large_enum_variant)]
pub(crate) enum Parsed {
    Core(Cli),
    Bundle {
        cli: Cli,
        route: Route,
        args: Value,
        label: String,
    },
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct FlagScan {
    config: Option<std::path::PathBuf>,
    profile: Option<String>,
    /// A subcommand's own `--profile` (`hya bundle install|mirror`): a registry distribution.
    local_profile: Option<String>,
    bare: bool,
    bundles: Option<String>,
    pure: bool,
    late_config_selector: Option<&'static str>,
    /// Subcommands named before any `-h`/`--help`: the command a help request targets.
    path: Vec<String>,
    unknown_command: Option<(Vec<String>, String)>,
    /// A `-h`/`--help` flag or a `help` subcommand was given.
    help: bool,
}

impl FlagScan {
    /// Help for `hya auth login`, whose `--oauth` lists the types enabled bundles provide.
    fn login_help(&self) -> bool {
        self.help && self.path == ["auth", "login"]
    }
}

fn split_long_flag(token: &OsStr) -> Option<(&str, Option<&OsStr>)> {
    let bytes = token.as_bytes();
    if bytes.starts_with(b"--")
        && let Some(eq) = bytes.iter().position(|&b| b == b'=')
    {
        let name = std::str::from_utf8(&bytes[..eq]).ok()?;
        Some((name, Some(OsStr::from_bytes(&bytes[eq + 1..]))))
    } else {
        token.to_str().map(|name| (name, None))
    }
}

fn takes_val(a: &Arg, next: Option<&OsString>) -> bool {
    a.get_action().takes_values()
        && a.get_num_args().is_none_or(|r| {
            r.min_values() >= 1 || next.is_some_and(|v| !v.as_bytes().starts_with(b"-"))
        })
}

fn find_arg<'a>(st: &[&'a ClapCommand], pred: impl Fn(&Arg) -> bool) -> Option<&'a Arg> {
    st.iter().enumerate().rev().find_map(|(i, c)| {
        c.get_arguments()
            .find(|a| (i + 1 == st.len() || a.is_global_set()) && pred(a))
    })
}

fn scan_global_flags(argv: &[OsString], root: &ClapCommand, mounted: &MountedMap<'_>) -> FlagScan {
    let (mut s, mut act, mut i) = (FlagScan::default(), vec![root], 1);
    // Clap prints help for the command that owns the first help flag; names after it are ignored.
    let mut path_done = false;
    let mut in_bundle = false;
    'scan: while i < argv.len() {
        let Some((tok, eq)) = split_long_flag(&argv[i]) else {
            i += 1;
            continue;
        };
        if (tok, eq) == ("--", None) {
            break;
        }
        if (tok, eq) == ("--help", None) {
            (s.help, path_done) = (true, true);
            i += 1;
            continue;
        }
        if matches!((tok, eq), ("--bare" | "--pure", None)) {
            if tok == "--bare" {
                s.bare = true;
            } else {
                s.pure = true;
            }
            i += 1;
            continue;
        }
        if matches!(tok, "--config" | "--profile" | "--bundles") {
            let nxt = argv.get(i + 1).map(OsString::as_os_str);
            let value = eq.or(nxt);
            let step =
                if eq.is_some() || (tok == "--bundles" && nxt.and_then(OsStr::to_str).is_none()) {
                    1
                } else {
                    2
                };
            // `hya bundle install|mirror --profile` names a registry distribution profile.
            let local = act.last().is_some_and(|c| {
                c.get_arguments()
                    .any(|a| !a.is_global_set() && a.get_long() == tok.strip_prefix("--"))
            });
            if local {
                if tok == "--profile" {
                    s.local_profile = value.and_then(OsStr::to_str).map(str::to_owned);
                }
                i += step;
                continue;
            }
            if in_bundle && tok != "--bundles" {
                s.late_config_selector = Some(if tok == "--config" {
                    "--config"
                } else {
                    "--profile"
                });
                i += step;
                continue;
            }
            match tok {
                "--config" => s.config = value.map(Into::into),
                "--profile" => s.profile = value.and_then(OsStr::to_str).map(str::to_owned),
                _ => {
                    if let Some(v) = value.and_then(OsStr::to_str) {
                        s.bundles = Some(v.to_owned());
                    }
                }
            }
            i += step;
            continue;
        }
        if let Some(rest) = tok.strip_prefix("--") {
            let Some(arg) = find_arg(&act, |a| {
                a.get_long() == Some(rest)
                    || a.get_all_aliases().into_iter().flatten().any(|x| x == rest)
            }) else {
                break;
            };
            i += 1 + usize::from(eq.is_none() && takes_val(arg, argv.get(i + 1)));
        } else if tok.starts_with('-') && tok.len() > 1 {
            let (mut cs, mut adv) = (tok[1..].chars().peekable(), 1);
            while let Some(ch) = cs.next() {
                match find_arg(&act, |a| {
                    a.get_short() == Some(ch)
                        || a.get_all_short_aliases()
                            .into_iter()
                            .flatten()
                            .any(|x| x == ch)
                }) {
                    Some(a) if takes_val(a, argv.get(i + 1)) => {
                        if cs.peek().is_none() {
                            adv = 2;
                        }
                        break;
                    }
                    Some(_) => {}
                    // Clap renders help at `h`; the rest of the cluster is never parsed.
                    None if ch == 'h' => {
                        (s.help, path_done) = (true, true);
                        break;
                    }
                    None => break 'scan,
                }
            }
            i += adv;
        } else {
            if let Some(sub) = act.last().copied().and_then(|c| {
                c.get_subcommands()
                    .find(|x| x.get_name() == tok || x.get_all_aliases().any(|a| a == tok))
            }) {
                if !path_done {
                    s.path.push(sub.get_name().to_owned());
                }
                act.push(sub);
                if !in_bundle && !mounted.is_empty() {
                    let path = act[1..]
                        .iter()
                        .map(|c| c.get_name().to_owned())
                        .collect::<Vec<_>>();
                    in_bundle = mounted.contains_key(&path);
                }
            } else if tok == "help" && act.last().is_some_and(|c| c.has_subcommands()) {
                s.help = true;
            } else if act.last().is_some_and(|c| c.has_subcommands()) {
                // The rest of an unmounted command belongs to its unknown argument grammar.
                s.unknown_command = Some((s.path.clone(), tok.to_owned()));
                break;
            }
            i += 1;
        }
    }
    s
}

pub(crate) async fn build_full_command(
    bare: bool,
    bundles: Option<&str>,
    pure: bool,
) -> Result<ClapCommand> {
    let c = crate::app::cli_contributions_for(bare, bundles, pure)
        .await
        .context("load bundle CLI contributions")?;
    Ok(build_command(&c)?.0)
}

/// clap gives the global `--profile` (and `HYA_PROFILE`) and the own `--profile` of
/// `hya bundle install|mirror` (a registry distribution) one id, so each value lands in
/// both fields; keep only the one the scan found after the subcommand.
fn own_profile(cli: &mut Cli, local: Option<String>) {
    use crate::bundle_tooling::cli::BundleCommand as B;
    use crate::cli_args::Command;
    match &mut cli.command {
        Some(Command::Bundle {
            command: B::Install { profile, .. },
        }) => *profile = local,
        // clap requires mirror's own `--profile`, so the scan always finds it.
        Some(Command::Bundle {
            command: B::Mirror { profile, .. },
        }) => {
            if let Some(p) = local {
                *profile = p;
            }
        }
        _ => {}
    }
}

pub(crate) struct Pending(FlagScan, clap::Error);

pub(crate) fn parse_core(argv: &[OsString]) -> Result<Result<Cli, Pending>> {
    // Scan the same unmodified command that clap will parse. Parsing builds
    // and propagates global arguments into the subcommands.
    // A sole version flag never needs subcommands or bundle metadata.
    let command = if matches!(argv, [_, flag] if flag == "--version" || flag == "-V") {
        ClapCommand::new("hya").version(env!("CARGO_PKG_VERSION"))
    } else {
        crate::cli_args::core_command(argv)
    };
    let scan = scan_global_flags(argv, &command, &MountedMap::new());
    match command
        .try_get_matches_from(argv)
        .and_then(|mut m| Cli::from_arg_matches_mut(&mut m))
    {
        Ok(mut cli) => {
            if let Some(p) = &cli.config {
                crate::app::config::set_cli_config_path(std::path::absolute(p)?);
            }
            if let Some(p) = scan.profile {
                crate::app::config::set_cli_profile(p);
            }
            own_profile(&mut cli, scan.local_profile);
            Ok(Ok(cli))
        }
        Err(e) if e.kind() == clap::error::ErrorKind::DisplayVersion => e.exit(),
        Err(error) => Ok(Err(Pending(scan, error))),
    }
}

pub(crate) async fn parse_bundled(
    argv: Vec<OsString>,
    Pending(init, core): Pending,
) -> Result<Parsed> {
    if let Some(path) = &init.config {
        crate::app::config::set_cli_config_path(std::path::absolute(path)?);
    }
    if let Some(profile) = &init.profile {
        crate::app::config::set_cli_profile(profile.clone());
    }
    let load = async |choice: &FlagScan| {
        let result =
            crate::app::cli_resolution_for(choice.bare, choice.bundles.as_deref(), choice.pure)
                .await
                .context("load bundle CLI contributions");
        // A bad selection flag must not hide the core help the user asked for.
        if let Err(e) = &result
            && core.kind() == clap::error::ErrorKind::DisplayHelp
        {
            eprintln!("hya: {e:#}");
            core.exit()
        }
        result
    };

    let mut choice = init;
    let mut resolution = load(&choice).await?;
    // With nothing mounted the core parse is final. Still resolve login help
    // and inactive-command hints below using the same selection.
    let (scan, mut res) = if resolution.active.is_empty() {
        (choice.clone(), Err(core.into()))
    } else {
        let mut tree = build_command(&resolution.active)?;
        let mut scan = scan_global_flags(&argv, &tree.0, &tree.1);
        // A mounted command may consume what looked like a top-level selector.
        // Rebuild once only if the resulting bundle selection changes.
        if scan.late_config_selector.is_none()
            && (scan.bare != choice.bare
                || scan.bundles != choice.bundles
                || scan.pure != choice.pure)
        {
            choice = scan;
            drop(tree);
            resolution = load(&choice).await?;
            tree = build_command(&resolution.active)?;
            scan = scan_global_flags(&argv, &tree.0, &tree.1);
        }
        let res = parse_tree(&argv, tree, &scan);
        (scan, res)
    };
    // OAuth types come from the loaded provider bundles, so only a help request pays to load them.
    // The full command tree decides the help target: bundle options can look like `auth login`.
    if scan.login_help()
        && let Err(e) = &res
        && e.downcast_ref::<clap::Error>()
            .is_some_and(|c| c.kind() == clap::error::ErrorKind::DisplayHelp)
    {
        // A bundle that fails to load must not hide the help itself.
        match crate::app::provider_loader::load_for_selection(
            choice.bare,
            choice.bundles.as_deref(),
            choice.pure,
            &crate::app::bundle_registry::installed(),
        )
        .await
        {
            Ok(kinds) => {
                let types: Vec<_> = kinds.oauth_types().collect();
                res = parse_with(argv, &resolution.active, Some(&types));
            }
            Err(e) => eprintln!("hya: cannot list OAuth types: {e:#}"),
        }
    }
    let error = match res {
        Ok(parsed) => return Ok(parsed),
        Err(error) => error.downcast::<clap::Error>()?,
    };
    use clap::error::{ContextKind, ContextValue, ErrorKind};
    if error.kind() == ErrorKind::InvalidSubcommand
        && let Some(ContextValue::String(invalid)) = error.get(ContextKind::InvalidSubcommand)
        && let Some((parent, name)) = scan.unknown_command
        && name == *invalid
    {
        let path = parent
            .iter()
            .chain([&name])
            .cloned()
            .collect::<Vec<_>>()
            .join(" ");
        for (entry, unmet) in &resolution.inactive {
            if entry
                .cli
                .iter()
                .any(|cmd| cmd.parent == parent && cmd.name == name)
            {
                eprintln!(
                    "note: subcommand '{path}' is provided by bundle '{}', which is not loaded ({unmet})",
                    entry.bundle_id
                );
            }
        }
        match resolution.profile_hints(&parent, &name).await {
            Ok(hints) => {
                for (bundle, profile) in hints {
                    eprintln!(
                        "note: `{path}` is provided by {bundle} in profile {profile}; run `hya --profile {profile} {path} ...`"
                    );
                }
            }
            Err(error) => eprintln!("hya: cannot check bundle commands in other profiles: {error}"),
        }
    }
    error.exit()
}

fn oauth_help(types: &[&str]) -> String {
    if types.is_empty() {
        "OAuth type (no enabled bundle provides one)".into()
    } else {
        format!("OAuth type [available: {}]", types.join(", "))
    }
}

type MountedMap<'a> = BTreeMap<Vec<String>, &'a CliContribution>;

fn validate_no_shadow(bundle: &str, path: &[String], cmd: &CliCommand) -> Result<()> {
    let full = format!("hya {}", path.join(" "));
    ensure!(
        cmd.subcommands.is_empty() || cmd.args.is_empty(),
        "bundle `{bundle}` namespace command `{full}` cannot declare `args` (would mask subcommand flags)"
    );
    for a in &cmd.args {
        for l in a.long.iter().chain(&a.aliases) {
            ensure!(
                !is_reserved_long_flag(l),
                "bundle `{bundle}` command `{full}` declares `--{l}`, which shadows a reserved hya flag"
            );
        }
        if let Some(s) = a.short {
            ensure!(
                !is_reserved_short_flag(s),
                "bundle `{bundle}` command `{full}` declares `-{s}`, which shadows a reserved hya flag"
            );
        }
    }
    for sub in &cmd.subcommands {
        let next: Vec<_> = path.iter().cloned().chain([sub.name.clone()]).collect();
        validate_no_shadow(bundle, &next, sub)?;
    }
    Ok(())
}

fn mount_at(
    cur: &mut ClapCommand,
    trail: &[String],
    rem: &[String],
    bundle: &str,
    name: &str,
    sub: ClapCommand,
    mounted: &MountedMap<'_>,
) -> Result<()> {
    if let Some((head, tail)) = rem.split_first() {
        let Some(next) = cur
            .get_subcommands()
            .find(|c| c.get_name() == head.as_str())
            .map(|c| c.get_name().to_owned())
        else {
            let lbl = if trail.is_empty() {
                head.clone()
            } else {
                format!("{} {head}", trail.join(" "))
            };
            bail!(
                "bundle `{bundle}` cannot mount under `hya {lbl}`: parent command does not exist"
            );
        };
        let nt: Vec<_> = trail.iter().cloned().chain([next.clone()]).collect();
        let mut err = None;
        *cur = std::mem::take(cur).mut_subcommand(next, |mut ch| {
            if tail.is_empty() && !ch.has_subcommands() {
                let p = nt.join(" ");
                err = Some(anyhow::anyhow!("bundle `{bundle}` cannot mount `hya {p} {name}` under leaf command `hya {p}` (only namespace commands accept subcommands)"));
            } else if let Err(e) = mount_at(&mut ch, &nt, tail, bundle, name, sub.clone(), mounted) {
                err = Some(e);
            }
            ch
        });
        return err.map_or(Ok(()), Err);
    }
    let full: Vec<_> = trail.iter().cloned().chain([name.to_owned()]).collect();
    let disp = format!("hya {}", full.join(" "));
    ensure!(
        name != "help",
        "bundle `{bundle}` cannot shadow reserved command `{disp}`"
    );
    if cur
        .get_subcommands()
        .any(|c| c.get_name() == name || c.get_all_aliases().any(|a| a == name))
    {
        if let Some(o) = mounted.get(&full) {
            bail!(
                "bundles `{}` and `{bundle}` both contribute `{disp}`; disable one of them",
                o.bundle
            );
        }
        bail!("bundle `{bundle}` cannot shadow core command `{disp}`");
    }
    *cur = std::mem::take(cur).subcommand(sub);
    Ok(())
}

fn build_command<'a>(contribs: &'a [CliContribution]) -> Result<(ClapCommand, MountedMap<'a>)> {
    let mut cmd = Cli::command();
    let mut ordered: Vec<_> = contribs.iter().collect();
    ordered.sort_by_key(|c| c.command.parent.len());
    let mut mounted = BTreeMap::new();
    for c in ordered {
        let full: Vec<_> = c
            .command
            .parent
            .iter()
            .cloned()
            .chain([c.command.name.clone()])
            .collect();
        validate_no_shadow(&c.bundle, &full, &c.command)?;
        mount_at(
            &mut cmd,
            &[],
            &c.command.parent,
            &c.bundle,
            &c.command.name,
            clap_command(&c.bundle, &c.command),
            &mounted,
        )?;
        mounted.insert(full, c);
    }
    Ok((cmd, mounted))
}

fn parse_with(
    argv: Vec<OsString>,
    contribs: &[CliContribution],
    oauth_types: Option<&[&str]>,
) -> Result<Parsed> {
    let (mut cmd, mounted) = build_command(contribs)?;
    if let Some(t) = oauth_types {
        cmd = cmd.mut_subcommand("auth", |a| {
            a.mut_subcommand("login", |l| {
                l.mut_arg("oauth_type", |o| o.help(oauth_help(t)))
            })
        });
    }
    let scan = scan_global_flags(&argv, &cmd, &mounted);
    parse_tree(&argv, (cmd, mounted), &scan)
}

fn parse_tree(
    argv: &[OsString],
    (mut cmd, mounted): (ClapCommand, MountedMap<'_>),
    scan: &FlagScan,
) -> Result<Parsed> {
    if let Some(flag) = scan.late_config_selector {
        return Err(cmd
            .error(
                clap::error::ErrorKind::UnknownArgument,
                format!("place {flag} before the bundle subcommand"),
            )
            .into());
    }
    let mut matches = cmd.try_get_matches_from(argv)?;
    let (mut path, mut cur, mut deepest) = (Vec::new(), &matches, None);
    while let Some((n, sub)) = cur.subcommand() {
        path.push(n.to_owned());
        if let Some(&c) = mounted.get(&path) {
            deepest = Some((path.len(), c, sub));
        }
        cur = sub;
    }
    let Some((depth, c, leaf)) = deepest else {
        let mut cli = Cli::from_arg_matches(&matches)?;
        own_profile(&mut cli, scan.local_profile.clone());
        return Ok(Parsed::Core(cli));
    };
    let prefix = path[..depth].join(" ");
    let (route, args, suffix) = resolve(&c.bundle, &prefix, &c.command, leaf)?;
    let label = if suffix.is_empty() {
        format!("hya {prefix}")
    } else {
        format!("hya {prefix} {suffix}")
    };
    let _ = matches.remove_subcommand();
    Ok(Parsed::Bundle {
        cli: Cli::from_arg_matches(&matches)?,
        route,
        args,
        label,
    })
}

fn resolve(
    bundle: &str,
    top: &str,
    cmd: &CliCommand,
    m: &ArgMatches,
) -> Result<(Route, Value, String)> {
    if let Some((n, sub)) = m.subcommand()
        && let Some(ch) = cmd.subcommands.iter().find(|c| c.name == n)
    {
        let (route, args, tail) = resolve(bundle, top, ch, sub)?;
        return Ok((
            route,
            args,
            if tail.is_empty() {
                n.to_owned()
            } else {
                format!("{n} {tail}")
            },
        ));
    }
    let route = match (&cmd.driver, &cmd.api) {
        (Some(d), None) => Route::Driver(format!("{bundle}:{d}")),
        (None, Some(api)) => Route::Api {
            bundle: bundle.to_owned(),
            api: api.clone(),
            database: (cmd.database != CliDatabase::None).then(|| Database {
                command: top.to_owned(),
                read: cmd.database == CliDatabase::Read,
                session_arg: cmd
                    .args
                    .iter()
                    .find(|a| a.value == CliValue::Session)
                    .map(|a| a.id.clone()),
                refuse: cmd.routed_refuse.clone(),
            }),
        },
        _ => bail!("bundle `{bundle}` declares a cli command without one route"),
    };
    let out: Map<_, _> = cmd
        .args
        .iter()
        .map(|a| {
            let v = match a.value {
                CliValue::Flag => Value::Bool(m.get_flag(&a.id)),
                CliValue::Integer => m
                    .get_one::<u32>(&a.id)
                    .map_or(Value::Null, |v| Value::from(*v)),
                CliValue::String | CliValue::Session => m
                    .get_one::<String>(&a.id)
                    .map_or(Value::Null, |v| Value::String(v.clone())),
                CliValue::List => Value::Array(
                    m.get_many::<String>(&a.id)
                        .into_iter()
                        .flatten()
                        .map(|v| Value::String(v.clone()))
                        .collect(),
                ),
            };
            (a.id.clone(), v)
        })
        .collect();
    Ok((route, Value::Object(out), String::new()))
}

fn clap_command(bundle: &str, cmd: &CliCommand) -> ClapCommand {
    let about = cmd.about.trim();
    let about = if about.is_empty() {
        format!("[from: {bundle}]")
    } else {
        format!("[from: {bundle}] {about}")
    };
    let mut c = ClapCommand::new(cmd.name.clone()).about(about);
    for a in &cmd.args {
        let mut arg = Arg::new(a.id.clone())
            .help(a.help.clone())
            .value_name(a.value_name.clone().unwrap_or_else(|| a.id.to_uppercase()));
        if let Some(l) = &a.long {
            arg = arg.long(l.clone());
        }
        if let Some(s) = a.short {
            arg = arg.short(s);
        }
        if !a.aliases.is_empty() {
            arg = arg.aliases(a.aliases.clone());
        }
        if let Some(d) = &a.default {
            arg = arg.default_value(d.clone());
        }
        if !a.conflicts_with.is_empty() {
            arg = arg.conflicts_with_all(a.conflicts_with.clone());
        }
        arg = match a.value {
            CliValue::Flag => arg.action(ArgAction::SetTrue),
            CliValue::List => arg.action(ArgAction::Append),
            CliValue::Integer => arg.value_parser(clap::value_parser!(u32)),
            CliValue::String | CliValue::Session => arg,
        };
        c = c.arg(arg.required(a.required));
    }
    for s in &cmd.subcommands {
        c = c.subcommand(clap_command(bundle, s));
    }
    if !cmd.subcommands.is_empty() {
        c = c.subcommand_required(true).arg_required_else_help(true);
    }
    c
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    fn contribs(bundle: &str, yaml: &str) -> Vec<CliContribution> {
        serde_norway::from_str::<Vec<CliCommand>>(yaml)
            .unwrap()
            .into_iter()
            .map(|command| CliContribution {
                bundle: bundle.into(),
                command,
            })
            .collect()
    }
    fn argv(s: &str) -> Vec<OsString> {
        s.split_whitespace().map(OsString::from).collect()
    }

    #[test]
    fn bundle_mounting_shadow_rejection_and_flag_scan() {
        let mut c = contribs(
            "acme/ext",
            "- { name: sum, parent: [session], about: Sum, api: sum, database: true, args: [{ id: session, long: session, value: session, required: true }] }",
        );
        c.extend(contribs("acme/demo", "- { name: echo, about: Repeat, driver: echo, args: [{ id: text, long: text, required: true }, { id: loud, long: loud, value: flag }] }"));
        let (mut cmd, _) = build_command(&c).unwrap();
        assert!(
            cmd.render_long_help()
                .to_string()
                .contains("[from: acme/demo] Repeat")
        );
        let Parsed::Bundle {
            cli,
            route,
            args,
            label,
        } = parse_with(
            argv("hya session sum --session hysec_1 --db /tmp/s.db"),
            &c,
            None,
        )
        .unwrap()
        else {
            panic!()
        };
        assert_eq!(
            (label.as_str(), cli.db.as_deref(), args["session"].as_str()),
            ("hya session sum", Some("/tmp/s.db"), Some("hysec_1"))
        );
        assert!(matches!(
            route,
            Route::Api {
                database: Some(_),
                ..
            }
        ));
        for bad in [
            "- { name: server, driver: x }",
            "- { name: sub, parent: [exec], driver: x }",
            "- { name: ok, driver: x, args: [{ id: model, long: model }] }",
        ] {
            assert!(build_command(&contribs("acme/b", bad)).is_err(), "{bad}");
        }
        assert!(!scan_global_flags(&argv("hya -p --bare"), &cmd, &MountedMap::new()).bare);
        assert!(
            scan_global_flags(
                &argv("hya --bare --pure -p hi"),
                &Cli::command(),
                &MountedMap::new()
            )
            .bare
        );
    }

    #[test]
    fn scans_global_flag_names_before_decoding_values() {
        let root = Cli::command();
        let mut args = argv("hya --bare --pure --profile=bot --bundles=example");
        let config = OsStr::from_bytes(b"--config=alt-\xff.toml");
        args.push(config.to_owned());
        let scan = scan_global_flags(&args, &root, &MountedMap::new());
        assert!(scan.bare && scan.pure);
        assert_eq!(scan.profile.as_deref(), Some("bot"));
        assert_eq!(scan.bundles.as_deref(), Some("example"));
        assert_eq!(
            scan.config.as_deref().map(std::path::Path::as_os_str),
            Some(OsStr::from_bytes(b"alt-\xff.toml"))
        );

        let resume = scan_global_flags(
            &argv("hya --resume id --profile bot"),
            &root,
            &MountedMap::new(),
        );
        assert_eq!(resume.profile.as_deref(), Some("bot"));

        let mut args = argv("hya --unknown-option");
        args.push(config.to_owned());
        let scan = scan_global_flags(&args, &root, &MountedMap::new());
        assert!(scan.config.is_none());

        for token in [b"--profile=\xff".as_slice(), b"--bundles=\xff"] {
            let token = OsStr::from_bytes(token).to_owned();
            let scan = scan_global_flags(
                &["hya".into(), token, "--bare".into()],
                &root,
                &MountedMap::new(),
            );
            assert!(scan.bare);
            assert!(scan.profile.is_none() && scan.bundles.is_none());
        }
        let scan = scan_global_flags(
            &argv("hya --bare=true --pure=true"),
            &root,
            &MountedMap::new(),
        );
        assert!(!scan.bare && !scan.pure);
    }

    #[test]
    fn auth_login_help_lists_oauth_types() {
        let root = Cli::command();
        for cmd in [
            "hya auth login --help",
            "hya help auth login",
            "hya auth help login",
            "hya --profile p auth login x -h",
            "hya --bare auth login --help",
        ] {
            assert!(
                scan_global_flags(&argv(cmd), &root, &MountedMap::new()).login_help(),
                "{cmd}"
            );
        }
        assert!(
            scan_global_flags(&argv("hya auth login -hh"), &root, &MountedMap::new()).login_help()
        );
        for cmd in [
            "hya auth --help login",
            "hya auth -hh login --help",
            "hya auth login x",
            "hya auth -h",
        ] {
            assert!(
                !scan_global_flags(&argv(cmd), &root, &MountedMap::new()).login_help(),
                "{cmd}"
            );
        }
        // Bundle option values that spell `auth login` do not target login help.
        let lp = contribs(
            "acme/loop",
            "- { name: loop, driver: run, args: [{ id: target, long: target }, { id: until, long: until }] }",
        );
        let full = build_command(&lp).unwrap().0;
        let bundle_help = argv("hya loop --target auth --until login --help");
        assert!(!scan_global_flags(&bundle_help, &full, &MountedMap::new()).login_help());
        assert!(
            scan_global_flags(&argv("hya auth login --help"), &full, &MountedMap::new())
                .login_help()
        );
        // A help flag takes no value: the selector after it still counts.
        assert!(
            scan_global_flags(
                &argv("hya auth login --help --pure"),
                &root,
                &MountedMap::new()
            )
            .pure
        );
        assert!(
            scan_global_flags(&argv("hya auth login -h --pure"), &root, &MountedMap::new()).pure
        );
        assert!(
            scan_global_flags(
                &argv("hya auth login -hm --pure"),
                &root,
                &MountedMap::new()
            )
            .pure
        );
        let help = |t| {
            let e = parse_with(argv("hya auth login --help"), &[], Some(t))
                .err()
                .unwrap();
            let e = e.downcast::<clap::Error>().unwrap();
            assert_eq!(e.kind(), clap::error::ErrorKind::DisplayHelp);
            e.render().to_string()
        };
        assert!(help(&["claude-plan", "codex"]).contains("[available: claude-plan, codex]"));
        assert!(help(&[]).contains("no enabled bundle provides one"));
    }
}
