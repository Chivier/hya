//! Workflow discovery, source precedence, and immutable catalog views.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use hya_bus::bundle::{Bundle, PreparedResource};
use sha2::{Digest, Sha256};

use crate::compile::{CompiledWorkflow, WorkflowSource, compile};
use crate::error::{WorkflowControlError, WorkflowError, bounded_error};
use crate::model::{
    WorkflowAvailability, WorkflowIdentity, WorkflowInfo, WorkflowRevision, WorkflowSourceId,
    WorkflowStageInfo, WorkflowSummary,
};

/// Bundle identity reserved for the read-only first-party Workflow bundle.
pub const FIRST_PARTY_BUNDLE_ID: &str = "hya/workflow";

const BUNDLE_WORKFLOW_REVISION_DOMAIN: &[u8] = b"hya.workflow.bundle-revision/v1\0";

/// The project-tier Workflow directory under one root (a Project root, a
/// plain directory, or a Session workdir).
#[must_use]
pub fn workflow_project_dir(root: &Path) -> PathBuf {
    root.join(".hya/workflows")
}

/// The user-tier Workflow directory: `$HYA_CONFIG_HOME/workflows`, else
/// `$XDG_CONFIG_HOME/hya/workflows`, else `~/.config/hya/workflows`.
#[must_use]
pub fn workflow_user_dir() -> Option<PathBuf> {
    workflow_user_dir_from(
        std::env::var_os("HYA_CONFIG_HOME").as_deref(),
        std::env::var_os("XDG_CONFIG_HOME").as_deref(),
        std::env::home_dir(),
    )
}

pub(crate) fn workflow_user_dir_from(
    hya_config_home: Option<&std::ffi::OsStr>,
    xdg_config_home: Option<&std::ffi::OsStr>,
    home_dir: Option<PathBuf>,
) -> Option<PathBuf> {
    if let Some(dir) = hya_config_home.filter(|value| !value.is_empty()) {
        return Some(PathBuf::from(dir).join("workflows"));
    }
    if let Some(dir) = xdg_config_home.filter(|value| !value.is_empty()) {
        return Some(PathBuf::from(dir).join("hya/workflows"));
    }
    home_dir.map(|home| home.join(".config/hya/workflows"))
}

/// Return Workflow discovery roots in project-before-user precedence order.
#[must_use]
pub fn workflow_dirs_for_workdir(workdir: &Path) -> Vec<PathBuf> {
    let mut dirs = vec![workflow_project_dir(workdir)];
    dirs.extend(workflow_user_dir());
    dirs
}

/// List candidate `*.hya.md` Workflow files in one explicit directory.
#[must_use]
pub fn discover_workflow_files_in_root(root: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    let mut files = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.is_file() && is_workflow_source(path))
        .collect::<Vec<_>>();
    files.sort();
    files
}

/// Compile one Workflow document from disk.
///
/// # Errors
/// Returns [`WorkflowError::Source`] for an unreadable file and
/// [`WorkflowError::Compile`] for an invalid document.
pub fn load_workflow_file(path: &Path) -> Result<CompiledWorkflow, WorkflowError> {
    let content = std::fs::read_to_string(path).map_err(|error| WorkflowError::Source {
        source_name: path.display().to_string(),
        detail: error.to_string(),
    })?;
    let source_name = path.display().to_string();
    compile(WorkflowSource::new(&source_name, &content)).map_err(WorkflowError::Compile)
}

fn is_workflow_source(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.ends_with(".hya.md"))
}

/// Deduplicated discovery directories: optional `workdir` first, then each
/// registered Project root in declaration order.
fn scope_discovery_dirs(directory: Option<&Path>, project_roots: &[PathBuf]) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    if let Some(dir) = directory.filter(|d| !d.as_os_str().is_empty()) {
        let canonical = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
        if seen.insert(canonical) {
            out.push(dir.to_path_buf());
        }
    }
    for root in project_roots {
        if root.as_os_str().is_empty() {
            continue;
        }
        let canonical = std::fs::canonicalize(root).unwrap_or_else(|_| root.clone());
        if seen.insert(canonical) {
            out.push(root.clone());
        }
    }
    out
}

/// Source tier owning one resolved Workflow.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum WorkflowCatalogOwner {
    /// Project-local Workflow file.
    Project,
    /// User-level Workflow file.
    User,
    /// Installed Bundle payload.
    Installed {
        /// Owning installed bundle id.
        bundle_id: String,
    },
    /// Read-only first-party Bundle payload.
    FirstParty {
        /// Owning first-party bundle id.
        bundle_id: String,
    },
}

