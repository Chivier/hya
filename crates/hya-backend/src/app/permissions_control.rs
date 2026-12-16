//! Live permissions management behind the v2 permission routes.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures::future::BoxFuture;

use super::control::{PermissionsControl, ProjectTrustView, StoredRuleView};
use crate::app::ProjectScopeRefresh;
use crate::app::config::{self, PermissionRuleScope, RuleBucket};
use crate::engine::{ScopeKey, SessionEngine};
use crate::tool::{Action, ProjectTrust, format_rule_for_grant};
use hya_api::v2::RulePermission;

pub(crate) struct PermissionsManager {
    engine: Arc<SessionEngine>,
    refresh: Arc<ProjectScopeRefresh>,
}

impl PermissionsManager {
    pub fn new(engine: Arc<SessionEngine>, refresh: Arc<ProjectScopeRefresh>) -> Self {
        Self { engine, refresh }
    }

    fn config(&self) -> &Path {
        self.refresh.installed().config_file()
    }

    async fn refresh_after_mutation(&self) -> Result<(), String> {
        self.engine.invalidate_catalog_inputs();
        self.refresh
            .refresh_permission_slots()
            .await
            .map(|_| ())
            .map_err(diag)
    }
}

fn diag(e: anyhow::Error) -> String {
    format!("{e:#}")
}

impl PermissionsControl for PermissionsManager {
    fn get_project_trust(&self, path: &Path) -> Result<ProjectTrustView, String> {
        let snap = self.refresh.permissions_snapshot().map_err(diag)?;
        let v = config::permissions_file::inspect_trust_snapshot(&snap, path).map_err(diag)?;
        Ok(ProjectTrustView {
            canonical_path: v.canonical_path,
            trust: v.trust,
            detected_artifacts: v.detected_artifacts,
        })
    }

    fn set_project_trust<'a>(
        &'a self,
        path: &'a Path,
        trust: ProjectTrust,
    ) -> BoxFuture<'a, Result<PathBuf, String>> {
        Box::pin(async move {
            let projects = self
                .engine
                .project_catalog()
                .list_projects()
                .await
                .map_err(|e| e.to_string())?;
            let canonical = config::permissions_file::canonical_path(path)
                .map_err(|e| format!("resolve {}: {e}", path.display()))?;
            config::set_project_trust(self.config(), &canonical, trust).map_err(diag)?;
            self.refresh_after_mutation().await?;
            let runtime = self.engine.runtime_registry();
            for key in runtime.scope_keys() {
                if let ScopeKey::Directory(dir) = &key
                    && config::permissions_file::canonical_path(dir)
                        .is_ok_and(|d| d.starts_with(&canonical))
                {
                    runtime.drop_scope(&key);
                }
            }
            for row in projects {
                if row.project.roots.iter().any(|r| {
                    config::permissions_file::canonical_path(Path::new(r))
                        .is_ok_and(|r| r.starts_with(&canonical) || canonical.starts_with(&r))
                }) {
                    self.engine.invalidate_catalog_scope(row.project.id);
                }
            }
            Ok(canonical)
        })
    }

    fn list_rules(&self) -> Result<Vec<StoredRuleView>, String> {
        Ok(config::list_permission_rules(self.config())
            .map_err(diag)?
            .into_iter()
            .map(|r| StoredRuleView {
                id: r.id,
                permission: match r.bucket {
                    RuleBucket::Allow => RulePermission::Allow,
                    RuleBucket::Ask => RulePermission::Ask,
                    RuleBucket::Deny => RulePermission::Deny,
                },
                project_path: match r.scope {
                    PermissionRuleScope::Global => None,
                    PermissionRuleScope::Project(p) => Some(p),
                },
                rule: r.rule,
            })
            .collect())
    }

    fn add_grant<'a>(
        &'a self,
        project_root: Option<&'a Path>,
        action: Action,
        pattern: &'a str,
    ) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            let subj = if action == Action::ExternalDirectory {
                pattern.strip_suffix("/*").unwrap_or(pattern)
            } else {
                pattern
            };
            let bad = (subj.is_empty() && action != Action::ExternalDirectory)
                || subj.contains('*')
                || subj.trim() != subj
                || (action == Action::Bash && subj.starts_with("re:"))
                || (action == Action::WebFetch && subj.starts_with("domain:"));
            if bad {
                return Err(
                    "this subject cannot be saved as an exact permission rule; choose Allow Once"
                        .into(),
                );
            }
            let rule = format_rule_for_grant(action, pattern);
            config::add_permission_rule(self.config(), project_root, RuleBucket::Allow, &rule)
                .map_err(diag)?;
            self.refresh_after_mutation().await
        })
    }

    fn add_remembered_grant<'a>(
        &'a self,
        project_root: Option<&'a Path>,
        action: Action,
        rule: &'a str,
        pattern: &'a str,
    ) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            config::add_remembered_rule(self.config(), project_root, action, rule, pattern)
                .map_err(diag)?;
            self.refresh_after_mutation().await
        })
    }

    fn delete_rule<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<bool, String>> {
        Box::pin(async move {
            let Some(row) = config::list_permission_rules(self.config())
                .map_err(diag)?
                .into_iter()
                .find(|r| r.id == id)
            else {
                return Ok(false);
            };
            let removed = row.remove(self.config()).map_err(diag)?;
            self.refresh_after_mutation().await?;
            Ok(removed)
        })
    }
}
