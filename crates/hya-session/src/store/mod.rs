pub mod error;
mod project_path;
pub use project_path::normalize_project_path;
mod records;
pub use records::*;
pub mod reducer;

pub use error::StoreError;
pub use reducer::{
    ReducerBatch, ReducerContract, ReducerRegistry, ReducerState, STATEFUL_REDUCER_BATCH_EVENTS,
    StateHandle, StatefulReducer,
};
mod transcript;
pub use transcript::TranscriptChange;
mod handoff;
pub use handoff::{DelegatedWriteTransport, GuardedAppendResult, MigrationCompat, SuccessorWriter};

pub mod application;
pub mod ports;