/// Explicit filesystem roots used by one immutable Workflow catalog build.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WorkflowCatalogRoots {
    project: Vec<PathBuf>,
    user: Option<PathBuf>,
}

impl WorkflowCatalogRoots {
    /// Construct roots from Workflow directories, not their parent workdirs.
    #[must_use]
    pub fn new(project: Vec<PathBuf>, user: Option<PathBuf>) -> Self {
        Self { project, user }
    }

    /// Derive production roots from an optional effective workdir and registered
    /// project roots.
    #[must_use]
    pub fn for_scope(directory: Option<&Path>, project_roots: &[PathBuf]) -> Self {
        let project = scope_discovery_dirs(directory, project_roots)
            .into_iter()
            .map(|dir| workflow_project_dir(&dir))
            .collect();
        Self {
            project,
            user: workflow_user_dir(),
        }
    }

    /// Return whether any `*.hya.md` Workflow file exists in project or user roots.
    #[must_use]
    pub fn has_filesystem_workflows(&self) -> bool {
        self.project
            .iter()
            .chain(self.user.as_ref())
            .any(|root| !discover_workflow_files_in_root(root).is_empty())
    }
}

/// One immutable Workflow plus its exact identity and source owner.
pub struct ResolvedWorkflow {
    identity: WorkflowIdentity,
    workflow: Arc<CompiledWorkflow>,
    display_path: String,
    owner: WorkflowCatalogOwner,
}

impl ResolvedWorkflow {
    /// Return the exact source/name/revision identity.
    #[must_use]
    pub fn identity(&self) -> &WorkflowIdentity {
        &self.identity
    }

    /// Return the validated compiled Workflow.
    #[must_use]
    pub fn workflow(&self) -> &CompiledWorkflow {
        self.workflow.as_ref()
    }

    /// Return the path or package source label used for diagnostics.
    #[must_use]
    pub fn display_path(&self) -> &str {
        &self.display_path
    }

    /// Return the source tier that owns this Workflow.
    #[must_use]
    pub fn owner(&self) -> &WorkflowCatalogOwner {
        &self.owner
    }
}

struct InvalidWorkflowSource {
    name: String,
    source: WorkflowSourceId,
    path: String,
    error: String,
}

enum WorkflowCatalogRow {
    Valid(usize),
    Invalid(InvalidWorkflowSource),
}

enum SourceRow {
    Valid(ResolvedWorkflow),
    Invalid(InvalidWorkflowSource),
}

fn filesystem_row(path: PathBuf, root: &Path, tier: &str) -> (String, SourceRow) {
    let relative = path.strip_prefix(root).map_or_else(
        |_| path.display().to_string(),
        |value| value.display().to_string(),
    );
    let source_value = if tier == "project" {
        relative
    } else {
        path.display().to_string()
    };
    let source = WorkflowSourceId::new(format!("{tier}:{source_value}"));
    let source_id = source.as_str().to_string();
    let row = match load_workflow_file(&path) {
        Ok(workflow) => SourceRow::Valid(ResolvedWorkflow {
            identity: WorkflowIdentity {
                source,
                name: workflow.definition().name().to_string(),
                revision: workflow.revision(),
            },
            workflow: Arc::new(workflow),
            display_path: path.display().to_string(),
            owner: if tier == "project" {
                WorkflowCatalogOwner::Project
            } else {
                WorkflowCatalogOwner::User
            },
        }),
        Err(error) => SourceRow::Invalid(InvalidWorkflowSource {
            name: source_stem(&path),
            source,
            path: path.display().to_string(),
            error: bounded_error(&error.to_string()),
        }),
    };
    (source_id, row)
}

/// Whether a prepared bundle asset is a Workflow source.
pub(crate) fn is_workflow_asset(asset: &PreparedResource) -> bool {
    asset.source_path.starts_with("workflows/") && asset.source_path.ends_with(".hya.md")
}

