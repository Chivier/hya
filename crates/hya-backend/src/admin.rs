//! Admin CLI subcommands: auth, provider, model, session, agent, config, trust, permissions, profile, doctor, completions.
use std::fmt::Write as _;
use std::io::IsTerminal as _;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail, ensure};
use clap::Command as ClapCommand;
use hya_api::sdk::{Sdk, SdkError};
use hya_api::v2::{ApprovalScope, PageRequest};
use hya_domain::domain::{SessionId, permission::PermissionGrantScope, session_archive_event};
use serde_json::{Value, json};

use crate::app::config::{
    self, ConfigSource, PermissionRuleScope, PermissionsStore, ProjectTrust, active_config_path,
    load_effective_config, models_path_from_report, profile_path, schema::published_schema,
    validate_models_file,
};
use crate::app::oauth::{self, OAuthLoginOptions};
use crate::app::project_tool_priority::{project_tool_priority_path, read_project_priority};
use crate::app::{auth, files::env_path, open_ro_store, provider_kinds};
use crate::cli_args::*;
use crate::cli_io::{ask, print_json, read_stdin_key, write_stdout_ok};
use crate::daemon::{self, Writer};
use crate::jobj;
use crate::provider::{ProviderCatalogSnapshot, ProviderModel};

mod login_menu;
mod providers;

pub(crate) use providers::cmd_provider;
use providers::{load_catalog, sync_running_backend};

fn cwd_or(p: Option<PathBuf>) -> std::io::Result<PathBuf> {
    p.map_or_else(std::env::current_dir, Ok)
}

pub(crate) fn cmd_profile(cmd: ProfileCommand) -> Result<()> {
    let cfg = active_config_path();
    match cmd {
        ProfileCommand::List => {
            for p in config::list_profiles(&cfg)? {
                match p.description {
                    Some(d) => println!("{}\t{d}", p.name),
                    None => println!("{}", p.name),
                }
            }
        }
        ProfileCommand::Show { name } => {
            let p = config::show_profile(&cfg, &name)?;
            println!(
                "# {}\n# Inheritance: {}",
                p.summary.path.display(),
                p.chain.join(" -> ")
            );
            for l in p.summary.description.iter().flat_map(|d| d.lines()) {
                println!("# {l}");
            }
            let mut eff = serde_json::to_value(&p.effective)?;
            config::redact_config_json(&mut eff);
            print_json(&eff)?;
        }
        ProfileCommand::Create { name } => {
            let p = config::profile_path(&cfg, &name)?;
            if let Some(d) = p.parent() {
                std::fs::create_dir_all(d).with_context(|| format!("create {}", d.display()))?;
            }
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&p)
                .and_then(|mut f| {
                    std::io::Write::write_all(
                        &mut f,
                        b"#:schema https://hya.ed-aisys.com/schema/v3/profile.json\n",
                    )
                })
                .with_context(|| format!("create profile {}", p.display()))?;
            println!("{}", p.display());
        }
    }
    Ok(())
}

pub(crate) async fn cmd_agent(cmd: AgentCommand, rt: &crate::app::RuntimeFlags) -> Result<()> {
    let AgentCommand::List(jf) = cmd;
    let sel = crate::app::builtin_selection_for(rt.bare, rt.bundles.as_deref())?;
    let cat = crate::app::installed_agent_catalog(
        &sel,
        rt.pure,
        &crate::app::bundle_registry::installed(),
    )
    .await?;
    let mut list = cat.selectable();
    if rt.pure {
        list.retain(|a| matches!(a.origin, crate::engine::AgentOrigin::Builtin));
    }
    list.sort_unstable_by(|a, b| a.stable_id.cmp(b.stable_id));
    let orig = |o: &crate::engine::AgentOrigin| {
        if matches!(o, crate::engine::AgentOrigin::Builtin) {
            "builtin"
        } else {
            "bundle"
        }
    };
    if jf.json {
        let rows: Vec<_> = list
            .iter()
            .map(|a| jobj! { "id": a.stable_id, "mode": a.selector_mode(), "origin": orig(&a.origin), "description": a.description })
            .collect();
        return print_json(&rows);
    }
    let mut out = String::new();
    for a in list {
        let _ = writeln!(
            out,
            "{} ({}) [{}]",
            a.stable_id,
            a.selector_mode(),
            orig(&a.origin)
        );
        if let Some(d) = a.description.filter(|d| !d.is_empty()) {
            let _ = writeln!(out, "  {d}");
        }
    }
    write_stdout_ok(out.as_bytes(), "write agent list")
}

pub(crate) async fn cmd_model_list(
    db: &str,
    provider: Option<String>,
    refresh: bool,
    json: bool,
    flags: &crate::app::RuntimeFlags,
) -> Result<()> {
    let cat = load_catalog(db, provider.as_deref(), refresh, true, flags).await?;
    cmd_models(&cat, provider, json)
}

pub(crate) fn cmd_models(
    catalog: &ProviderCatalogSnapshot,
    provider: Option<String>,
    json: bool,
) -> Result<()> {
    let mut rows: Vec<&ProviderModel> = catalog
        .models()
        .iter()
        .filter(|m| provider.as_deref().is_none_or(|p| m.provider_id == p))
        .collect();
    rows.sort_unstable_by(|a, b| (&a.provider_id, &a.model_id).cmp(&(&b.provider_id, &b.model_id)));
    ensure!(
        !rows.is_empty(),
        "Provider not found: {}",
        provider.unwrap_or_default()
    );
    if json {
        let items: Vec<_> = rows
            .into_iter()
            .map(|m| {
                let mut e = jobj! { "ref": format!("{}/{}", m.provider_id, m.model_id), "id": m.model_id, "provider": m.provider_id, "source": m.source.as_str() };
                if let Some(n) = m.display_name.as_deref() { e["name"] = json!(n); }
                if m.capabilities.max_context > 0 { e["context"] = json!(m.capabilities.max_context); }
                if m.capabilities.max_output > 0 { e["output"] = json!(m.capabilities.max_output); }
                if let Some(c) = m.capabilities.cost { e["cost"] = json!(c); }
                if let Some(r) = m.reasoning { e["reasoning"] = json!(r); }
                e
            })
            .collect();
        return print_json(&items);
    }
    for m in rows {
        println!("{}/{}", m.provider_id, m.model_id);
    }
    Ok(())
}

