#[derive(thiserror::Error, Debug, Clone)]
pub enum PluginError {
    #[error("plugin command is empty")]
    EmptyCommand,
    #[error("plugin stdio unavailable: {0}")]
    MissingPipe(&'static str),
    #[error("io: {0}")]
    Io(String),
    #[error("json: {0}")]
    Json(String),
    #[error("rpc error {code}: {message}")]
    Rpc {
        code: i64,
        message: String,
        data: Option<serde_json::Value>,
    },
    #[error("plugin protocol version {got} != host {expected}")]
    ProtocolMismatch { expected: u32, got: u32 },
    #[error("plugin handshake id {got} != configured id {expected}")]
    IdentityMismatch { expected: String, got: String },
    #[error("plugin declaration drift for {plugin}")]
    DeclarationDrift { plugin: String },
    #[error("plugin `{plugin}` declared invalid {kind} `{id}`: {detail}")]
    InvalidContribution {
        plugin: String,
        kind: String,
        id: String,
        detail: String,
    },
    #[error("plugin `{plugin}` declared duplicate {kind} `{id}`")]
    DuplicateContribution {
        plugin: String,
        kind: String,
        id: String,
    },
    #[error("plugin connection overloaded: too many pending requests")]
    Overloaded,
    #[error("plugin call timed out: {method}")]
    Timeout { method: String },
    #[error("plugin connection closed")]
    Closed,
    #[error("plugin disabled after exceeding restart budget")]
    Disabled,
    #[error("plugin line exceeded {0} bytes")]
    OversizedLine(usize),
}
