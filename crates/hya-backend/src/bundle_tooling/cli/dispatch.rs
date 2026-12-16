//! Dispatch bundle commands after parsing. The individual operations do not
//! depend on the top-level command match.
use std::path::Path;

use super::{
    BundleCommand, BundleSource, FindBackend, ReadScope, WriteScope, bundle_admin, check,
    check_tool_arrays, install, pack, refresh_daemon, retirement, run_protocol_smoke, set_enabled,
    verify_conformance, verify_strict, write_public_package,
};
use crate::app::bundle_registry::NamespaceInstallPolicy;
use crate::bundle::prepare::prepare_package;
use crate::bundle_tooling::admin::install_policy;
use anyhow::bail;

#[cfg(test)]
pub(crate) async fn run(cmd: BundleCommand, db: String, fb: &FindBackend) -> anyhow::Result<()> {
    run_inner(cmd, db, fb, None, false).await
}
pub(crate) async fn run_with_selection(
    cmd: BundleCommand,
    db: String,
    fb: &FindBackend,
    sel: &crate::bundle::BuiltinBundleSelection,
    pure: bool,
) -> anyhow::Result<()> {
    crate::app::bundle_registry::show_notices_here();
    run_inner(cmd, db, fb, Some(sel), pure).await
}
async fn run_inner(
    cmd: BundleCommand,
    db: String,
    fb: &FindBackend,
    sel: Option<&crate::bundle::BuiltinBundleSelection>,
    pure: bool,
) -> anyhow::Result<()> {
    use crate::bundle_tooling::registry as reg;
    match cmd {
        BundleCommand::Install {
            packages,
            no_deps,
            claude,
            profile,
            registry,
            sigstore,
            require_official,
            from_source,
            auto_toolchain,
            overwrite,
            scope,
            yes,
            profile_setup,
        } => {
            install::install_targets(
                packages,
                install::TargetOpts {
                    claude,
                    profile,
                    registry,
                    sigstore,
                    from_source,
                    auto_toolchain,
                    no_deps,
                    roots: Vec::new(),
                },
                &install::RegOpts {
                    policy: install_policy(overwrite),
                    scope,
                    require_official,
                    yes,
                    profile_setup: Some(profile_setup),
                    cli_activation: Some((&db, fb)),
                },
            )
            .await
        }
        BundleCommand::Registry(c) => install::reg_manage(c).await,
        BundleCommand::Upgrade {
            name,
            registry,
            yes,
            retired_only,
            ..
        } => {
            let retired = retirement::check(name.as_deref(), registry.as_deref(), &db, fb).await;
            if retired_only || name.as_ref().is_some_and(|id| retired.contains(id)) {
                return Ok(());
            }
            install::reg_upgrade(
                name.as_deref(),
                registry.as_deref(),
                &retired,
                &install::RegOpts {
                    policy: NamespaceInstallPolicy::UpgradeNativeAbi,
                    scope: WriteScope::User,
                    require_official: false,
                    yes,
                    profile_setup: None,
                    cli_activation: Some((&db, fb)),
                },
            )
            .await
        }
        BundleCommand::Mirror {
            profile,
            target,
            out,
            registry,
        } => {
            let mut st = reg::ArtifactTarget::current()?;
            st.target = target;
            reg::mirror_profile(
                &reg::RegistryConfig::load()?.clients(registry.as_deref())?,
                &profile,
                &st,
                &out,
            )
            .await
        }
        BundleCommand::Enable { name } => set_enabled(&name, true, &db, fb).await,
        BundleCommand::Disable { name } => set_enabled(&name, false, &db, fb).await,
        BundleCommand::Refresh => refresh_daemon(&db, None, fb).await,
        BundleCommand::List { scope, json } => install::list(scope, sel, pure, json).await,
        BundleCommand::Search {
            query,
            remote,
            installed,
            registry,
            scope,
            json,
        } => {
            if remote || registry.is_some() {
                install::reg_search(&query, registry.as_deref(), installed, scope, json).await
            } else {
                install::search(&query, scope, sel, installed, pure, json).await
            }
        }
        BundleCommand::Remove { name, scope, yes } => {
            install::remove(&name, scope, yes, &db, fb).await
        }
        BundleCommand::Pack { source, output } => pack(&source, &output),
        BundleCommand::Verify {
            package,
            conformance,
            conformance_worker,
            overwrite,
            strict,
            protocol_smoke,
            scope,
            json,
        } => {
            if conformance {
                return tokio::task::spawn_blocking(move || {
                    verify_conformance(&package, conformance_worker)
                })
                .await?;
            }
            verify(
                &package,
                install_policy(overwrite),
                scope,
                strict,
                protocol_smoke,
                json,
            )
            .await
        }
        BundleCommand::Info {
            target,
            registry,
            scope,
            json,
        } => {
            if registry.is_some() {
                return install::reg_info(&target, registry.as_deref()).await;
            }
            if target.ends_with(".hyabundle") && Path::new(&target).is_file() {
                return install::info_file(Path::new(&target), json);
            }
            match install::info(&target, scope, sel, json).await {
                Err(e)
                    if scope == ReadScope::All
                        && reg::qualified_id(&target).is_ok()
                        && matches!(
                            e.downcast_ref(),
                            Some(
                                crate::app::bundle_registry::BundleRegistryError::BundleNotFound { .. }
                            )
                        ) =>
                {
                    install::reg_info(&target, None).await
                }
                other => other,
            }
        }
        BundleCommand::Schema {
            target,
            scope,
            json,
        } => install::schema(&target, scope, json).await,
    }
}