pub(crate) fn cmd_model_default(model: Option<String>, json: bool) -> Result<()> {
    let cfg = active_config_path();
    let val = match model {
        None => config::parse()?.and_then(|p| p.default_model().map(str::to_owned)),
        Some(v) => {
            let t = v.trim();
            let (base, eff) = t.split_once('#').map_or((t, None), |(b, e)| (b, Some(e)));
            let (p, m) = base.split_once('/').with_context(|| {
                format!(
                    "default model must be `<provider>/<model>` (optionally `#<effort>`), got `{t}`"
                )
            })?;
            ensure!(
                !p.is_empty() && !m.is_empty() && !t.chars().any(char::is_whitespace),
                "default model must be `<provider>/<model>` without whitespace, got `{t}`"
            );
            if let Some(e) = eff {
                crate::provider::ReasoningEffort::parse(e)
                    .with_context(|| format!("invalid reasoning effort `{e}` in `{t}`"))?;
            }
            config::set_default_model(&cfg, t).map_err(anyhow::Error::msg)?;
            if !json {
                println!("Set default_model to `{t}` in {}", cfg.display());
                return Ok(());
            }
            Some(t.to_owned())
        }
    };
    if json {
        print_json(&jobj! { "default_model": val, "config": cfg.display().to_string() })?;
    } else {
        println!("{}", val.as_deref().unwrap_or("(not set)"));
    }
    Ok(())
}

#[derive(serde::Serialize)]
struct SessionRow {
    #[serde(skip_serializing_if = "Option::is_none")]
    profile: Option<String>,
    id: String,
    events: u64,
    started_ms: i64,
    archived_ms: Option<i64>,
    parent: Option<String>,
}

impl SessionRow {
    fn line(&self) -> String {
        format!(
            "{}{}  events={}  started_ms={}{}",
            self.profile
                .as_deref()
                .map_or_else(String::new, |p| format!("{p}  ")),
            self.id,
            self.events,
            self.started_ms,
            self.archived_ms
                .map_or_else(String::new, |ms| format!("  archived_ms={ms}"))
        )
    }
}

/// The rows `hya session list` shows from one database, newest first.
async fn session_rows(db: &str, all: bool, archived: bool) -> Result<Vec<SessionRow>> {
    let store = open_ro_store(db).await?;
    let mut list = store.list_sessions().await?;
    list.sort_by(|a, b| {
        b.started_millis
            .cmp(&a.started_millis)
            .then_with(|| a.session.cmp(&b.session))
    });
    let mut rows = Vec::new();
    for row in list {
        let p = store.read_projection_shared(row.session).await?;
        let arch = p.session.archived_at_millis();
        if if archived {
            arch.is_some()
        } else {
            all || (p.session.parent.is_none() && arch.is_none())
        } {
            rows.push(SessionRow {
                profile: None,
                id: row.session.to_string(),
                events: row.events,
                started_ms: row.started_millis,
                archived_ms: arch,
                parent: p.session.parent.map(|x| x.to_string()),
            });
        }
    }
    Ok(rows)
}

fn print_session_rows(rows: &[SessionRow], json: bool, archived: bool, place: &str) -> Result<()> {
    if json {
        return print_json(&rows);
    }
    if rows.is_empty() {
        let what = if archived {
            "no archived sessions"
        } else {
            "no sessions"
        };
        println!("{what} found in {place}");
    }
    for r in rows {
        println!("{}", r.line());
    }
    Ok(())
}

/// `hya session list --all-profiles`: every profile's database, read-only; profiles that
/// have no database yet are skipped and nothing is created.
pub(crate) async fn cmd_session_list_all_profiles(
    all: bool,
    archived: bool,
    json: bool,
) -> Result<()> {
    let mut rows = Vec::new();
    for (profile, db) in config::state::profile_dbs()? {
        if !Path::new(&db)
            .try_exists()
            .with_context(|| format!("check {db}"))?
        {
            continue;
        }
        let found = session_rows(&db, all, archived)
            .await
            .with_context(|| format!("profile {profile}"))?;
        rows.extend(found.into_iter().map(|r| SessionRow {
            profile: Some(profile.clone()),
            ..r
        }));
    }
    rows.sort_by(|a, b| (b.started_ms, &a.profile, &a.id).cmp(&(a.started_ms, &b.profile, &b.id)));
    print_session_rows(&rows, json, archived, "any profile")
}

pub(crate) async fn cmd_session(db: String, cmd: SessionCommand) -> Result<()> {
    match cmd {
        SessionCommand::List {
            all,
            archived,
            all_profiles: _,
            json,
        } => print_session_rows(
            &session_rows(&db, all, archived).await?,
            json,
            archived,
            &db,
        )?,
        SessionCommand::Archive { ref id } | SessionCommand::Unarchive { ref id } => {
            let archived = matches!(cmd, SessionCommand::Archive { .. });
            let session: SessionId = id
                .parse()
                .map_err(|_| anyhow::anyhow!("invalid session id: {id}"))?;
            match daemon::claim(&db, "session").await? {
                Writer::Server(srv) => {
                    let req = hya_api::v2::UpdateSessionRequest {
                        session: session.to_string(),
                        archived: Some(archived),
                        ..Default::default()
                    };
                    Sdk::for_local_daemon(srv.url.trim_end_matches('/'), "")?
                        .update_session(req)
                        .await
                        .map_err(|e| match e {
                            SdkError::Api { message, .. } => {
                                anyhow::anyhow!("{message}: {session}")
                            }
                            e => anyhow::Error::new(e)
                                .context(format!("reach the hya server at {}", srv.url)),
                        })?;
                }
                Writer::Direct(store) => {
                    let mut sigs = crate::signals::Signals::install()?;
                    let work = async {
                        store.claim_runtime_owner(crate::store::OwnerRunId::new())?;
                        let proj = store.read_projection_shared(session).await?;
                        let now = i64::try_from(daemon::unix_ms()).unwrap_or(i64::MAX);
                        let ev = session_archive_event(&proj, archived, now);
                        drop(proj);
                        if let Some(e) = ev.map_err(|e| anyhow::anyhow!("{e}: {session}"))? {
                            store.append_event(session, &e).await?;
                        }
                        Ok::<(), anyhow::Error>(())
                    };
                    let (out, stop) = tokio::select! { o = work => (o, None), s = sigs.recv() => (Ok(()), Some(s)) };
                    sigs.drain_store_on_exit(&store, stop.is_some()).await;
                    crate::signals::exit_if_stopped(stop);
                    out?;
                }
            }
            println!(
                "{} {session}",
                if archived { "archived" } else { "unarchived" }
            );
        }
        SessionCommand::Events { id } => {
            let mut out = String::new();
            for env in open_ro_store(&db).await?.replay(id.parse()?).await? {
                out.push_str(&serde_json::to_string(&env)?);
                out.push('\n');
            }
            write_stdout_ok(out.as_bytes(), "write envelope")?;
        }
    }
    Ok(())
}

pub(crate) fn cmd_config_schema(kind: &str, output: Option<PathBuf>) -> Result<()> {
    let s = published_schema(kind).context("unknown configuration schema")?;
    match output {
        Some(p) => std::fs::write(&p, s)?,
        None => print!("{s}"),
    }
    Ok(())
}

