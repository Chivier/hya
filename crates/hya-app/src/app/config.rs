//! TOML configuration, layers, profiles, permissions, edits, and provider resolution.

mod document;
mod effective;
mod launch;
mod layers;
mod model_file;
mod profiles;
mod toml_input;
pub(in crate::app) use toml_input::parse_toml_err;
pub(crate) use toml_input::{format_toml_error, resolve_embedded_secrets, resolve_secret};
mod permission_edits;
mod permission_policy;
pub mod permissions_file;
#[cfg(test)]
pub(super) use provider::provider_checks;
mod provider;
mod redaction;
pub mod state;
pub mod user_settings;

pub use super::auth::validate_base_url;
pub use redaction::redact_config_json;

pub use document::*;
pub use effective::load_effective_config;
pub use launch::*;
pub use layers::locations::active_models_path;
pub(crate) use layers::locations::models_path;
pub use layers::settings::*;
pub use layers::*;
pub use model_file::*;
pub use permissions_file::*;
pub use profiles::*;
pub use provider::startup::{ResolvedConfig, resolve};
pub use provider::{
    DiscoverMode, DiscoveryResult, ProviderRebuild, SavedProviderKey,
    is_local as is_local_provider, preset as provider_preset, probe_provider, rebuild_providers,
    refresh_pending_catalogs, store_discovery, unknown_kind,
};
pub use provider::{ParsedConfig, PendingCatalogDiscovery, parse, validate_models_file};
pub(crate) use provider::{
    discover_raw, merged_provider_accounts, parse_at, rebuild_providers_at, require_endpoint,
    resolve_probe_target, unavailable_bundles as unavailable_provider_bundles, update_pending,
    validated_proxy,
};
pub use schema::validate_tui_file;
pub use toml_input::read_opt;
use toml_input::read_table;

macro_rules! getters {
    ($ty:ty { $($vis:vis $name:ident -> $ret:ty : |$s:ident| $body:expr;)* }) => {
        impl $ty { $(#[must_use] $vis fn $name(&self) -> $ret { let $s = self; $body })* }
    };
}
pub(crate) use getters;

macro_rules! toml_structs {
    ($($vis:vis struct $name:ident { $($fvis:vis $f:ident : $ty:ty),* $(,)? })*) => {
        $(#[derive(Debug, Default, Deserialize)] #[serde(default, deny_unknown_fields)]
        $vis struct $name { $($fvis $f: $ty),* })*
    };
}
pub(super) use toml_structs;

macro_rules! str_enum {
    ($vis:vis enum $name:ident { $($var:ident => $lit:literal),* $(,)? }) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq)] $vis enum $name { $($var),* }
        impl $name { $vis const fn as_str(self) -> &'static str { match self { $(Self::$var => $lit),* } } }
    };
}
pub(crate) use str_enum;