/// One catalog row for a Workflow source a bundle ships as an asset. The
/// asset id is the Workflow name and fixes its path; the stages and the
/// Agents they can spawn must be Agents of the same bundle.
fn bundle_row(bundle: &Bundle, asset: &PreparedResource) -> SourceRow {
    let bundle_id = &bundle.identity().id;
    let name = &asset.local_id;
    let source = format!("bundle:{bundle_id}/workflow/{name}");
    let display_path = format!("{bundle_id}:{}", asset.source_path);
    let checked = if asset.source_path == format!("workflows/{name}.hya.md") {
        compile(WorkflowSource::new(&source, &asset.content))
            .map_err(|error| error.to_string())
            .and_then(|workflow| {
                if workflow.definition().name() == name {
                    check_agent_closure(bundle, &workflow).map(|()| workflow)
                } else {
                    Err(format!(
                        "Workflow asset `{name}` declares `{}`",
                        workflow.definition().name()
                    ))
                }
            })
    } else {
        Err(format!(
            "Workflow asset `{name}` must be at `workflows/{name}.hya.md`"
        ))
    };
    match checked {
        Ok(workflow) => SourceRow::Valid(ResolvedWorkflow {
            identity: WorkflowIdentity {
                source: WorkflowSourceId::new(source),
                name: name.clone(),
                revision: bundle_workflow_revision(&workflow, bundle.digest()),
            },
            workflow: Arc::new(workflow),
            display_path,
            owner: if bundle_id == FIRST_PARTY_BUNDLE_ID {
                WorkflowCatalogOwner::FirstParty {
                    bundle_id: bundle_id.clone(),
                }
            } else {
                WorkflowCatalogOwner::Installed {
                    bundle_id: bundle_id.clone(),
                }
            },
        }),
        Err(error) => SourceRow::Invalid(InvalidWorkflowSource {
            name: name.clone(),
            source: WorkflowSourceId::new(source),
            path: display_path,
            error: bounded_error(&error),
        }),
    }
}

/// Require every stage and verifier Agent, and every Agent they can spawn,
/// to be an Agent of `bundle`.
fn check_agent_closure(bundle: &Bundle, workflow: &CompiledWorkflow) -> Result<(), String> {
    let mut pending = Vec::new();
    for stage in workflow.plan().stages().iter().rev() {
        if let Some(verify) = stage.verify() {
            pending.push((
                verify.agent().to_string(),
                format!("verifier:{}", stage.id()),
            ));
        }
        pending.push((stage.agent().to_string(), format!("stage:{}", stage.id())));
    }
    let mut seen = BTreeSet::new();
    while let Some((agent_id, reference)) = pending.pop() {
        let Some(agent) = bundle
            .agents()
            .iter()
            .find(|agent| agent.id.as_str() == agent_id)
        else {
            return Err(format!(
                "Bundle `{}` is missing reachable Agent `{agent_id}` referenced by `{reference}`",
                bundle.identity().id
            ));
        };
        if seen.insert(agent_id.clone()) {
            for target in &agent.can_spawn {
                if target.as_str() == hya_bus::bundle::SPAWN_ANY_AGENT {
                    pending.extend(
                        bundle
                            .agents()
                            .iter()
                            .filter(|candidate| !candidate.private)
                            .map(|candidate| {
                                (
                                    candidate.id.as_str().to_string(),
                                    format!("agent:{agent_id}"),
                                )
                            }),
                    );
                } else {
                    pending.push((target.as_str().to_string(), format!("agent:{agent_id}")));
                }
            }
        }
    }
    Ok(())
}

/// Immutable resolver over project, user, installed, and first-party sources.
pub struct WorkflowCatalog {
    entries: Vec<ResolvedWorkflow>,
    rows: Vec<WorkflowCatalogRow>,
}

impl WorkflowCatalog {
    /// Build a catalog from explicit filesystem roots and prepared bundles.
    /// A source that fails to compile or validate becomes an invalid row
    /// (`INVALID:` in `hya workflow list`), so one bad source never hides the
    /// others.
    #[must_use]
    pub fn from_bundles(roots: WorkflowCatalogRoots, bundles: &[Bundle]) -> Self {
        let mut catalog = Self {
            entries: Vec::new(),
            rows: Vec::new(),
        };
        catalog.append_project_roots(&roots.project);
        if let Some(user) = roots.user.as_deref() {
            catalog.append_filesystem_root(user, "user");
        }
        for bundle in bundles {
            for asset in bundle
                .extensions()
                .iter()
                .filter(|asset| is_workflow_asset(asset))
            {
                catalog.push_row(bundle_row(bundle, asset));
            }
        }
        catalog
    }

    /// Compute a stable cache digest over `roots` (discovered `*.hya.md` paths
    /// and bytes) and `bundles` (bundle identity and prepared digest).
    #[must_use]
    pub fn cache_digest(roots: &WorkflowCatalogRoots, bundles: &[Bundle]) -> [u8; 32] {
        let mut hasher = Sha256::new();
        hasher.update(b"hya.workflow.catalog-cache/v1\0");
        for root in &roots.project {
            hash_fs_root(&mut hasher, "project", root);
        }
        if let Some(user) = roots.user.as_deref() {
            hash_fs_root(&mut hasher, "user", user);
        }
        hasher.update(b"bundles\0");
        for bundle in bundles {
            if !bundle.extensions().iter().any(is_workflow_asset) {
                continue;
            }
            hasher.update(bundle.identity().id.as_bytes());
            hasher.update(b"=");
            hasher.update(bundle.digest().as_bytes());
            hasher.update(b"\0");
        }
        hasher.finalize().into()
    }