pub(crate) async fn registered_roots(db: &str, dir: Option<PathBuf>) -> Result<Vec<PathBuf>> {
    let dir = match dir {
        Some(d) => d.canonicalize()?,
        None => std::env::current_dir()?,
    };
    if db == ":memory:"
        || (!db.starts_with("file:")
            && !db.starts_with("sqlite:")
            && !Path::new(db).try_exists()?)
    {
        return Ok(Vec::new());
    }
    let proj =
        crate::engine::catalog_scope::resolve_project(&open_ro_store(db).await?, &dir).await?;
    Ok(proj
        .map(|p| p.roots.into_iter().map(PathBuf::from).collect())
        .unwrap_or_default())
}

/// The `roots` with full trust in `permissions.toml`.
pub(crate) fn trusted_roots(roots: &[PathBuf]) -> Result<Vec<PathBuf>> {
    let permissions = PermissionsStore::open(config::active_permissions_path()?)?;
    Ok(config::effective_roots_trust(&permissions.snapshot(), roots).trusted_all_roots)
}

pub(crate) async fn cmd_config(
    cmd: ConfigCommand,
    db: Result<String>,
    model: Option<String>,
    bare: bool,
    bundles: Option<&str>,
    yolo: bool,
) -> Result<()> {
    let paths = crate::version::paths::HyaPaths::from_env();
    let state = paths
        .state_dir
        .as_deref()
        .unwrap_or(Path::new(".local/state/hya"));
    // An unknown profile or broken config.toml is what `config validate` reports.
    let db = db.map(config::state::absolute_db);
    let cfg = active_config_path();
    let tui = env_path("HYA_TUI_TOML")
        .or_else(|| env_path("HYA_TUI_CONFIG").map(|p| p.with_file_name("tui.toml")))
        .unwrap_or_else(|| {
            paths
                .config_dir
                .as_deref()
                .unwrap_or(Path::new(".config/hya"))
                .join("tui.toml")
        });
    let load = async |dir, show| -> Result<_> {
        let db = db.as_deref().map_err(|e| anyhow::anyhow!("{e:#}"))?;
        let roots = registered_roots(db, dir).await?;
        let r = (|| load_effective_config(&cfg, &trusted_roots(&roots)?))();
        let rep = if show {
            r.map_err(|_| {
                anyhow::anyhow!(
                    "invalid configuration for {}; run hya config validate for diagnostics",
                    cfg.display()
                )
            })?
        } else {
            r?
        };
        Ok((rep, roots))
    };
    let tool_priority = hya_app::app::tool_priority::tool_priority_path(&cfg);
    match cmd {
        ConfigCommand::Schema { .. } => unreachable!(),
        ConfigCommand::Validate { dir, json } => {
            let res = async {
                config::validate_base_config(&cfg)?;
                let (rep, roots) = load(dir, false).await?;
                rep.validate(&cfg)?;
                validate_models_file(&models_path_from_report(&cfg, &rep))?;
                hya_app::app::tool_priority::validate_tool_priority_file(&tool_priority)?;
                for root in trusted_roots(&roots)? {
                    read_project_priority(&root)?;
                }
                config::validate_tui_file(&tui)
            }
            .await;
            match res {
                Ok(()) if json => println!("{}", json!({"ok": true})),
                Ok(()) => println!("Configuration OK"),
                Err(e) if json => {
                    println!("{}", json!({"ok": false, "error": format!("{e:#}")}));
                    std::process::exit(1);
                }
                Err(e) => return Err(e),
            }
        }
        ConfigCommand::Show { effective, json } => {
            let (mut rep, _) = load(None, true).await?;
            rep.apply_cli(model, bare, bundles, yolo)
                .map_err(|_| anyhow::anyhow!("invalid CLI configuration override"))?;
            let mut eff = serde_json::to_value(rep.table)?;
            config::redact_config_json(&mut eff);
            let prov: Vec<_> = rep
                .provenance
                .into_iter()
                .map(|(k, ss)| {
                    let ss: Vec<_> = ss
                        .iter()
                        .map(|s| match s {
                            ConfigSource::Default => "default".into(),
                            ConfigSource::Env(n) => format!("env:{n}"),
                            ConfigSource::Cli(f) => format!("cli:{f}"),
                            ConfigSource::Profile { path, .. }
                            | ConfigSource::BaseConfig(path)
                            | ConfigSource::ProjectShared(path)
                            | ConfigSource::ProjectLocal(path)
                            | ConfigSource::ExternalBundle(path)
                            | ConfigSource::Policy(path) => path.display().to_string(),
                        })
                        .collect();
                    (k, ss)
                })
                .collect();
            if json {
                let p: Vec<_> = prov
                    .into_iter()
                    .map(|(k, s)| jobj! { "key": k, "sources": s })
                    .collect();
                print_json(&jobj! { "effective": eff, "provenance": p })?;
            } else {
                print_json(&eff)?;
                if effective {
                    for (k, s) in prov {
                        println!("# {}: {}", k.join("."), s.join(" -> "));
                    }
                }
            }
        }
        ConfigCommand::Paths(jf) => {
            let (rep, roots) = load(None, false).await?;
            let (ap, root) = (rep.settings.active_profile(), roots.first());
            let prof_state = config::state::profile_state_dir(state, &config::state_profile()?);
            let tui_st = env_path("HYA_TUI_STATE")
                .or_else(|| env_path("HYA_TUI_CONFIG"))
                .unwrap_or_else(|| prof_state.join("tui-state.json"));
            let vals = jobj! {
                "hya_home": env_path("HYA_HOME"), "config_dir": paths.config_dir, "data_dir": paths.data_dir,
                "state_dir": state, "profile_state_dir": prof_state, "cache_dir": paths.cache_dir, "config_file": cfg,
                "models_file": models_path_from_report(&cfg, &rep), "permissions_file": config::permissions_path_from_report(&cfg, &rep),
                "tool_priority_file": tool_priority, "profiles_dir": cfg.with_file_name("profiles"), "active_profile": ap, "active_profile_file": profile_path(&cfg, ap)?,
                "auth_file": auth::auth_file_path(), "tui_config_file": tui, "tui_state_file": tui_st,
                "models_registry_cache": paths.cache_dir.as_ref().map(|p| p.join("models-registry.json")),
                "models_discovered_dir": paths.cache_dir.as_ref().map(|p| p.join("models-discovered")),
                "db_file": db?, "project_root": root,
                "project_config_file": root.map(|p| p.join(".hya/config.toml")),
                "project_local_config_file": root.map(|p| p.join(".hya/config.local.toml")),
                "project_tool_priority_file": root.map(|p| project_tool_priority_path(p)),
            };
            if jf.json {
                print_json(&vals)?;
            } else if let Some(o) = vals.as_object() {
                for (k, v) in o {
                    if let Some(s) = v.as_str() {
                        println!("{k} = {s}");
                    }
                }
            }
        }
    }
    Ok(())
}

