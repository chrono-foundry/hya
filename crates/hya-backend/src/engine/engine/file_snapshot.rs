//! Shared kernel capture and snapshot helpers used by the engine.

pub(crate) use crate::core::kernel::file_snapshot::{BatchBlobBudget, FileCapture, observation};
pub use crate::core::kernel::file_snapshot::{
    MAX_DIRTY_BYTES, MAX_DIRTY_FILES, MAX_FILE_BYTES, MAX_SESSION_BLOB_BYTES,
};
