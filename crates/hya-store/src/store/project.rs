//! Projects (ADR-0024): a named, ordered, non-empty list of absolute
//! workspace roots on the backend machine. Mutable configuration in the
//! `project` / `project_root` tables, managed with CRUD like
//! `saved_permission`; never event-sourced. Sessions name their Project in
//! `session_created`, mirrored in `session.project_id` / `session.kind`.

use crate::store::error::sqlite;
use std::collections::HashMap;
use std::path::Path;
use std::str::FromStr;

use hya_domain::domain::{ProjectId, now_millis};
use sqlx::Row;

use crate::store::{SessionStore, StoreError, decode_session_key};

pub use hya_session::store::Project;

pub use hya_session::store::ProjectSummary;

pub use hya_session::store::normalize_project_path;

/// Normalize and de-duplicate an ordered root list (first occurrence wins).
fn normalize_roots(roots: &[String]) -> Result<Vec<String>, StoreError> {
    let mut out: Vec<String> = Vec::with_capacity(roots.len());
    for root in roots {
        let root = normalize_project_path(root)?;
        if !out.contains(&root) {
            out.push(root);
        }
    }
    if out.is_empty() {
        return Err(StoreError::ProjectRootsEmpty);
    }
    Ok(out)
}

fn validate_name(name: &str) -> Result<String, StoreError> {
    let name = name.trim();
    if name.is_empty() {
        return Err(StoreError::ProjectNameEmpty);
    }
    Ok(name.to_string())
}

fn parse_project_id(raw: &str) -> Result<ProjectId, StoreError> {
    ProjectId::from_str(raw)
        .map_err(|error| StoreError::ProjectData(format!("id {raw:?}: {error}")))
}

/// `FROM … WHERE` clause selecting the root sessions of the Project named by
/// the SQL expression `project`. Deleted sessions have no materialized row.
fn live_root_sessions(project: &str) -> String {
    format!("FROM session s WHERE s.project_id = {project} AND s.parent_id IS NULL")
}

impl SessionStore {
    /// Create a Project with a name and ordered roots.
    ///
    /// Roots are normalized ([`normalize_project_path`]) and de-duplicated,
    /// keeping the first occurrence; the first root is the primary root.
    ///
    /// # Errors
    /// [`StoreError::ProjectNameEmpty`], [`StoreError::ProjectRootsEmpty`],
    /// [`StoreError::ProjectRootNotAbsolute`], [`StoreError::ProjectRootInvalid`],
    /// or SQLite failures.
    pub async fn create_project(
        &self,
        name: &str,
        roots: &[String],
    ) -> Result<Project, StoreError> {
        let name = validate_name(name)?;
        let roots = normalize_roots(roots)?;
        let id = ProjectId::new();
        let now = now_millis();
        let mut tx = self.begin_transaction().await?;
        sqlx::query(
            "INSERT INTO project (id, name, created_at, updated_at, archived) \
             VALUES (?, ?, ?, ?, 0)",
        )
        .bind(id.to_string())
        .bind(&name)
        .bind(now)
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(sqlite)?;
        insert_roots(&mut tx, id, &roots).await?;
        tx.commit().await?;
        Ok(Project {
            id,
            name,
            roots,
            created_at_ms: now,
            updated_at_ms: now,
            archived: false,
        })
    }

    /// Read one Project (archived or not); `None` when it does not exist.
    ///
    /// # Errors
    /// SQLite failures or corrupt rows ([`StoreError::ProjectData`]).
    pub async fn get_project(&self, id: ProjectId) -> Result<Option<Project>, StoreError> {
        let mut conn = self.read_pool_checked()?.acquire().await.map_err(sqlite)?;
        load_project(&mut conn, id).await
    }