pub mod schema {
    #[must_use]
    pub fn published_schema(kind: &str) -> Option<&'static str> {
        Some(match kind {
            "config" => include_str!("../../../../public/schema/v3/config.json"),
            "models" => include_str!("../../../../public/schema/v3/models.json"),
            "profile" => include_str!("../../../../public/schema/v3/profile.json"),
            "tui" => include_str!("../../../../public/schema/v3/tui.json"),
            "permissions" => include_str!("../../../../public/schema/v3/permissions.json"),
            _ => return None,
        })
    }

    pub fn validate_tui_file(path: &std::path::Path) -> anyhow::Result<()> {
        if let Some(raw) = super::read_opt(path)? {
            let f: toml::Table = super::parse_toml_err(&raw, &path.display().to_string())?;
            anyhow::ensure!(
                f.get("version").is_none_or(|v| v.as_integer() == Some(2)),
                "{} requires version = 2",
                path.display()
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::provider_registry::ProviderKinds;

    #[test]
    fn login_names_respect_protocols_disabled_entries_and_saved_keys() -> anyhow::Result<()> {
        let Some(home) = crate::app::test_env::isolated_home(
            login_names_respect_protocols_disabled_entries_and_saved_keys,
        )?
        else {
            return Ok(());
        };
        let dir = home.join("config");
        std::fs::create_dir_all(&dir)?;
        std::fs::write(
            dir.join("models.toml"),
            r#"schema_version = 1
[providers.org-demo]
kind = "other"
base_url = "https://other.invalid"
[providers.org-demo-2]
kind = "openai"
enabled = false
[providers.org-demo-4]
kind = "openai-compatible"
base_url = "https://example.invalid"
"#,
        )?;
        crate::app::auth::save_token("org-demo-3", "reserved")?;
        let kinds = ProviderKinds::core();
        let name = crate::app::provider_registry::suggested_oauth_id("org.demo-plan");
        assert_eq!(name, "org-demo");
        assert_eq!(
            available_provider_id(&kinds, name.clone(), Some("openai"))?,
            "org-demo-4"
        );
        assert_eq!(available_provider_id(&kinds, name, None)?, "org-demo-5");
        Ok(())
    }

    #[test]
    fn companion_files_keep_their_declaring_layer() -> anyhow::Result<()> {
        let Some(dir) = crate::app::test_env::private_home::run(
            companion_files_keep_their_declaring_layer,
            |_, _| Ok(()),
        )?
        else {
            return Ok(());
        };
        let cfg = dir.join("config.toml");
        let profiles = dir.join("profiles");
        std::fs::create_dir_all(&profiles)?;
        assert_eq!(models_path(&cfg)?, dir.join("models.toml"));
        assert_eq!(path_for_config(&cfg)?, dir.join("permissions.toml"));

        std::fs::write(
            &cfg,
            "schema_version = 3\nprofile = 'work'\npermissions_file = 'base.policy'\n",
        )?;
        let profile = profiles.join("work.toml");
        std::fs::write(&profile, "models_file = 'local.models'\n")?;
        let report = load_existing_layers(&cfg, &[])?;
        assert_eq!(models_path(&cfg)?, profiles.join("local.models"));
        assert_eq!(models_path(&cfg)?, models_path_from_report(&cfg, &report));
        assert_eq!(path_for_config(&cfg)?, dir.join("base.policy"));
        assert_eq!(
            path_for_config(&cfg)?,
            permissions_path_from_report(&cfg, &report)
        );

        std::fs::write(profile, "permissions_file = 'local.policy'\n")?;
        assert_eq!(path_for_config(&cfg)?, profiles.join("local.policy"));
        assert_eq!(models_path(&cfg)?, dir.join("models.toml"));
        Ok(())
    }

    #[test]
    fn companion_file_overrides_preserve_preflight_behavior() -> anyhow::Result<()> {
        let Some(dir) = crate::app::test_env::private_home::run(
            companion_file_overrides_preserve_preflight_behavior,
            |cmd, home| {
                cmd.env("HYA_PERMISSIONS_CONFIG", home.join("alt.policy"))
                    .env("HYA_MODELS_CONFIG", home.join("alt.models"));
                Ok(())
            },
        )?
        else {
            return Ok(());
        };
        let cfg = dir.join("config.toml");
        assert_eq!(models_path(&cfg)?, dir.join("alt.models"));
        std::fs::write(&cfg, "invalid config")?;
        assert_eq!(path_for_config(&cfg)?, dir.join("alt.policy"));
        assert!(models_path(&cfg).is_err());
        Ok(())
    }

    #[test]
    fn shared_project_profile_blocks_bypass_preset_and_ignores_project_permissions_file()
    -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let (cfg, profs, proj) = (
            dir.path().join("config.toml"),
            dir.path().join("profiles"),
            dir.path().join("project"),
        );
        std::fs::create_dir_all(&profs)?;
        std::fs::create_dir_all(proj.join(".hya"))?;
        std::fs::write(&cfg, "schema_version = 3\n")?;
        std::fs::write(
            dir.path().join("permissions.toml"),
            "schema_version = 1\n[presets.auto]\ndefault_mode = 'bypass'\n[presets.safe]\ndefault_mode = 'plan'\n",
        )?;
        std::fs::write(profs.join("auto.toml"), "permission_preset = 'auto'\n")?;
        std::fs::write(profs.join("safe.toml"), "permission_preset = 'safe'\n")?;
        std::fs::write(proj.join(".hya/config.toml"), "profile = 'auto'\n")?;
        assert!(load_effective_config(&cfg, std::slice::from_ref(&proj)).is_err());
        std::fs::write(proj.join(".hya/config.toml"), "profile = 'safe'\n")?;
        assert_eq!(
            load_effective_config(&cfg, &[proj])?
                .settings
                .active_profile(),
            "safe"
        );
        Ok(())
    }
}
