//! Provider selection, discovery and updates shared by model, auth and provider commands.
use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, IsTerminal as _};

use anyhow::{Context as _, Result, ensure};
use serde_json::{Value, json};

use crate::app::config::SavedProviderKey;
use crate::app::config::{self, active_config_path};
use crate::app::provider_control::persist_provider_upsert;
use crate::app::{auth, provider_kinds};
use crate::cli_args::ProviderCommand;
use crate::cli_io::{ask, print_json, read_stdin_key};
use crate::jobj;
use crate::provider::ProviderCatalogSnapshot;

fn ask_req(q: &str, flag: &str, hidden: bool) -> Result<String> {
    ask(q, hidden)?.with_context(|| format!("no answer on stdin; pass {flag}"))
}

fn ask_until<T>(q: &str, flag: &str, mut f: impl FnMut(String) -> Result<T, String>) -> Result<T> {
    loop {
        match f(ask_req(q, flag, false)?) {
            Ok(v) => return Ok(v),
            Err(e) => eprintln!("{e}"),
        }
    }
}

fn confirm(q: &str) -> Result<bool> {
    Ok(ask(&format!("{q} [y/N] "), false)?
        .is_some_and(|a| matches!(a.to_ascii_lowercase().as_str(), "y" | "yes")))
}

pub(super) async fn load_catalog(
    db: &str,
    only: Option<&str>,
    refresh: bool,
    bootstrap: bool,
    flags: &crate::app::RuntimeFlags,
) -> Result<std::sync::Arc<ProviderCatalogSnapshot>> {
    if bootstrap {
        config::first_run_config_bootstrap()?;
    }
    let refreshed = if refresh && !flags.bare && flags.bundles.is_none() && !flags.pure {
        refresh_through_backend(db, only).await?
    } else {
        None
    };
    let (router, mut catalog, kinds, mut pending) = if bootstrap {
        let rt = crate::app::resolve_runtime(None, flags.clone()).await?;
        (rt.router, rt.catalog, rt.kinds, rt.pending_discovery)
    } else {
        let kinds = flags
            .load_provider_kinds(&crate::app::bundle_registry::installed())
            .await?;
        let res =
            config::resolve(config::parse()?.context("models.toml is missing")?, &kinds).await?;
        (res.router, res.catalog, kinds, Vec::new())
    };
    if let Some(ref r) = refreshed {
        pending.retain(|e| !r.contains(&e.provider_id));
    }
    if refresh && refreshed.is_none() {
        let ids = only.map(|id| BTreeSet::from([id.to_owned()]));
        let reb = config::rebuild_providers(
            ids.as_ref(),
            config::DiscoverMode::Always,
            catalog.as_ref(),
            &router,
            &kinds,
        )
        .await?;
        if bootstrap {
            for (pid, d) in &reb.discovery {
                if let Some(e) = d.error_message() {
                    eprintln!("hya: {pid}: model list {}: {e}", d.label());
                }
            }
        }
        catalog = reb.catalog;
    } else if !pending.is_empty() {
        catalog = config::refresh_pending_catalogs(pending, catalog.as_ref(), &router)
            .await?
            .1;
    }
    Ok(catalog)
}

fn provider_auth_label(id: &str, inline_api_key: bool, json: bool) -> Result<&'static str> {
    let (a, b) = match auth::load_credential(id)? {
        Some(c) if !c.signed_in() => ("signed_out", "signed out"),
        Some(c) if c.oauth().is_some() => ("oauth", "oauth"),
        Some(_) => ("saved_key", "saved key"),
        None if inline_api_key => ("config_api_key", "config api_key"),
        None => ("none", "no key"),
    };
    Ok(if json { a } else { b })
}

fn check_provider_id(id: &str) -> Result<(), String> {
    if crate::provider::valid_provider_id(id) && id != "hya" {
        Ok(())
    } else {
        Err(format!(
            "invalid provider id `{id}`: use letters, digits, `-`, or `_` (not `hya`)"
        ))
    }
}