    /// Non-archived Projects, most recently updated first, each with its
    /// root-session count.
    ///
    /// # Errors
    /// SQLite failures or corrupt rows ([`StoreError::ProjectData`]).
    pub async fn list_projects(&self) -> Result<Vec<ProjectSummary>, StoreError> {
        let pool = self.read_pool_checked()?;
        let rows = sqlx::query(&format!(
            "SELECT p.id, p.name, p.created_at, p.updated_at, p.archived, \
             (SELECT count(*) {}) AS session_count \
             FROM project p WHERE p.archived = 0 \
             ORDER BY p.updated_at DESC, p.id DESC",
            live_root_sessions("p.id")
        ))
        .fetch_all(pool)
        .await
        .map_err(sqlite)?;
        let root_rows = sqlx::query(
            "SELECT r.project_id, r.path FROM project_root r \
             JOIN project p ON p.id = r.project_id WHERE p.archived = 0 \
             ORDER BY r.project_id, r.ord",
        )
        .fetch_all(pool)
        .await
        .map_err(sqlite)?;
        let mut roots: HashMap<String, Vec<String>> = HashMap::new();
        for row in root_rows {
            roots
                .entry(row.try_get("project_id").map_err(sqlite)?)
                .or_default()
                .push(row.try_get("path").map_err(sqlite)?);
        }
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let raw_id: String = row.try_get("id").map_err(sqlite)?;
            let project_roots = roots.remove(&raw_id).unwrap_or_default();
            let session_count: i64 = row.try_get("session_count").map_err(sqlite)?;
            out.push(ProjectSummary {
                project: project_from_row(&row, project_roots)?,
                session_count: session_count.max(0) as u64,
            });
        }
        Ok(out)
    }

    /// Rename a Project and/or replace its whole root list in one
    /// transaction: both changes apply, or neither does. Both inputs are
    /// validated before anything is written. Bumps `updated_at` when either
    /// is given; with neither, returns the Project unchanged.
    ///
    /// # Errors
    /// [`StoreError::ProjectNameEmpty`], [`StoreError::ProjectRootsEmpty`],
    /// [`StoreError::ProjectRootNotAbsolute`], [`StoreError::ProjectRootInvalid`],
    /// [`StoreError::ProjectNotFound`], or SQLite failures.
    pub async fn update_project(
        &self,
        id: ProjectId,
        name: Option<&str>,
        roots: Option<&[String]>,
    ) -> Result<Project, StoreError> {
        Ok(self
            .update_project_with_changes(id, name, roots)
            .await?
            .project)
    }

    pub(super) async fn update_project_with_changes(
        &self,
        id: ProjectId,
        name: Option<&str>,
        roots: Option<&[String]>,
    ) -> Result<hya_session::store::application::ProjectUpdate, StoreError> {
        let name = name.map(validate_name).transpose()?;
        let roots = roots.map(normalize_roots).transpose()?;
        let mut tx = self.begin_transaction().await?;
        if name.is_some() || roots.is_some() {
            let updated = sqlx::query(
                "UPDATE project SET name = coalesce(?, name), \
                 updated_at = max(?, updated_at + 1) WHERE id = ?",
            )
            .bind(&name)
            .bind(now_millis())
            .bind(id.to_string())
            .execute(&mut *tx)
            .await
            .map_err(sqlite)?;
            if updated.rows_affected() == 0 {
                return Err(StoreError::ProjectNotFound { project: id });
            }
        }
        // The UPDATE above acquired the write lock. An earlier unlocked read
        // can miss a concurrent root replacement and skip catalog invalidation.
        let mut roots_changed = false;
        if let Some(roots) = &roots {
            roots_changed = read_roots(&mut tx, &id.to_string()).await? != *roots;
            sqlx::query("DELETE FROM project_root WHERE project_id = ?")
                .bind(id.to_string())
                .execute(&mut *tx)
                .await
                .map_err(sqlite)?;
            insert_roots(&mut tx, id, roots).await?;
        }
        let project = load_project(&mut tx, id)
            .await?
            .ok_or(StoreError::ProjectNotFound { project: id })?;
        tx.commit().await?;
        Ok(hya_session::store::application::ProjectUpdate {
            project,
            roots_changed,
        })
    }

    /// Root sessions (not subagent sessions) of a Project that still have an
    /// event log, archived ones included — the
    /// [`ProjectSummary::session_count`] of one Project.
    ///
    /// # Errors
    /// SQLite failures.
    pub async fn project_session_count(&self, id: ProjectId) -> Result<u64, StoreError> {
        let count: i64 =
            sqlx::query_scalar(&format!("SELECT count(*) {}", live_root_sessions("?")))
                .bind(id.to_string())
                .fetch_one(self.read_pool_checked()?)
                .await
                .map_err(sqlite)?;
        Ok(count.max(0) as u64)
    }

    /// Delete a Project, its roots, and its saved permission rows (ADR-0026).
    /// Returns whether a Project was removed.
    ///
    /// Refused while any non-archived root session that still has an event
    /// log belongs to the Project. Archived and deleted sessions keep the
    /// Project id in their log; after the delete it names no Project.
    ///
    /// # Errors
    /// [`StoreError::ProjectInUse`] or SQLite failures.
    pub async fn delete_project(&self, id: ProjectId) -> Result<bool, StoreError> {
        let keys: Vec<Vec<u8>> =
            sqlx::query_scalar(&format!("SELECT s.id {}", live_root_sessions("?")))
                .bind(id.to_string())
                .fetch_all(self.read_pool_checked()?)
                .await
                .map_err(sqlite)?;
        let mut live = 0_u64;
        for key in keys {
            let session = decode_session_key(&key)?;
            if !self
                .with_projection(session, |projection| projection.session.is_archived())
                .await?
            {
                live += 1;
            }
        }
        if live > 0 {
            return Err(StoreError::ProjectInUse {
                project: id,
                sessions: live,
            });
        }
        let mut tx = self.begin_transaction().await?;
        let deleted = sqlx::query("DELETE FROM project WHERE id = ?")
            .bind(id.to_string())
            .execute(&mut *tx)
            .await
            .map_err(sqlite)?;
        // ADR-0026: the Project's remembered "allow always" rules go with it.
        sqlx::query("DELETE FROM saved_permission WHERE project_id = ?")
            .bind(id.to_string())
            .execute(&mut *tx)
            .await
            .map_err(sqlite)?;
        tx.commit().await?;
        Ok(deleted.rows_affected() > 0)
    }

    /// Find the active project with the deepest root containing `path`.
    /// Break ties by the latest update time, then by project ID.
    /// If no project matches, create one with `path` as its only root.
    /// Its name is the final path component, or the path itself for a root.
    /// Return the project and whether this call created it.
    ///
    /// Lookup and insertion run in one `BEGIN IMMEDIATE` transaction so
    /// concurrent calls for the same path cannot create duplicates.
    ///
    /// # Errors
    /// [`StoreError::ProjectRootNotAbsolute`] / [`StoreError::ProjectRootInvalid`]
    /// for `path`, or SQLite failures.
    pub async fn ensure_project_for_path(&self, path: &str) -> Result<(Project, bool), StoreError> {
        let path = normalize_project_path(path.trim())?;
        let mut tx = self.begin_transaction().await?;
        if let Some(project) = resolve_project_by_path_in_tx(&mut tx, &path).await? {
            tx.commit().await?;
            return Ok((project, false));
        }
        let name = Path::new(&path)
            .file_name()
            .and_then(|name| name.to_str())
            .map_or_else(|| path.clone(), str::to_owned);
        let id = ProjectId::new();
        let now = now_millis();
        sqlx::query(
            "INSERT INTO project (id, name, created_at, updated_at, archived) \
             VALUES (?, ?, ?, ?, 0)",
        )
        .bind(id.to_string())
        .bind(&name)
        .bind(now)
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(sqlite)?;
        insert_roots(&mut tx, id, std::slice::from_ref(&path)).await?;
        tx.commit().await?;
        Ok((
            Project {
                id,
                name,
                roots: vec![path],
                created_at_ms: now,
                updated_at_ms: now,
                archived: false,
            },
            true,
        ))
    }
}

