use serde::{Deserialize, Serialize};

use crate::domain::SessionId;

pub_struct! {
    #[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
    ProjectChanges { sessions: Vec<ProjectSessionChange>, files: Vec<ProjectFileChange> };
    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    ProjectSessionChange { session: SessionId, updated_ms: i64 };
    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    ProjectFileChange { path: String, session: SessionId, changed_ms: i64, created: bool };
}