pub(super) fn ask_base_url(prompt: &str, cancelled: &str) -> Result<String> {
    use rustyline::error::ReadlineError;

    let interactive = io::stdin().is_terminal() && io::stdout().is_terminal();
    #[cfg(unix)]
    let _guard = interactive
        .then(crate::cli_io::TerminalGuard::restore_on_signal)
        .transpose()?;
    let mut editor = interactive
        .then(rustyline::DefaultEditor::new)
        .transpose()?;
    loop {
        let url = match &mut editor {
            Some(editor) => match editor.readline(prompt) {
                Ok(line) => line.trim().to_owned(),
                Err(ReadlineError::Interrupted | ReadlineError::Eof) => {
                    anyhow::bail!("{cancelled}")
                }
                Err(error) => return Err(error.into()),
            },
            None => ask(prompt, false)?.with_context(|| cancelled.to_owned())?,
        };
        match normalize_base_url(url) {
            Ok(url) => return Ok(url),
            Err(e) => eprintln!("{e}"),
        }
    }
}

fn normalize_base_url(mut url: String) -> Result<String, String> {
    config::validate_base_url(&url)?;
    url.truncate(url.trim_end_matches('/').len());
    Ok(url)
}

pub(super) fn suggested_id(base_url: &str) -> String {
    let host = reqwest::Url::parse(base_url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_ascii_lowercase))
        .unwrap_or_default();
    if host.is_empty()
        || host == "localhost"
        || host.parse::<std::net::IpAddr>().is_ok()
        || host.starts_with('[')
    {
        return "local".into();
    }
    let label = host
        .split('.')
        .find(|l| !matches!(*l, "api" | "www" | "gateway"))
        .unwrap_or("provider");
    let id: String = provider_kinds::provider_id_chars(label).collect();
    if check_provider_id(&id).is_ok() {
        id
    } else {
        "provider".into()
    }
}