/// Use the caller's transaction to keep the lookup and any subsequent
/// insert in [`SessionStore::ensure_project_for_path`] on one snapshot.
async fn resolve_project_by_path_in_tx(
    tx: &mut crate::store::StoreTransaction<'_>,
    path: &str,
) -> Result<Option<Project>, StoreError> {
    let path = Path::new(path);
    let rows = sqlx::query(
        "SELECT r.project_id, r.path, p.updated_at FROM project_root r \
         JOIN project p ON p.id = r.project_id WHERE p.archived = 0",
    )
    .fetch_all(&mut **tx)
    .await
    .map_err(sqlite)?;
    let mut best: Option<(usize, i64, String)> = None;
    for row in rows {
        let root: String = row.try_get("path").map_err(sqlite)?;
        let root = Path::new(&root);
        if !path.starts_with(root) {
            continue;
        }
        let candidate = (
            root.components().count(),
            row.try_get::<i64, _>("updated_at").map_err(sqlite)?,
            row.try_get::<String, _>("project_id").map_err(sqlite)?,
        );
        if best.as_ref().is_none_or(|current| candidate > *current) {
            best = Some(candidate);
        }
    }
    let Some((_, _, raw_id)) = best else {
        return Ok(None);
    };
    load_project(tx, parse_project_id(&raw_id)?).await
}