    /// Return the effective list in source precedence order.
    #[must_use]
    pub fn summaries(&self) -> Vec<WorkflowSummary> {
        let mut seen_fs_names = BTreeSet::new();
        let mut summaries = Vec::new();
        for row in &self.rows {
            match row {
                WorkflowCatalogRow::Valid(index) => {
                    let entry = &self.entries[*index];
                    match &entry.owner {
                        WorkflowCatalogOwner::Project | WorkflowCatalogOwner::User => {
                            if !seen_fs_names.insert(entry.identity.name.clone()) {
                                continue;
                            }
                        }
                        WorkflowCatalogOwner::Installed { .. }
                        | WorkflowCatalogOwner::FirstParty { .. } => {
                            if seen_fs_names.contains(&entry.identity.name) {
                                continue;
                            }
                        }
                    }
                    summaries.push(WorkflowSummary {
                        name: entry.identity.name.clone(),
                        description: entry.workflow.definition().description().to_string(),
                        source: Some(entry.identity.source.clone()),
                        revision: Some(entry.identity.revision),
                        stages: entry
                            .workflow
                            .plan()
                            .stages()
                            .iter()
                            .map(|stage| stage.id().to_string())
                            .collect(),
                        path: entry.display_path.clone(),
                        error: None,
                    });
                }
                WorkflowCatalogRow::Invalid(invalid) => summaries.push(WorkflowSummary {
                    name: invalid.name.clone(),
                    description: String::new(),
                    source: None,
                    revision: None,
                    stages: Vec::new(),
                    path: invalid.path.clone(),
                    error: Some(invalid.error.clone()),
                }),
            }
        }
        summaries
    }

    /// Resolve a qualified source or an effective bare Workflow name.
    ///
    /// # Errors
    /// Returns [`WorkflowControlError::NotFound`], [`WorkflowControlError::Ambiguous`],
    /// or [`WorkflowControlError::InvalidSource`].
    pub fn resolve(&self, reference: &str) -> Result<&ResolvedWorkflow, WorkflowControlError> {
        if reference.starts_with("bundle:")
            || reference.starts_with("project:")
            || reference.starts_with("user:")
        {
            for row in &self.rows {
                match row {
                    WorkflowCatalogRow::Valid(index)
                        if self.entries[*index].identity.source.as_str() == reference =>
                    {
                        return Ok(&self.entries[*index]);
                    }
                    WorkflowCatalogRow::Invalid(invalid)
                        if invalid.source.as_str() == reference =>
                    {
                        return Err(WorkflowControlError::InvalidSource(invalid.error.clone()));
                    }
                    _ => {}
                }
            }
            return Err(WorkflowControlError::NotFound {
                name: reference.to_string(),
            });
        }

        let mut bundle_matches = Vec::new();
        for row in &self.rows {
            let WorkflowCatalogRow::Valid(index) = row else {
                continue;
            };
            let entry = &self.entries[*index];
            if entry.identity.name != reference {
                continue;
            }
            if matches!(
                &entry.owner,
                WorkflowCatalogOwner::Project | WorkflowCatalogOwner::User
            ) {
                return Ok(entry);
            }
            bundle_matches.push(entry);
        }
        match bundle_matches.as_slice() {
            [entry] => return Ok(entry),
            [_, _, ..] => {
                return Err(WorkflowControlError::Ambiguous {
                    name: reference.to_string(),
                    sources: bundle_matches
                        .iter()
                        .map(|entry| entry.identity.source.as_str().to_string())
                        .collect(),
                });
            }
            [] => {}
        }
        for row in &self.rows {
            if let WorkflowCatalogRow::Invalid(invalid) = row
                && invalid.name == reference
            {
                return Err(WorkflowControlError::InvalidSource(invalid.error.clone()));
            }
        }
        Err(WorkflowControlError::NotFound {
            name: reference.to_string(),
        })
    }

    /// Resolve one Workflow and project its immutable compiled metadata.
    ///
    /// # Errors
    /// Propagates the exact resolution error from [`Self::resolve`].
    pub fn describe(&self, reference: &str) -> Result<WorkflowInfo, WorkflowControlError> {
        let entry = self.resolve(reference)?;
        Ok(workflow_info(entry))
    }