pub(crate) async fn cmd_provider(
    cmd: ProviderCommand,
    db: String,
    flags: &crate::app::RuntimeFlags,
) -> Result<()> {
    let confirm_rep = |id: &str, yes: bool| -> Result<()> {
        if let Some(ex) = config::provider_declarations()?
            .into_iter()
            .find(|p| p.id == id)
        {
            ensure!(
                yes || confirm(&format!(
                    "Provider `{id}` exists ({}, {}). Replace it?",
                    ex.kind, ex.base_url
                ))?,
                "provider `{id}` left unchanged"
            );
        }
        Ok(())
    };
    match cmd {
        ProviderCommand::Add(args) => {
            if let Some(n) = &args.name {
                check_provider_id(n).map_err(anyhow::Error::msg)?;
                confirm_rep(n, args.yes)?;
            }
            let kinds = flags
                .load_provider_kinds(&crate::app::bundle_registry::installed())
                .await?;
            let given = args
                .protocol
                .as_deref()
                .map(|l| {
                    kinds.protocol(l).map(|p| p.kind()).ok_or_else(|| {
                        anyhow::anyhow!("--protocol: {}", config::unknown_kind(l, &kinds))
                    })
                })
                .transpose()?;
            let proxy = args
                .proxy
                .as_deref()
                .map(str::trim)
                .filter(|p| !p.is_empty());
            if let Some(p) = proxy {
                crate::provider::validate_proxy_url(p)
                    .map_err(|e| anyhow::anyhow!("--proxy: {e}"))?;
            }
            let base_url = match args.base_url {
                Some(u) => normalize_base_url(u).map_err(anyhow::Error::msg)?,
                None if given.is_some_and(|k| kinds.endpoint_optional(k)) => String::new(),
                None => ask_base_url(
                    "Base URL (e.g. https://api.openai.com/v1): ",
                    "no answer on stdin; pass --base-url",
                )?,
            };
            let protocol = match given {
                Some(p) => p,
                None => {
                    let menu: Vec<_> = kinds
                        .protocols()
                        .map(|(l, p)| (l, p.description()))
                        .collect();
                    let guess = menu
                        .iter()
                        .position(|(l, _)| base_url.contains(l))
                        .or_else(|| menu.iter().position(|(l, _)| *l == "openai"))
                        .unwrap_or(0);
                    let w = menu.iter().map(|(l, _)| l.len()).max().unwrap_or(0);
                    eprintln!("Protocol:");
                    for (i, (l, d)) in menu.iter().enumerate() {
                        eprintln!("  {}) {l:<w$}  {d}", i + 1);
                    }
                    ask_until(&format!("Choose [{}]: ", guess + 1), "--protocol", |a| {
                        let ch = if a.is_empty() {
                            menu.get(guess)
                        } else {
                            a.parse::<usize>()
                                .ok()
                                .and_then(|n| n.checked_sub(1))
                                .and_then(|i| menu.get(i))
                                .or_else(|| menu.iter().find(|(l, _)| *l == a))
                        };
                        ch.map(|(l, _)| *l)
                            .ok_or_else(|| format!("choose 1-{} or a kind label", menu.len()))
                    })?
                }
            };
            let self_auth = kinds.endpoint_optional(protocol)
                && kinds
                    .process_provider(protocol)
                    .is_some_and(|p| p.info().supports_subscription_auth);
            let keep_key = self_auth && !args.api_key_stdin && args.api_key.is_none();
            let raw_key = if args.api_key_stdin {
                read_stdin_key(false)?
            } else if let Some(k) = args.api_key {
                k
            } else if self_auth {
                String::new()
            } else {
                ask_req(
                    "API key (input hidden; empty for none): ",
                    "--api-key-stdin",
                    true,
                )?
            };
            let api_key = Some(raw_key.trim()).filter(|k| !k.is_empty());
            let id = match args.name {
                Some(id) => id,
                None => {
                    let sug = suggested_id(&base_url);
                    let id = ask_until(&format!("Provider name [{sug}]: "), "--name", |a| {
                        let id = if a.is_empty() { sug.clone() } else { a };
                        check_provider_id(&id).map(|()| id)
                    })?;
                    confirm_rep(&id, args.yes)?;
                    id
                }
            };
            let saved_proxy = if proxy.is_none() {
                config::configured_proxy(&active_config_path(), &id)?
            } else {
                None
            };
            if base_url.is_empty() {
                eprintln!("Fetching models from {protocol} …");
            } else {
                eprintln!("Fetching models from {base_url}/models …");
            }
            let key_op = if keep_key {
                SavedProviderKey::Keep
            } else {
                api_key.map_or(SavedProviderKey::Remove, SavedProviderKey::Set)
            };
            let disc = config::probe_provider(
                &id,
                protocol,
                &base_url,
                key_op,
                proxy.or(saved_proxy.as_deref()),
                &kinds,
            )
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))?;
            let ids = disc.model_ids();
            if disc.ok() {
                println!(
                    "Found {} model{}:",
                    ids.len(),
                    if ids.len() == 1 { "" } else { "s" }
                );
                if !ids.is_empty() {
                    println!(
                        "  {}",
                        ids.iter().take(20).cloned().collect::<Vec<_>>().join(", ")
                    );
                    if ids.len() > 20 {
                        println!("  … and {} more (`hya model list`)", ids.len() - 20);
                    }
                }
            } else {
                let reason = match disc.label() {
                    "auth_rejected" => "the endpoint rejected the API key".into(),
                    "auth_required" => "the endpoint requires an API key".into(),
                    l => l.replace('_', " "),
                };
                eprintln!(
                    "Could not list models: {reason}{}.",
                    disc.error_message()
                        .map(|m| format!(" ({m})"))
                        .unwrap_or_default()
                );
                ensure!(
                    confirm("Save the provider anyway?")?,
                    "provider not saved: {reason}"
                );
            }
            persist_provider_upsert(
                &active_config_path(),
                &id,
                protocol,
                &base_url,
                key_op,
                proxy,
                Some(&disc),
                &kinds,
            )
            .await?;
            let endpoint = if base_url.is_empty() {
                String::new()
            } else {
                format!(", {base_url}")
            };
            println!(
                "Saved provider `{id}` ({protocol}{endpoint}) to {}",
                config::active_models_path()?.display()
            );
            if api_key.is_some()
                && let Some(p) = auth::auth_file_path()
            {
                println!("Saved its key to {}", p.display());
            }
            if let Some(first) = ids.first() {
                println!(
                    "Use a model with `hya -m {id}/{first}`, or set it default via `hya model default {id}/{first}`"
                );
            }
            sync_running_backend(&db, &id, true).await;
        }
        ProviderCommand::List { refresh, json } => {
            let decls = config::provider_declarations()?;
            let orphans: Vec<_> = auth::list_tokens()?
                .into_iter()
                .filter(|id| !decls.iter().any(|p| &p.id == id))
                .collect();
            if !json && decls.is_empty() && orphans.is_empty() {
                println!("No providers configured. Add one with `hya provider add`.");
                return Ok(());
            }
            let mut counts: BTreeMap<String, usize> = BTreeMap::new();
            if !decls.is_empty() {
                let cat = load_catalog(&db, None, refresh, false, flags).await?;
                for m in cat.models() {
                    *counts.entry(m.provider_id.clone()).or_default() += 1;
                }
            }
            if json {
                let mut rows = Vec::with_capacity(decls.len());
                for p in &decls {
                    rows.push(jobj! { "id": p.id, "protocol": p.kind, "base_url": p.base_url, "auth": provider_auth_label(&p.id, p.inline_api_key, true)?, "models": counts.get(&p.id).copied().unwrap_or(0) });
                }
                return print_json(&jobj! { "providers": rows, "orphan_credentials": orphans });
            }
            for p in &decls {
                let n = counts.get(&p.id).copied().unwrap_or(0);
                println!(
                    "{}  {}  {}  {}  ({n} model{})",
                    p.id,
                    p.kind,
                    p.base_url,
                    provider_auth_label(&p.id, p.inline_api_key, false)?,
                    if n == 1 { "" } else { "s" }
                );
            }
            if !decls.is_empty() {
                println!("Run `hya model list [<provider>]` to inspect individual models.");
            }
            if !orphans.is_empty() {
                if !decls.is_empty() {
                    println!();
                }
                println!(
                    "Saved credentials without a provider in models.toml (`hya auth logout <id> --forget` deletes one):"
                );
                orphans.iter().for_each(|id| println!("  {id}"));
            }
        }
        ProviderCommand::Remove { id, yes } => {
            let p = config::provider_declarations()?
                .into_iter()
                .find(|p| p.id == id)
                .with_context(|| {
                    format!("provider `{id}` is not configured (see `hya provider list`)")
                })?;
            ensure!(
                yes || confirm(&format!(
                    "Remove provider `{id}` ({}, {}) with its saved key and cached models?",
                    p.kind, p.base_url
                ))?,
                "provider `{id}` left unchanged"
            );
            config::remove_provider_entry(&active_config_path(), &id)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            println!("Removed provider `{id}`");
            for path in config::provider_model_references(&id)? {
                println!("warning: `{path}` in config.toml still names a model of `{id}`");
            }
            sync_running_backend(&db, &id, false).await;
        }
    }
    Ok(())
}