async fn insert_roots(
    tx: &mut crate::store::StoreTransaction<'_>,
    id: ProjectId,
    roots: &[String],
) -> Result<(), StoreError> {
    for (ord, root) in roots.iter().enumerate() {
        sqlx::query("INSERT INTO project_root (project_id, path, ord) VALUES (?, ?, ?)")
            .bind(id.to_string())
            .bind(root)
            .bind(i64::try_from(ord).unwrap_or(i64::MAX))
            .execute(&mut **tx)
            .await
            .map_err(sqlite)?;
    }
    Ok(())
}

async fn load_project(
    conn: &mut sqlx::SqliteConnection,
    id: ProjectId,
) -> Result<Option<Project>, StoreError> {
    // Scope binding needs the current roots on every admission. Read metadata
    // and roots in a single SQLite snapshot, including projects with no rows.
    let rows = sqlx::query(
        "SELECT p.id, p.name, p.created_at, p.updated_at, p.archived, r.path \
         FROM project p LEFT JOIN project_root r ON r.project_id = p.id \
         WHERE p.id = ? ORDER BY r.ord",
    )
    .bind(id.to_string())
    .fetch_all(&mut *conn)
    .await
    .map_err(sqlite)?;
    let Some(row) = rows.first() else {
        return Ok(None);
    };
    let mut roots = Vec::with_capacity(rows.len());
    for entry in &rows {
        if let Some(path) = entry.try_get::<Option<String>, _>("path").map_err(sqlite)? {
            roots.push(path);
        }
    }
    project_from_row(row, roots).map(Some)
}

async fn read_roots(
    conn: &mut sqlx::SqliteConnection,
    key: &str,
) -> Result<Vec<String>, StoreError> {
    sqlx::query_scalar("SELECT path FROM project_root WHERE project_id = ? ORDER BY ord")
        .bind(key)
        .fetch_all(&mut *conn)
        .await
        .map_err(sqlite)
}

fn project_from_row(
    row: &sqlx::sqlite::SqliteRow,
    roots: Vec<String>,
) -> Result<Project, StoreError> {
    let raw_id: String = row.try_get("id").map_err(sqlite)?;
    let archived: i64 = row.try_get("archived").map_err(sqlite)?;
    Ok(Project {
        id: parse_project_id(&raw_id)?,
        name: row.try_get("name").map_err(sqlite)?,
        roots,
        created_at_ms: row.try_get("created_at").map_err(sqlite)?,
        updated_at_ms: row.try_get("updated_at").map_err(sqlite)?,
        archived: archived != 0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn project_lookup_tracks_current_root_order_and_removal() -> Result<(), StoreError> {
        let store = SessionStore::connect_memory().await?;
        let missing = ProjectId::new();
        assert!(store.get_project(missing).await?.is_none());
        let p = store
            .create_project("one", &["/z".into(), "/a".into()])
            .await?;
        assert_eq!(store.get_project(p.id).await?, Some(p.clone()));
        let next = store
            .update_project(p.id, Some("two"), Some(&["/b".into(), "/a".into()]))
            .await?;
        assert_eq!(next.roots, ["/b", "/a"]);
        assert_eq!(store.get_project(p.id).await?, Some(next));
        sqlx::query("DELETE FROM project_root WHERE project_id = ?")
            .bind(p.id.to_string())
            .execute(&store.writer_pool)
            .await
            .map_err(sqlite)?;
        assert_eq!(
            store.get_project(p.id).await?.map(|p| p.roots),
            Some(Vec::new())
        );
        Ok(())
    }
}
