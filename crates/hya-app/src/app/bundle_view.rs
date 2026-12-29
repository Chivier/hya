//! Bundle data presented to hosts from one pinned catalog binding.
use crate::core_kernel::CoreError;
use crate::engine::{BundleRefresh, CatalogScope, TurnBinding};
use hya_api::v2 as pb;
use std::collections::{BTreeMap, BTreeSet};

/// Published state of the currently bound bundles, including builtin provenance.
pub fn active(binding: &TurnBinding) -> Vec<pb::BundleSummary> {
    let catalog = binding.bundle_catalog();
    let proj = binding.project_bundle_dirs();
    catalog
        .bundles()
        .iter()
        .map(|b| {
            let id = b.identity();
            pb::BundleSummary {
                id: id.id.clone(),
                version: id.version.clone(),
                scope: if proj.contains_key(&id.id) {
                    "project".into()
                } else if catalog.is_official(&id.id) {
                    "builtin".into()
                } else {
                    "user".into()
                },
                state: "active".into(),
                enabled: true,
                prepared_digest: b.digest().to_string(),
                ..Default::default()
            }
        })
        .collect()
}

/// Add the bundles that did not load. One whose earlier generation still runs stays `active`.
pub fn add_failed(bundles: &mut Vec<pb::BundleSummary>, errors: BTreeMap<String, String>) {
    for (id, error) in errors {
        if !bundles.iter().any(|b| b.id == id) {
            bundles.push(pb::BundleSummary {
                id,
                state: "failed".into(),
                enabled: true,
                error,
                ..Default::default()
            });
        }
    }
}

/// Summarize the refresh and its per-bundle diagnostics. The refresh API
/// groups all non-project bundles under the user scope.
pub fn refresh(r: &BundleRefresh, dir: &str, session_idle_secs: u64) -> pb::RefreshBundlesResponse {
    let (b, proj) = (&r.binding, r.binding.project_bundle_dirs());
    let bundles = b
        .bundle_catalog()
        .bundles()
        .iter()
        .map(|bnd| {
            let id = bnd.identity();
            pb::RefreshedBundle {
                id: id.id.clone(),
                version: id.version.clone(),
                prepared_digest: bnd.digest().to_string(),
                scope: if proj.contains_key(&id.id) {
                    "project"
                } else {
                    "user"
                }
                .into(),
            }
        })
        .collect();
    let errors = r
        .errors
        .iter()
        .flat_map(|e| match e {
            CoreError::BundleRefresh(es) => es
                .iter()
                .map(|(id, m)| pb::BundleRefreshError {
                    bundle_id: id.clone(),
                    message: m.clone(),
                })
                .collect(),
            CoreError::BundleRuntime { bundle_id, source } => {
                vec![pb::BundleRefreshError {
                    bundle_id: bundle_id.clone(),
                    message: source.to_string(),
                }]
            }
            other => vec![pb::BundleRefreshError {
                bundle_id: if dir.is_empty() { "global" } else { dir }.into(),
                message: other.to_string(),
            }],
        })
        .collect();
    let scope = match b.scope() {
        CatalogScope::Global => "global",
        CatalogScope::Directory(_) => "directory",
        CatalogScope::Project { .. } => "project",
    };
    pb::RefreshBundlesResponse {
        scope: scope.into(),
        generation: b.generation().get(),
        session_idle_secs: Some(session_idle_secs),
        bundles,
        errors,
    }
}

/// Serve only source files the caller does not already have.
pub fn tui_extensions(
    b: &TurnBinding,
    known: &BTreeSet<String>,
) -> Vec<pb::TuiExtensionDescriptor> {
    b.bundle_catalog()
        .bundles()
        .iter()
        .filter_map(|bundle| {
            let official = b.bundle_catalog().is_official(&bundle.identity().id);
            tui_descriptor(bundle, official, known)
        })
        .collect()
}

fn tui_descriptor(
    bnd: &hya_domain::domain::bundle::Bundle,
    first_party: bool,
    known: &BTreeSet<String>,
) -> Option<pb::TuiExtensionDescriptor> {
    let (tui, id, digest) = (bnd.tui()?, bnd.identity(), bnd.digest().to_string());
    let cached = known.contains(&digest);
    let files = if cached { Vec::new() } else { tui_files(bnd) };
    Some(pb::TuiExtensionDescriptor {
        bundle_id: id.id.clone(),
        bundle_version: id.version.clone(),
        prepared_digest: digest,
        api_version: tui.api_version,
        entry: tui.entry.clone(),
        sdk: tui.sdk.clone(),
        permissions: tui.permissions.clone(),
        files,
        first_party,
        cached,
    })
}

fn tui_files(b: &hya_domain::domain::bundle::Bundle) -> Vec<pb::TuiExtensionFile> {
    // The TUI gets UTF-8 sources only. The catalog strips the native library's
    // payload, so that binary is found by its `library` stable id, not `binary_base64`.
    let lib = format!("bundle:{}/library/", b.identity().id);
    let mut files: Vec<_> = b
        .extensions()
        .iter()
        .filter(|r| r.binary_base64.is_none() && !r.stable_id.starts_with(&lib))
        .map(|r| pb::TuiExtensionFile {
            path: r.source_path.clone(),
            sha256: r.digest.clone(),
            content: r.content.clone(),
        })
        .collect();
    files.sort_unstable_by(|a, b| a.path.cmp(&b.path));
    files
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use hya_bundle_package::bundle::{
        BundleSource, SourceFile, prepare::prepare_package, without_native_library_payload,
    };

    #[test]
    fn tui_files_skip_a_native_library_whose_payload_was_stripped() {
        let p = prepare_package(BundleSource::new(
            "native-tui",
            vec![
                SourceFile::new(
                    "bundle.yaml",
                    "kind: Bundle\nschema_version: 2\nidentity: { id: test/native-tui, version: 1.0.0, publisher: test }\nruntime: { kind: native, abi_version: 3, library: native/libdemo.so }\nassets:\n  - { id: tui-main, path: tui/main.ts }\ntui: { api_version: 2, entry: tui/main.ts, sdk: \"2.1.0\", permissions: [tui.render] }\n",
                ),
                SourceFile::new("tui/main.ts", "export default {}\n"),
                SourceFile::new("native/libdemo.so", b"\x7fELFdemo".as_slice()),
            ],
        ))
        .unwrap();
        let bundle = without_native_library_payload(&p.bundles()[0]);
        let fresh = super::tui_descriptor(&bundle, true, &Default::default()).unwrap();
        assert!(fresh.first_party && !fresh.cached);
        let known = [fresh.prepared_digest].into();
        let hit = super::tui_descriptor(&bundle, false, &known).unwrap();
        assert!(hit.cached && hit.files.is_empty() && !hit.first_party);
        assert_eq!(hit.entry, fresh.entry);
        let files = fresh.files;
        assert!(
            files.iter().all(|f| f.path != "native/libdemo.so"),
            "{files:?}"
        );
        assert!(
            files
                .iter()
                .any(|f| f.path == "tui/main.ts" && !f.content.is_empty())
        );
    }
}
