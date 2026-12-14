//! Guided setup for `hya auth login` without a provider argument.

use std::io::{self, IsTerminal as _, Write as _};

use anyhow::{Context as _, Result, bail};

use super::{ask, suggested_id, sync_running_backend};
use crate::app::config;
use crate::app::provider_control::{SavedProviderKey, persist_provider_upsert};
use crate::app::provider_kinds::{ProviderKinds, suggested_provider_id};
use crate::provider::OAuthKind;

fn answer(prompt: &str) -> Result<String> {
    ask(prompt, false)?.context("login cancelled")
}

fn choose<T: Copy>(title: &str, choices: &[(&str, &str, T)]) -> Result<T> {
    eprintln!("{title}:");
    for (i, (name, detail, _)) in choices.iter().enumerate() {
        eprintln!("  {}) {name}  {detail}", i + 1);
    }
    loop {
        let input = answer("Choose a number or name: ")?;
        let choice = input
            .parse::<usize>()
            .ok()
            .and_then(|n| n.checked_sub(1))
            .and_then(|i| choices.get(i))
            .or_else(|| {
                choices
                    .iter()
                    .find(|(name, ..)| name.eq_ignore_ascii_case(&input))
            });
        if let Some((_, _, value)) = choice {
            return Ok(*value);
        }
        eprintln!("Choose 1–{} or enter a listed name.", choices.len());
    }
}