pub(crate) fn cmd_trust(cmd: TrustCommand) -> Result<()> {
    let cfg = active_config_path();
    let (level, path) = match cmd {
        TrustCommand::Set { level, path } => (level.into(), path),
        TrustCommand::All { path } => (ProjectTrust::All, path),
        TrustCommand::Limited { path } => (ProjectTrust::Limited, path),
        TrustCommand::None { path } => (ProjectTrust::None, path),
        TrustCommand::PathFirst(args) => {
            let [path, level] = args.as_slice() else {
                bail!("expected hya trust <path> <none|limited|all>")
            };
            (
                level
                    .to_str()
                    .and_then(ProjectTrust::parse)
                    .context("trust must be none, limited, or all")?,
                Some(path.into()),
            )
        }
        TrustCommand::Show { path } => {
            let v = config::inspect_project_trust(&cfg, &cwd_or(path)?)?;
            println!(
                "{}: {}",
                v.canonical_path.display(),
                v.trust.map_or("undecided", |t| t.as_str())
            );
            v.detected_artifacts.iter().for_each(|a| println!("  {a}"));
            return Ok(());
        }
        TrustCommand::List(jf) => {
            let rows = config::list_project_trusts(&cfg)?;
            if jf.json {
                let items: Vec<_> = rows
                    .into_iter()
                    .map(|(p, t)| jobj! { "path": p, "trust": t })
                    .collect();
                print_json(&items)?;
            } else {
                for (p, t) in rows {
                    println!("{t}\t{}", p.display());
                }
            }
            return Ok(());
        }
    };
    let canon = config::inspect_project_trust(&cfg, &cwd_or(path)?)?.canonical_path;
    config::set_project_trust(&cfg, &canon, level)?;
    println!("{}: {level}", canon.display());
    Ok(())
}

pub(crate) async fn cmd_permissions(cmd: PermissionsCommand, db: &str) -> Result<()> {
    let cfg = active_config_path();
    match cmd {
        PermissionsCommand::Show {
            dir,
            json,
            session,
            backend,
        } => {
            let dir = cwd_or(dir)?;
            let exp = match (session, backend.as_deref()) {
                (Some(s), Some(u)) => live_grants(&Sdk::new(u, ""), s).await?,
                _ => None,
            };
            let view = config::inspect_project_trust(&cfg, &dir)?;
            let rr = registered_roots(db, Some(dir)).await;
            let mut roots = if exp.is_some() {
                rr.unwrap_or_default()
            } else {
                rr?
            };
            let perms = PermissionsStore::open(config::active_permissions_path()?)?.snapshot();
            let reg = !roots.is_empty();
            if !reg {
                roots.push(view.canonical_path.clone());
            }
            let trust = config::effective_roots_trust(&perms, &roots);
            let eff_trust = if trust.has_blocked || view.trust == Some(ProjectTrust::None) {
                ProjectTrust::None
            } else if crate::engine::catalog_scope::trusted_workdir(
                &view.canonical_path,
                &roots,
                &trust.trusted_all_roots,
            ) {
                ProjectTrust::All
            } else {
                ProjectTrust::Limited
            };
            let tr = if reg && eff_trust != ProjectTrust::None {
                trust.trusted_all_roots.as_slice()
            } else {
                &[]
            };
            let spec = config::effective_permission_spec(
                &perms,
                load_effective_config(&cfg, tr)?
                    .settings
                    .permission_preset(),
                &roots,
                None,
            )?;
            let mut vals = jobj! { "default_mode": spec.default_bundle_mode.as_deref().unwrap_or(spec.default_mode.as_str()), "bypass_ignores_deny": spec.bypass_ignores_deny, "allow": spec.allow, "ask": spec.ask, "deny": spec.deny, "additional_directories": spec.additional_directories, "trust": eff_trust };
            if let Some(s) = session {
                let grants = match exp {
                    Some(g) => g,
                    None if backend.is_none() => match crate::discovery::running(db).await {
                        Some(d) => {
                            match live_grants(&Sdk::for_local_daemon(d.url, "")?, s).await? {
                                Some(g) => g,
                                None => offline_grants(db, s).await?,
                            }
                        }
                        None => offline_grants(db, s).await?,
                    },
                    None => offline_grants(db, s).await?,
                };
                vals["active_grants"] = Value::Array(grants);
            }
            if json {
                print_json(&vals)?;
            } else if let Some(o) = vals.as_object() {
                for (k, v) in o {
                    println!("{k} = {v}");
                }
            }
        }
        PermissionsCommand::List(jf) => {
            let rows = config::list_permission_rules(&cfg)?;
            let sc = |s: &PermissionRuleScope| match s {
                PermissionRuleScope::Global => "global".into(),
                PermissionRuleScope::Project(p) => p.to_string_lossy().into_owned(),
            };
            if jf.json {
                let items: Vec<_> = rows.iter().map(|r| jobj! { "id": r.id, "scope": sc(&r.scope), "bucket": r.bucket.as_str(), "rule": r.rule }).collect();
                print_json(&items)?;
            } else {
                for r in &rows {
                    println!(
                        "{}\t{}\t{}\t{}",
                        r.id,
                        sc(&r.scope),
                        r.bucket.as_str(),
                        r.rule
                    );
                }
            }
        }
        PermissionsCommand::Add {
            bucket,
            rule,
            project,
        } => {
            config::add_permission_rule(&cfg, project.as_deref(), bucket.into(), &rule)?;
        }
        PermissionsCommand::Revoke {
            id_or_rule,
            project,
        } => {
            let removed = if let Some(r) = config::list_permission_rules(&cfg)?
                .into_iter()
                .find(|r| r.id == id_or_rule)
            {
                let root = match &r.scope {
                    PermissionRuleScope::Global => None,
                    PermissionRuleScope::Project(p) => Some(p.as_path()),
                };
                if let Some(p) = project {
                    ensure!(
                        root == Some(
                            config::inspect_project_trust(&cfg, &p)?
                                .canonical_path
                                .as_path()
                        ),
                        "permission rule is outside the selected Project scope"
                    );
                }
                r.remove(&cfg)?
            } else {
                config::remove_permission_rule(&cfg, project.as_deref(), None, &id_or_rule)?
            };
            ensure!(removed, "permission rule not found: {id_or_rule}");
        }
    }
    Ok(())
}