async fn verify(
    pkg: &Path,
    policy: NamespaceInstallPolicy,
    scope: WriteScope,
    strict: bool,
    smoke: bool,
    json: bool,
) -> anyhow::Result<()> {
    let (fmt, src_dig, prep_dig, public, smoke_st) = if pkg.is_dir() {
        let src = BundleSource::read_directory(pkg)?;
        let prep = prepare_package(src.clone())?;
        let [b] = prep.bundles() else {
            bail!("bundle source must contain one bundle");
        };
        let arch = write_public_package(&src)?;
        if crate::tool_loader::is_v3_bundle(b) {
            crate::tool_loader::load_bundle_v3(b)?;
        }
        install::report_self_check(bundle_admin::run_check(pkg, b).await?);
        check_tool_arrays(b, strict)?;
        if strict {
            check(
                arch == write_public_package(&src)?,
                "strict check failed: non-deterministic pack",
            )?;
            verify_strict(b, Some(pkg), &[])?;
        }
        let sm = if smoke {
            Some(run_protocol_smoke(&prep, b, Some(pkg), None).await?)
        } else {
            None
        };
        (
            "source",
            None,
            prep.digest().to_owned(),
            bundle_admin::stage_and_inspect(&arch)?,
            sm,
        )
    } else {
        let public = bundle_admin::inspect_installable(pkg)?;
        let [b] = public.prepared.bundles() else {
            bail!("package must contain one bundle");
        };
        if let Some(art) = b.runtime().and_then(|r| r.native_artifact.as_ref()) {
            check(
                art.target == crate::version::TARGET,
                format!(
                    "target mismatch: {} vs {}",
                    art.target,
                    crate::version::TARGET
                ),
            )?;
            crate::tool_loader::check_bundle_v3_compatibility(b)?;
        }
        install::report_self_check(bundle_admin::run_install_check(&public).await?);
        check_tool_arrays(b, strict)?;
        if strict {
            verify_strict(b, None, &public.files)?;
        }
        let sm = if smoke {
            Some(run_protocol_smoke(&public.prepared, b, None, Some(&public.files)).await?)
        } else {
            None
        };
        (
            "public-v1",
            Some(hex::encode(public.source_digest)),
            public.prepared.digest().to_owned(),
            public,
            sm,
        )
    };
    let (b, reg) = (
        &public.prepared.bundles()[0],
        if scope == WriteScope::User {
            bundle_admin::existing_registry().await?
        } else {
            None
        },
    );
    let (id, prev) = (
        b.identity(),
        install::preview_install(&public, policy, scope, reg.as_ref()).await?,
    );
    let act = install::action_label(&prev.action);
    if json {
        let mut obj = serde_json::json!({"name": id.id, "version": id.version, "format": fmt, "kind": b.kind().as_str(), "prepared_digest": prep_dig, "scope": scope.as_str(), "target": prev.target, "action": act, "removes": prev.displaced, "strict": strict.then_some("passed"), "protocol_smoke": smoke_st});
        if let Some(sd) = src_dig {
            obj["source_digest"] = sd.into();
        }
        crate::cli_io::print_json(&obj)?;
    } else {
        println!(
            "verified {} {}\nformat={fmt}\nkind={}",
            id.id,
            id.version,
            b.kind().as_str()
        );
        if let Some(sd) = src_dig {
            println!("source_digest={sd}");
        }
        println!(
            "prepared_digest={prep_dig}\nscope={}\ntarget={}\naction={act}",
            scope.as_str(),
            prev.target
        );
        for d in prev.displaced {
            println!("removes={d}");
        }
        if strict {
            println!("strict=passed");
        }
        if let Some(s) = smoke_st {
            println!("protocol_smoke={s}");
        }
    }
    Ok(())
}