#[derive(Clone, Copy)]
pub(super) enum LoginMethod<'a> {
    OAuth(&'a OAuthKind),
    External(&'a str),
    ApiKey { fixed_kind: Option<&'a str> },
}

pub(super) fn choose_provider(kinds: &ProviderKinds) -> Result<LoginMethod<'_>> {
    let mut choices: Vec<_> = kinds
        .oauth_types()
        .filter_map(|name| {
            let oauth = kinds.oauth_kind(name)?;
            Some((
                name,
                "Sign in with OAuth in your browser",
                LoginMethod::OAuth(oauth),
            ))
        })
        .collect();
    for provider in kinds.endpointless_providers() {
        let kind = provider.kind();
        if provider.supports_subscription_auth() {
            choices.push((kind, "Use your CLI sign-in", LoginMethod::External(kind)));
        } else {
            choices.push((
                kind,
                "Use the bundle's endpoint with an optional API key",
                LoginMethod::ApiKey {
                    fixed_kind: Some(kind),
                },
            ));
        }
    }
    choices.push((
        "Custom API",
        "Use a base URL and API key",
        LoginMethod::ApiKey { fixed_kind: None },
    ));
    choose("Provider", &choices)
}

/// The bundle owns authentication. Check it through model discovery without
/// creating a Hya credential or changing an existing provider's settings.
pub(super) async fn external(kinds: &ProviderKinds, db: &str, kind: &str) -> Result<()> {
    let suggested = suggested_provider_id(kind);
    let existing = config::provider_declarations()?
        .into_iter()
        .filter(|p| {
            kinds
                .process_provider(&p.kind)
                .is_some_and(|p| p.kind() == kind)
        })
        .min_by_key(|p| p.id != suggested);
    let (id, route, url) = match &existing {
        // The provider can use a configured alias to choose a different route.
        Some(p) => (p.id.clone(), p.kind.as_str(), p.base_url.as_str()),
        None => (
            config::available_provider_id(kinds, suggested, None)?,
            kind,
            "",
        ),
    };
    let cfg = config::active_config_path();
    let proxy = config::configured_proxy(&cfg, &id)?;
    let discovery = loop {
        eprintln!("Checking models through `{kind}`…");
        // Probe without a saved API key. A key or a public model list
        // must not be taken as proof of the provider's own sign-in.
        let result = config::probe_provider(
            &id,
            route,
            url,
            SavedProviderKey::Remove,
            proxy.as_deref(),
            kinds,
        )
        .await?;
        if result.ok() && result.credentialed() {
            break result;
        }
        let reason = if result.ok() {
            "not signed in"
        } else {
            result.label()
        };
        let mut hint = format!(
            "Could not verify sign-in for `{kind}` ({reason}). Check that the provider CLI is installed and sign in from another terminal."
        );
        if crate::provider::valid_provider_id(kind) && !kind.starts_with('-') {
            hint.push_str(&format!(" A common command is `{kind} login`."));
        }
        if !io::stdin().is_terminal() {
            bail!("{hint}");
        }
        eprintln!("{hint}");
        loop {
            let reply = answer("Press Enter to retry or type q to cancel: ")?;
            if reply.is_empty() {
                break;
            }
            if reply.eq_ignore_ascii_case("q") {
                bail!("login cancelled");
            }
        }
    };
    if existing.is_some() {
        config::store_discovery(&id, &discovery).await;
    } else {
        persist_provider_upsert(
            &cfg,
            &id,
            kind,
            url,
            SavedProviderKey::Keep,
            None,
            Some(&discovery),
            kinds,
        )
        .await?;
    }
    println!(
        "Connected `{id}` through the provider CLI. Available models: {}.",
        discovery.model_count()
    );
    sync_running_backend(db, &id, true).await;
    Ok(())
}

fn custom_endpoint(kinds: &ProviderKinds) -> Result<(&str, String)> {
    let protocols: Vec<_> = kinds
        .labels()
        .filter_map(|label| {
            let protocol = kinds.protocol(label)?;
            (protocol.kind() == label && !kinds.endpoint_optional(label))
                .then(|| (label, protocol.description(), label))
        })
        .collect();
    let protocol = choose("Protocol", &protocols)?;
    let url = loop {
        let url = answer("Base URL (e.g. https://api.example.com/v1): ")?;
        match config::validate_base_url(&url) {
            Ok(()) => break url.trim_end_matches('/').to_owned(),
            Err(e) => eprintln!("{e}"),
        }
    };
    Ok((protocol, url))
}

pub(super) async fn api_key(
    kinds: &ProviderKinds,
    db: &str,
    fixed_kind: Option<&str>,
) -> Result<()> {
    let (protocol, url, suggested, prompt) = match fixed_kind {
        Some(kind) => (
            kind,
            String::new(),
            suggested_provider_id(kind),
            "API key (masked, leave empty for none): ",
        ),
        None => {
            let (protocol, url) = custom_endpoint(kinds)?;
            let suggested = suggested_id(&url);
            (protocol, url, suggested, "API key (masked): ")
        }
    };
    let key = loop {
        let key = masked_key(prompt)?;
        if !key.is_empty() || fixed_kind.is_some() {
            break key;
        }
        eprintln!("API key must not be empty.");
    };
    let id = config::available_provider_id(kinds, suggested, None)?;
    let (credential, detail) = if key.is_empty() {
        (SavedProviderKey::Keep, "")
    } else {
        (SavedProviderKey::Set(&key), " and its API key")
    };
    persist_provider_upsert(
        &config::active_config_path(),
        &id,
        protocol,
        &url,
        credential,
        None,
        None,
        kinds,
    )
    .await?;
    println!("Saved provider `{id}` ({protocol}){detail}.");
    sync_running_backend(db, &id, true).await;
    println!("Run `hya model list --refresh` to discover models.");
    Ok(())
}

fn masked_key(prompt: &str) -> Result<String> {
    if !io::stdin().is_terminal() {
        return answer(prompt);
    }
    #[cfg(not(unix))]
    bail!("masked terminal input is unavailable");
    #[cfg(unix)]
    {
        let mut input = io::stdin().lock();
        let _guard = super::hidden_terminal::EchoOff::new(true).context("disable terminal echo")?;
        let mut output = io::stderr().lock();
        write!(output, "{prompt}")?;
        output.flush()?;
        let result = read_masked(&mut input, &mut output);
        writeln!(output)?;
        result
    }
}

#[cfg(unix)]
fn read_masked(input: impl io::BufRead, output: &mut impl io::Write) -> Result<String> {
    let mut bytes = Vec::new();
    for byte in input.bytes() {
        match byte? {
            b'\n' | b'\r' => {
                let key = std::str::from_utf8(&bytes).context("invalid API key encoding")?;
                return Ok(key.trim().to_owned());
            }
            3 | 4 | 27 => bail!("login cancelled"),
            erase @ (8 | 127 | 21) => {
                // Backspace, Delete, or Ctrl-U (clear line).
                while let Some(b) = bytes.pop() {
                    if b & 0xc0 != 0x80 {
                        output.write_all(b"\x08 \x08")?;
                        if erase != 21 {
                            break;
                        }
                    }
                }
            }
            b if b.is_ascii_control() => continue,
            b => {
                bytes.push(b);
                if b & 0xc0 != 0x80 {
                    output.write_all(b"*")?;
                }
            }
        }
        output.flush()?;
    }
    bail!("login cancelled")
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn mask_tracks_characters_and_line_edits_without_printing_secrets() -> Result<()> {
        let mut out = Vec::new();
        let key = read_masked("éx\x15sk-A\x7fB\n".as_bytes(), &mut out)?;
        assert_eq!(key, "sk-B");
        assert_eq!(out, b"**\x08 \x08\x08 \x08****\x08 \x08*");
        for input in ["abc", "abc\x04", "abc\x03"] {
            let mut out = Vec::new();
            assert!(read_masked(input.as_bytes(), &mut out).is_err());
            assert_eq!(out, b"***");
        }
        Ok(())
    }
}
