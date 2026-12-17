/// Harness error.
#[derive(Debug, thiserror::Error)]
pub enum E2eError {
    /// I/O error.
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    /// Backend or harness error message.
    #[error("{0}")]
    Msg(String),
}
