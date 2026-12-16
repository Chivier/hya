//! Integration tests for `hya-store`, built as one binary; each module covers one area.

mod agent_effort_preference;
mod agent_model_preference;
mod bundle_claim;
mod file_blob;
mod handoff_resume;
mod interrupted_recovery;
mod persistence;
mod project;
mod projection_cache;
mod runtime_connect;
mod saved_permission_scope;
mod schema;
#[allow(clippy::module_inception)]
mod store;

struct TempDb(String);

impl TempDb {
    fn at(path: std::path::PathBuf) -> Self {
        Self(path.to_string_lossy().into_owned())
    }
}

impl Drop for TempDb {
    fn drop(&mut self) {
        remove_db(&self.0);
    }
}

fn remove_db(path: &str) {
    for suffix in ["", "-wal", "-shm", ".runtime-owner.lock"] {
        let _ = std::fs::remove_file(format!("{path}{suffix}"));
    }
}