pub(super) async fn sync_running_backend(db: &str, id: &str, rebuild: bool) {
    let Some(f) = crate::discovery::running(db).await else {
        return;
    };
    let url = f.url.trim_end_matches('/');
    let (m, path, body) = if rebuild {
        (
            reqwest::Method::POST,
            format!("/v2/providers/{id}/refresh"),
            Some(json!({})),
        )
    } else {
        (reqwest::Method::DELETE, format!("/v2/auth/{id}"), None)
    };
    match crate::relay::call(url, m, &path, body).await {
        Ok(_) => println!("Updated the running backend at {url}"),
        Err(e) => eprintln!(
            "warning: could not update the running backend at {url} ({e}); `hya server restart` applies the change"
        ),
    }
}

async fn refresh_through_backend(db: &str, only: Option<&str>) -> Result<Option<BTreeSet<String>>> {
    let Some(f) = crate::discovery::running(db).await else {
        return Ok(None);
    };
    let (url, client, mut done) = (
        f.url.trim_end_matches('/'),
        reqwest::Client::builder().no_proxy().build()?,
        BTreeSet::new(),
    );
    for p in config::provider_declarations()? {
        if only.is_some_and(|o| o != p.id) {
            continue;
        }
        let resp = client
            .post(format!("{url}/v2/providers/{}/refresh", p.id))
            .json(&json!({}))
            .timeout(std::time::Duration::from_secs(120))
            .send()
            .await?;
        let st = resp.status();
        let body: Value = resp.json().await?;
        ensure!(
            st.is_success(),
            "the backend at {url} answered {st} refreshing `{}`: {body}",
            p.id
        );
        if let Some(err) = body["discovery"]["errorMessage"]
            .as_str()
            .filter(|e| !e.is_empty())
        {
            eprintln!(
                "hya: {}: model list {}: {err}",
                p.id,
                body["discovery"]["result"].as_str().unwrap_or("failed")
            );
        }
        done.insert(p.id);
    }
    Ok((!done.is_empty()).then_some(done))
}
