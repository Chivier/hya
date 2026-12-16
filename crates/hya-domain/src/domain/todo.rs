//! Session todo rows.

use serde::{Deserialize, Serialize};

pub_struct! {
    #[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
    TodoItem { id: String, content: String, status: TodoStatus };
}

str_enum! {
    #[derive(Copy, Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
    #[serde(rename_all = "snake_case")]
    TodoStatus {
        Pending => "pending", InProgress => "in_progress",
        Blocked => "blocked", Completed => "completed",
    };
}