async fn live_grants(sdk: &Sdk, session: SessionId) -> Result<Option<Vec<Value>>> {
    let (sid, mut page, mut out) = (session.to_string(), PageRequest::default(), Vec::new());
    let mut resp = match sdk.list_session_grants(&sid, &page).await {
        Ok(r) => r,
        Err(SdkError::Http(e)) if e.is_connect() => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    loop {
        for g in resp.grants {
            let sc = match g.scope() {
                ApprovalScope::Step => "step",
                ApprovalScope::Turn => "turn",
                ApprovalScope::Session => "session",
                ApprovalScope::Call => "call",
                ApprovalScope::Always => "always",
                ApprovalScope::Unspecified => "unspecified",
            };
            out.push(jobj! { "id": g.id, "session": g.session, "tool_or_effect": g.tool_or_effect, "pattern": g.pattern, "scope": sc, "remaining_budget": g.remaining_budget });
        }
        let Some(info) = resp.page.filter(|i| i.has_more) else {
            return Ok(Some(out));
        };
        page.cursor = info.next_cursor;
        resp = sdk.list_session_grants(&sid, &page).await?;
    }
}

async fn offline_grants(db: &str, session: SessionId) -> Result<Vec<Value>> {
    let sid = session.to_string();
    Ok(open_ro_store(db).await?.with_projection(session, |p| {
        p.session.active_grants.values().filter_map(|g| {
            let sc = match g.scope {
                PermissionGrantScope::Step => "step", PermissionGrantScope::Turn => "turn", PermissionGrantScope::Session => "session",
                PermissionGrantScope::Call | PermissionGrantScope::Always => return None,
            };
            let tool = g.binding.as_ref().and_then(|b| b.selector.get("tool"));
            Some(jobj! { "id": g.id, "session": sid, "tool_or_effect": tool, "pattern": g.pattern, "scope": sc, "remaining_budget": g.budget })
        }).collect()
    }).await?)
}

pub(crate) async fn cmd_doctor(
    db: Result<String>,
    flags: &crate::app::RuntimeFlags,
    json: bool,
) -> Result<i32> {
    let cfg = active_config_path();
    let c_cfg = match config::parse() {
        Ok(Some(p)) => (
            true,
            format!(
                "{} ({} provider(s), default_model={})",
                cfg.display(),
                p.provider_count(),
                p.default_model().unwrap_or("(unset)")
            ),
            None,
        ),
        Ok(None) => (
            true,
            format!("{} (not created yet; defaults active)", cfg.display()),
            Some("run `hya provider add` to configure a model provider"),
        ),
        Err(e) => (
            false,
            format!("{}: {e}", cfg.display()),
            Some("fix TOML syntax or schema errors in config.toml"),
        ),
    };
    let c_auth = match auth::auth_dir() {
        None => (
            false,
            "no data directory (HYA_HOME / XDG_DATA_HOME / HOME unset)".into(),
            None,
        ),
        Some(dir) => match oauth::oauth_status_in(&dir, None) {
            Err(e) => (
                false,
                format!("failed to inspect {}: {e}", dir.display()),
                None,
            ),
            Ok(sts) => {
                let exp: Vec<_> = sts
                    .iter()
                    .filter(|s| s.expired)
                    .map(|s| s.provider.as_str())
                    .collect();
                if exp.is_empty() {
                    (
                        true,
                        format!("{} saved credential(s) in {}", sts.len(), dir.display()),
                        None,
                    )
                } else {
                    (
                        false,
                        format!("expired OAuth credential(s): {}", exp.join(", ")),
                        Some("re-authenticate with `hya auth login <provider> --oauth <type>`"),
                    )
                }
            }
        },
    };
    let c_bun = match crate::app::builtin_selection_for(flags.bare, flags.bundles.as_deref()) {
        Err(e) => (false, format!("invalid bundle selection: {e}"), None),
        Ok(sel) => {
            let mode = if flags.bare || sel.is_bare() {
                "bare"
            } else {
                "installed"
            };
            match crate::app::cli_resolution_for(flags.bare, flags.bundles.as_deref(), flags.pure)
                .await
            {
                Ok(resolution) => {
                    let mut detail = format!(
                        "{mode} bundle mode, {} CLI contribution(s)",
                        resolution.active.len()
                    );
                    let hint = if resolution.inactive.is_empty() {
                        None
                    } else {
                        let reasons = resolution
                            .inactive
                            .iter()
                            .map(|(entry, unmet)| format!("{}: {unmet}", entry.bundle_id))
                            .collect::<Vec<_>>();
                        detail.push_str(&format!(
                            "; {} inactive bundle(s) ({})",
                            reasons.len(),
                            reasons.join(", ")
                        ));
                        Some(
                            "run `hya bundle list` or `hya bundle install` to resolve missing prerequisites",
                        )
                    };
                    (true, detail, hint)
                }
                Err(e) => (
                    false,
                    format!("bundle CLI resolution failed: {e}"),
                    Some("run `hya bundle list` to inspect installed bundles"),
                ),
            }
        }
    };
    let c_dm = match &db {
        Err(e) => (
            false,
            format!("{e:#}"),
            Some("fix `profile` in config.toml, or create the profile with `hya profile create`"),
        ),
        Ok(db) => match crate::discovery::running(db).await {
            Some(f) => (
                true,
                format!(
                    "running pid {} at {} (v{}, db {db})",
                    f.pid, f.url, f.version
                ),
                None,
            ),
            None => (
                true,
                format!("stopped for {db}"),
                Some("start with `hya server start` or launch bare `hya`"),
            ),
        },
    };
    let c_fe = match crate::frontend::check_bun(crate::app::plugins::find_bun()) {
        Ok(p) => (true, format!("Bun available at {}", p.display()), None),
        Err(r) => (
            true,
            format!("Bun unavailable ({r})"),
            Some(
                "interactive `hya` needs Bun; headless `hya exec` and `hya server` work without it",
            ),
        ),
    };
    let checks = [
        ("config", c_cfg),
        ("auth", c_auth),
        ("bundles", c_bun),
        ("daemon", c_dm),
        ("frontend", c_fe),
    ];
    let healthy = checks.iter().all(|(_, c)| c.0);
    if json {
        let cs: Vec<_> = checks
            .into_iter()
            .map(|(n, (ok, d, h))| {
                let mut o = jobj! { "name": n, "ok": ok, "detail": d };
                if let Some(h) = h {
                    o["hint"] = json!(h);
                }
                o
            })
            .collect();
        print_json(
            &jobj! { "version": crate::version::VERSION, "healthy": healthy, "checks": cs },
        )?;
    } else {
        println!("hya doctor (v{})", crate::version::VERSION);
        for (n, (ok, d, h)) in checks {
            println!("  [{}] {:<10} {d}", if ok { "ok  " } else { "FAIL" }, n);
            if let Some(h) = h {
                println!("         hint: {h}");
            }
        }
    }
    Ok(i32::from(!healthy))
}

pub(crate) fn render_completions(shell: CompletionShell, root: &ClapCommand) -> String {
    fn vis(c: &ClapCommand) -> Vec<&ClapCommand> {
        c.get_subcommands()
            .filter(|s| !s.is_hide_set() && s.get_name() != "help")
            .collect()
    }
    fn collect<'a>(c: &'a ClapCommand, p: &[&str], out: &mut Vec<(Vec<String>, &'a ClapCommand)>) {
        out.push((p.iter().map(|s| (*s).to_owned()).collect(), c));
        for s in vis(c) {
            let mut n = p.to_vec();
            n.push(s.get_name());
            collect(s, &n, out);
        }
    }
    let flags = |c: &ClapCommand| {
        let mut f: Vec<_> = c
            .get_arguments()
            .filter(|a| !a.is_hide_set())
            .flat_map(|a| {
                a.get_long()
                    .map(|l| format!("--{l}"))
                    .into_iter()
                    .chain(a.get_short().map(|s| format!("-{s}")))
            })
            .chain(["--help".into()])
            .collect();
        f.sort_unstable();
        f.dedup();
        f
    };
    let esc = |s: &str| s.replace('\'', "'\\''");
    let (bin, mut nodes, mut out) = (root.get_name(), Vec::new(), String::new());
    collect(root, &[], &mut nodes);
    match shell {
        CompletionShell::Bash => {
            let _ = writeln!(
                out,
                "# bash completion for {bin}\n_{bin}_completions() {{\n    local cur=\"${{COMP_WORDS[COMP_CWORD]}}\" path=\"\" w\n    for ((i=1; i<COMP_CWORD; i++)); do w=\"${{COMP_WORDS[i]}}\"; [[ \"$w\" == -* ]] && continue; path=\"${{path:+$path }}$w\"; done\n    case \"$path\" in"
            );
            for (p, c) in &nodes {
                let w: Vec<_> = vis(c)
                    .into_iter()
                    .map(|s| s.get_name().to_owned())
                    .chain(flags(c))
                    .collect();
                let _ = writeln!(
                    out,
                    "        \"{}\") COMPREPLY=( $(compgen -W \"{}\" -- \"$cur\") ) ;;",
                    p.join(" "),
                    w.join(" ")
                );
            }
            let _ = writeln!(
                out,
                "        *) COMPREPLY=() ;;\n    esac\n}}\ncomplete -F _{bin}_completions {bin}"
            );
        }
        CompletionShell::Zsh => {
            let _ = writeln!(
                out,
                "#compdef {bin}\n_{bin}() {{\n    local -a subcmds opts; local path=\"\" i w\n    for ((i=2; i<CURRENT; i++)); do w=\"${{words[i]}}\"; [[ \"$w\" == -* ]] && continue; path=\"${{path:+$path }}$w\"; done\n    case \"$path\" in"
            );
            for (p, c) in &nodes {
                let subs: Vec<_> = vis(c)
                    .into_iter()
                    .map(|s| {
                        format!(
                            "'{}:{}'",
                            s.get_name(),
                            esc(&s
                                .get_about()
                                .map(|a| a.to_string())
                                .unwrap_or_default()
                                .replace(':', "\\:"))
                        )
                    })
                    .collect();
                let fls: Vec<_> = flags(c).into_iter().map(|f| format!("'{f}'")).collect();
                let _ = writeln!(out, "        '{}')", p.join(" "));
                if !subs.is_empty() {
                    let _ = writeln!(
                        out,
                        "            subcmds=({}); _describe 'command' subcmds",
                        subs.join(" ")
                    );
                }
                if !fls.is_empty() {
                    let _ = writeln!(
                        out,
                        "            opts=({}); _arguments $opts",
                        fls.join(" ")
                    );
                }
                let _ = writeln!(out, "            ;;");
            }
            let _ = writeln!(out, "    esac\n}}\ncompdef _{bin} {bin}");
        }
        CompletionShell::Fish => {
            let _ = writeln!(out, "# fish completion for {bin}");
            for (p, c) in &nodes {
                let cond = if p.is_empty() {
                    "__fish_use_subcommand".into()
                } else {
                    let mut parts: Vec<_> = p
                        .iter()
                        .map(|s| format!("__fish_seen_subcommand_from {s}"))
                        .collect();
                    let ch: Vec<_> = vis(c).into_iter().map(ClapCommand::get_name).collect();
                    if !ch.is_empty() {
                        parts.push(format!("not __fish_seen_subcommand_from {}", ch.join(" ")));
                    }
                    parts.join("; and ")
                };
                for s in vis(c) {
                    let _ = writeln!(
                        out,
                        "complete -c {bin} -f -n '{cond}' -a '{}' -d '{}'",
                        s.get_name(),
                        esc(&s.get_about().map(|a| a.to_string()).unwrap_or_default())
                    );
                }
                for a in c.get_arguments().filter(|a| !a.is_hide_set()) {
                    let mut l = format!("complete -c {bin} -n '{cond}'");
                    if let Some(long) = a.get_long() {
                        let _ = write!(l, " -l {long}");
                    }
                    if let Some(sh) = a.get_short() {
                        let _ = write!(l, " -s {sh}");
                    }
                    if let Some(h) = a
                        .get_help()
                        .map(|h| h.to_string())
                        .filter(|h| !h.is_empty())
                    {
                        let _ = write!(l, " -d '{}'", esc(&h));
                    }
                    let _ = writeln!(out, "{l}");
                }
            }
        }
        CompletionShell::Powershell => {
            let _ = writeln!(
                out,
                "# PowerShell completion for {bin}\nRegister-ArgumentCompleter -Native -CommandName '{bin}' -ScriptBlock {{\n    param($w, $ast, $pos)\n    $path = ($ast.CommandElements | Select-Object -Skip 1 | ForEach-Object {{ $_.Extent.Text }} | Where-Object {{ $_ -notlike '-*' -and $_ -ne $w }}) -join ' '\n    $cands = switch ($path) {{"
            );
            for (p, c) in &nodes {
                let w: Vec<_> = vis(c)
                    .into_iter()
                    .map(|s| format!("'{}'", s.get_name()))
                    .chain(flags(c).into_iter().map(|f| format!("'{f}'")))
                    .collect();
                let _ = writeln!(out, "        '{}' {{ @({}) }}", p.join(" "), w.join(", "));
            }
            let _ = writeln!(
                out,
                "        default {{ @() }}\n    }}\n    $cands | Where-Object {{ $_ -like \"$w*\" }} | ForEach-Object {{ [System.Management.Automation.CompletionResult]::new($_, $_, 'ParameterValue', $_) }}\n}}"
            );
        }
    }
    out
}

fn cred_label(c: &auth::AuthCredential) -> String {
    let (ot, id, st) = match c {
        auth::AuthCredential::OAuth(o) => (
            &o.oauth_type,
            o.id_token
                .as_deref()
                .and_then(oauth::id_token_email)
                .or_else(|| o.account_id.clone()),
            "",
        ),
        auth::AuthCredential::SignedOut(a) => (
            &a.oauth_type,
            a.email.clone().or_else(|| a.account_id.clone()),
            ", signed out",
        ),
        auth::AuthCredential::Api { .. } => return "api key".into(),
    };
    match id {
        Some(a) => format!("oauth {ot}, {a}{st}"),
        None => format!("oauth {ot}{st}"),
    }
}
fn account_choices(p: &str, accs: &[auth::SavedAccount]) -> String {
    let s: Vec<_> = accs
        .iter()
        .map(|a| match &a.label {
            Some(lbl) => format!("{} [{lbl}] ({})", a.id, cred_label(&a.credential)),
            None => format!("{} ({})", a.id, cred_label(&a.credential)),
        })
        .collect();
    format!("{} (`hya auth logout {p} <id>`)", s.join(", "))
}
pub(crate) fn oauth_login_summary(r: &oauth::OAuthLoginResult) -> String {
    let provider_url = r
        .provider_base_url
        .as_ref()
        .map_or_else(String::new, |url| format!(" (base_url: {url})"));
    format!(
        "Saved OAuth credentials for provider '{}' ({}) as account {}, now active.\n  auth:   {}\n  config: {}{provider_url}\n  endpoint: {} (kind: {})",
        r.provider,
        r.oauth_type,
        r.account,
        r.auth_path.display(),
        r.config_path.display(),
        r.endpoint,
        r.kind,
    )
}

pub(crate) async fn cmd_acp_login(
    provider: String,
    api_key_stdin: bool,
    db: &str,
    flags: &crate::app::RuntimeFlags,
) -> Result<()> {
    let mut oauth_type = None;
    if !api_key_stdin && std::io::stdin().is_terminal() {
        let declaration = config::provider_declarations()?
            .into_iter()
            .find(|d| d.id == provider);
        if let Some(d) = declaration {
            let kinds = flags
                .load_provider_kinds(&crate::app::bundle_registry::installed())
                .await?;
            if let Some(protocol) = kinds.protocol(&d.kind) {
                oauth_type = kinds
                    .oauth_types()
                    .find(|t| {
                        kinds
                            .oauth_kind(t)
                            .is_some_and(|k| k.protocol.kind() == protocol.kind())
                    })
                    .map(str::to_owned);
            }
        }
    }
    cmd_auth(
        AuthCommand::Login {
            provider: Some(provider),
            oauth_type,
            account: None,
            new_account: false,
            label: None,
            loopback: false,
            no_browser: false,
            browser: false,
            register_model: None,
            base_url: None,
            api_key_stdin,
        },
        db,
        flags,
    )
    .await
}

pub(crate) async fn cmd_auth(
    cmd: AuthCommand,
    db: &str,
    flags: &crate::app::RuntimeFlags,
) -> Result<()> {
    let sync_if = |p: String| async move {
        if config::provider_declarations()?.iter().any(|d| d.id == p) {
            sync_running_backend(db, &p, true).await;
        }
        anyhow::Ok(())
    };
    match cmd {
        AuthCommand::Login {
            provider: Some(provider),
            oauth_type: None,
            new_account,
            label,
            base_url,
            api_key_stdin,
            ..
        } => {
            ensure!(
                crate::provider::valid_provider_id(&provider),
                "invalid provider id `{provider}`: use letters, digits, `-`, or `_`"
            );
            if let Some(ref lbl) = label {
                auth::validate_account_label(lbl)?;
            }
            if let Some(ref url) = base_url {
                config::validate_base_url(url).map_err(anyhow::Error::msg)?;
            }
            let token = if api_key_stdin {
                read_stdin_key(true)?
            } else {
                let e = ask(&format!("API key for `{provider}` (input hidden): "), true)?.context(
                    "no API key on stdin; pass `--api-key-stdin` when running non-interactively",
                )?;
                ensure!(!e.trim().is_empty(), "API key must not be empty");
                e.trim().to_owned()
            };
            let acc = auth::save_token_with_options(
                &provider,
                &token,
                auth::SaveAccountOptions {
                    mode: if new_account {
                        auth::SaveAccountMode::InsertNew
                    } else {
                        auth::SaveAccountMode::ReplaceOrInsert
                    },
                    label: label.clone(),
                    base_url,
                    headers: Default::default(),
                },
            )?;
            match label {
                Some(lbl) => println!(
                    "Saved auth token for provider '{provider}' as account {acc} ({lbl}), now active."
                ),
                None => println!(
                    "Saved auth token for provider '{provider}' as account {acc}, now active."
                ),
            }
            sync_if(provider).await?;
        }
        AuthCommand::Login {
            provider,
            oauth_type,
            account,
            new_account,
            label,
            loopback,
            no_browser,
            browser,
            register_model,
            base_url,
            ..
        } => {
            let kinds = flags
                .load_provider_kinds(&crate::app::bundle_registry::installed())
                .await?;
            let (provider, ot, loopback, browser) = if let Some(id) = provider {
                (
                    id,
                    oauth_type.context("missing OAuth type")?,
                    loopback,
                    (browser || no_browser).then_some(browser),
                )
            } else {
                use login_menu::LoginMethod;
                let oauth = match login_menu::choose_provider(&kinds)? {
                    LoginMethod::OAuth(oauth) => oauth,
                    LoginMethod::External(kind) => {
                        return login_menu::external(&kinds, db, kind).await;
                    }
                    LoginMethod::ApiKey { fixed_kind } => {
                        return login_menu::api_key(&kinds, db, fixed_kind).await;
                    }
                };
                let flow = &oauth.flow;
                let id = config::available_provider_id(
                    &kinds,
                    provider_kinds::suggested_oauth_id(flow.oauth_type()),
                    Some(oauth.protocol.kind()),
                )?;
                (
                    id,
                    flow.oauth_type().to_owned(),
                    flow.supports_loopback(),
                    Some(true),
                )
            };
            let opts = OAuthLoginOptions {
                provider,
                oauth_type: ot.trim().into(),
                account,
                new_account,
                label,
                loopback,
                browser,
                model: register_model,
                base_url,
                proxy: None,
                auth_dir: None,
                config_path: None,
                timeout: std::time::Duration::from_secs(600),
                interaction: std::sync::Arc::new(crate::provider::login::TerminalLoginInteraction),
            };
            let r = oauth::login(opts, &kinds)
                .await
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            println!("{}", oauth_login_summary(&r));
            if r.models_from_catalog {
                println!(
                    "  catalog preview: {} models (preferred {}/{})",
                    r.models.len(),
                    r.provider,
                    r.model
                );
                r.models.iter().for_each(|id| println!("    - {id}"));
            } else {
                println!("  models: discovered on next startup; no guessed model was written");
            }
            sync_running_backend(db, &r.provider, true).await;
        }
        AuthCommand::Logout {
            provider,
            account,
            forget,
        } => {
            let store = auth::default_store()?;
            let accs = store.accounts(&provider)?;
            let id = match (account, accs.as_slice()) {
                (Some(id), _) => id,
                (None, [only]) => only.id,
                (None, []) => {
                    let s = auth::list_tokens()?;
                    bail!(
                        "no saved credentials for `{provider}`; saved: {} (see `hya auth list`)",
                        if s.is_empty() {
                            "none".into()
                        } else {
                            s.join(", ")
                        }
                    );
                }
                (None, _) => bail!(
                    "`{provider}` has {} accounts; name one: {}",
                    accs.len(),
                    account_choices(&provider, &accs)
                ),
            };
            let logout = store.begin_logout(&provider, id)?.with_context(|| {
                format!(
                    "`{provider}` has no account {id}; saved: {}",
                    account_choices(&provider, &accs)
                )
            })?;
            let lbl = cred_label(logout.credential());
            let kinds = if logout.credential().oauth().is_some() {
                flags
                    .load_provider_kinds(&crate::app::bundle_registry::installed())
                    .await
                    .ok()
            } else {
                None
            };
            if let Some(w) = oauth::logout(
                logout,
                forget,
                kinds.as_deref(),
                &active_config_path(),
                &provider,
            )
            .await?
            {
                eprintln!("hya: `{provider}` account {id}: {w}");
            }
            println!("Logged out `{provider}` account {id} ({lbl}).");
            if let Some(a) = store.accounts(&provider)?.into_iter().find(|a| a.active) {
                println!(
                    "`{provider}` now uses account {} ({}).",
                    a.id,
                    cred_label(&a.credential)
                );
            }
            sync_if(provider).await?;
        }
        AuthCommand::Use { provider, account } => {
            let store = auth::default_store()?;
            let id = match store.activate_by_ref(&provider, &account) {
                Ok(id) => id,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    bail!(
                        "`{provider}` has no account `{account}`; saved: {}",
                        account_choices(&provider, &store.accounts(&provider)?)
                    );
                }
                Err(e) => return Err(e.into()),
            };
            if account == id.to_string() {
                println!("`{provider}` now uses account {id}.");
            } else {
                println!("`{provider}` now uses account {id} ({account}).");
            }
            sync_if(provider).await?;
        }
        AuthCommand::List { provider, json } => {
            let dir = auth::auth_dir()
                .context("no Hya data directory (set HYA_HOME, XDG_DATA_HOME, or HOME)")?;
            let saved = oauth::oauth_status_in(&dir, provider.as_deref())
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            let decls: Vec<_> = config::provider_declarations()?
                .into_iter()
                .filter(|d| provider.as_deref().is_none_or(|id| d.id == id))
                .collect();
            let mut ids: Vec<&str> = decls.iter().map(|d| d.id.as_str()).collect();
            for s in &saved {
                if !ids.contains(&s.provider.as_str()) {
                    ids.push(&s.provider);
                }
            }
            let rows: Vec<_> = ids
                .into_iter()
                .map(|id| {
                    (
                        id,
                        decls.iter().find(|d| d.id == id),
                        saved
                            .iter()
                            .filter(|s| s.provider == id)
                            .collect::<Vec<_>>(),
                    )
                })
                .collect();
            if json {
                let items: Vec<_> = rows.iter().map(|(id, d, accs)| {
                    let ac: Vec<_> = accs.iter().map(|s| jobj! { "id": s.account, "label": s.label, "base_url": s.base_url, "active": s.active, "signed_in": s.signed_in, "credential": s.kind, "oauth_type": s.oauth_type, "account_id": s.account_id, "email": s.email, "expires_at": s.expires_at, "expired": s.expired }).collect();
                    jobj! { "provider": id, "provider_kind": d.map(|d| &d.kind), "config_api_key": d.is_some_and(|d| d.inline_api_key), "accounts": ac }
                }).collect();
                return print_json(&items);
            }
            if rows.is_empty() {
                println!(
                    "No providers configured and no credentials saved.\nLog in with `hya auth login`."
                );
                return Ok(());
            }
            for (id, d, accs) in rows {
                let kind = d.map_or("(not in models.toml)", |d| d.kind.as_str());
                let tail = match (accs.is_empty(), d) {
                    (false, _) => "",
                    (true, Some(d)) if d.inline_api_key => "  config api_key",
                    (true, _) => "  no credentials saved in Hya",
                };
                println!("{id}  {kind}{tail}");
                for s in accs {
                    let lbl = match &s.oauth_type {
                        Some(ot) => match s.email.as_ref().or(s.account_id.as_ref()) {
                            Some(a) => format!("oauth {ot}, {a}"),
                            None => format!("oauth {ot}"),
                        },
                        None => "api key".into(),
                    };
                    print!("  {} {}", if s.active { '*' } else { ' ' }, s.account);
                    if let Some(name) = &s.label {
                        print!(" ({name})");
                    }
                    print!("  {lbl}");
                    if let Some(url) = &s.base_url {
                        print!("  base_url={url}");
                    }
                    if !s.signed_in {
                        print!("  signed out");
                    } else if let Some(ot) = &s.oauth_type {
                        print!("  expires={}", s.expires_at.as_deref().unwrap_or("?"));
                        if s.expired {
                            print!("  EXPIRED (re-login: hya auth login {id} --oauth {ot})");
                        }
                    }
                    println!();
                }
            }
            println!("* = active account. Switch with `hya auth use <provider> <id-or-label>`.");
        }
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use clap::CommandFactory as _;

    #[test]
    fn login_summary_keeps_provider_url_and_account_endpoint_separate() {
        let provider_url = "https://configured.invalid/v1";
        let account_url = "https://account.invalid/v1";
        let result = oauth::OAuthLoginResult {
            provider: "oauth-test".into(),
            oauth_type: "test".into(),
            kind: "test-oauth".into(),
            account: 1,
            auth_path: "auth.json".into(),
            config_path: "models.toml".into(),
            provider_base_url: Some(provider_url.into()),
            endpoint: account_url.into(),
            model: "model".into(),
            models: Vec::new(),
            models_from_catalog: false,
        };
        let summary = crate::admin::oauth_login_summary(&result);
        let config_line = summary
            .lines()
            .find(|line| line.contains("config:"))
            .unwrap();
        assert!(config_line.contains(provider_url), "{summary}");
        assert!(!config_line.contains(account_url), "{summary}");
        assert!(
            summary.contains(&format!("endpoint: {account_url}")),
            "{summary}"
        );
    }

    #[test]
    fn suggested_id_and_completions_work() {
        use providers::suggested_id;
        assert_eq!(suggested_id("https://api.openai.com/v1"), "openai");
        assert_eq!(suggested_id("http://127.0.0.1:8080/v1"), "local");
        assert_eq!(suggested_id("https://api.hya.dev/v1"), "provider");
        let cmd = Cli::command();
        for (sh, m) in [
            (CompletionShell::Bash, "complete -F _hya_completions hya"),
            (CompletionShell::Zsh, "#compdef hya"),
            (CompletionShell::Fish, "complete -c hya"),
            (CompletionShell::Powershell, "Register-ArgumentCompleter"),
        ] {
            assert!(render_completions(sh, &cmd).contains(m));
        }
    }
}
