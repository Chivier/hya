//! Background shell jobs started by the core `bash` tool.

use serde::{Deserialize, Serialize};

use crate::domain::ids::ToolCallId;

str_enum! {
    #[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
    #[serde(rename_all = "snake_case")]
    JobEndReason {
        #[default] Exited => "exited", Stopped => "stopped", TimedOut => "timed_out", Budget => "budget",
        Shutdown => "shutdown", Lost => "lost",
    };
}

pub_struct! {
    #[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
    ResidualProcess {
        pid: u32,
        command: String,
    };

    #[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
    JobProjection {
        id: String, command: String, cwd: String, pgid: u32, output_path: String,
        #[serde(default, skip_serializing_if = "Option::is_none")] call: Option<ToolCallId>,
        started_ms: i64,
        #[serde(default, skip_serializing_if = "Option::is_none")] finished_ms: Option<i64>,
        #[serde(default, skip_serializing_if = "Option::is_none")] exit_code: Option<i32>,
        #[serde(default, skip_serializing_if = "Option::is_none")] reason: Option<JobEndReason>,
        #[serde(default, skip_serializing_if = "Option::is_none")] signal: Option<i32>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")] oom_killed: bool,
        #[serde(default, skip_serializing_if = "Vec::is_empty")] residual_processes: Vec<ResidualProcess>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")] notified: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")] tty: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")] service: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")] notify: Option<String>,
    };
}

impl JobProjection {
    /// Whether the job has not recorded `JobFinished` yet.
    #[must_use]
    pub fn running(&self) -> bool {
        self.reason.is_none()
    }
}