    /// Compare one persisted identity with this exact catalog snapshot.
    #[must_use]
    pub fn availability(&self, selection: &WorkflowIdentity) -> WorkflowAvailability {
        for row in &self.rows {
            match row {
                WorkflowCatalogRow::Valid(index)
                    if self.entries[*index].identity.source == selection.source =>
                {
                    return if &self.entries[*index].identity == selection {
                        WorkflowAvailability::Available
                    } else {
                        WorkflowAvailability::Stale
                    };
                }
                WorkflowCatalogRow::Invalid(invalid) if invalid.source == selection.source => {
                    return WorkflowAvailability::Stale;
                }
                _ => {}
            }
        }
        WorkflowAvailability::Unavailable
    }

    fn append_filesystem_root(&mut self, root: &Path, tier: &str) {
        for path in discover_workflow_files_in_root(root) {
            let (_, row) = filesystem_row(path, root, tier);
            self.push_row(row);
        }
    }

    fn append_project_roots(&mut self, roots: &[PathBuf]) {
        let mut seen_source_ids = BTreeSet::new();
        let mut seen_names = BTreeSet::new();
        for root in roots {
            for path in discover_workflow_files_in_root(root) {
                let (source_id, row) = filesystem_row(path, root, "project");
                if !seen_source_ids.insert(source_id.clone()) {
                    tracing::warn!(
                        root = %root.display(),
                        source = %source_id,
                        "skipped a project Workflow source: another root already publishes this source id"
                    );
                    continue;
                }
                if let SourceRow::Valid(entry) = &row
                    && !seen_names.insert(entry.identity.name.clone())
                {
                    tracing::warn!(
                        root = %root.display(),
                        name = %entry.identity.name,
                        source = %source_id,
                        "skipped a project Workflow source: another root already publishes this name"
                    );
                    continue;
                }
                self.push_row(row);
            }
        }
    }

    fn push_row(&mut self, row: SourceRow) {
        match row {
            SourceRow::Valid(entry) => {
                self.entries.push(entry);
                self.rows
                    .push(WorkflowCatalogRow::Valid(self.entries.len() - 1));
            }
            SourceRow::Invalid(invalid) => self.rows.push(WorkflowCatalogRow::Invalid(invalid)),
        }
    }
}

/// Fold one bundle digest into a compiled Workflow revision.
#[must_use]
pub fn bundle_workflow_revision(
    workflow: &CompiledWorkflow,
    bundle_digest: &str,
) -> WorkflowRevision {
    let mut hasher = Sha256::new();
    hasher.update(BUNDLE_WORKFLOW_REVISION_DOMAIN);
    hasher.update(workflow.revision().as_bytes());
    hasher.update(bundle_digest.as_bytes());
    WorkflowRevision::from_bytes(hasher.finalize().into())
}

fn workflow_info(entry: &ResolvedWorkflow) -> WorkflowInfo {
    let plan = entry.workflow().plan();
    WorkflowInfo {
        identity: entry.identity().clone(),
        description: entry.workflow().definition().description().to_string(),
        inputs: entry.workflow().definition().inputs().clone(),
        on_failure: entry.workflow().definition().on_failure().to_string(),
        stages: plan
            .stages()
            .iter()
            .map(|stage| WorkflowStageInfo {
                id: stage.id().to_string(),
                title: stage.title().map(str::to_string),
                agent: stage.agent().to_string(),
                level: stage.level(),
                predecessors: stage
                    .predecessor_indices()
                    .iter()
                    .map(|&index| plan.stages()[index].id().to_string())
                    .collect(),
                actor: stage.actor().map(str::to_string),
                mode: stage.mode().to_string(),
                worker_model: stage.model().cloned(),
                verifier_model: stage.verify().and_then(|verify| verify.model()).cloned(),
            })
            .collect(),
        path: entry.display_path().to_string(),
    }
}

fn hash_fs_root(hasher: &mut Sha256, tier: &str, root: &Path) {
    hasher.update(tier.as_bytes());
    hasher.update(b":");
    hasher.update(root.as_os_str().as_encoded_bytes());
    hasher.update(b"\0");
    for path in discover_workflow_files_in_root(root) {
        hasher.update(path.as_os_str().as_encoded_bytes());
        hasher.update(b"=");
        match std::fs::read(&path) {
            Ok(bytes) => {
                hasher.update(b"ok:");
                hasher.update(u64::try_from(bytes.len()).unwrap_or(u64::MAX).to_be_bytes());
                hasher.update(&bytes);
            }
            Err(error) => {
                hasher.update(b"err:");
                hasher.update(error.to_string().as_bytes());
            }
        }
        hasher.update(b"\0");
    }
}

fn source_stem(path: &Path) -> String {
    path.file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_suffix(".hya.md"))
        .unwrap_or_default()
        .to_string()
}
