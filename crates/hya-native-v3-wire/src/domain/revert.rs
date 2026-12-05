//! File snapshot and revert value types.

use serde::{Deserialize, Serialize};

use crate::domain::ids::{MessageId, ToolCallId};
use crate::domain::projection::MessageProjection;

/// State of one file at a point in time, as recorded for revert.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum FileState {
    /// Path did not exist.
    Absent,
    /// Regular file stored as a session blob.
    Stored {
        /// Lowercase hex `sha256` blob key.
        hash: String,
        /// Content length in bytes.
        size: u64,
    },
    /// Content was not kept and cannot be restored.
    Omitted {
        /// File size in bytes when known.
        size: u64,
        /// Omission reason.
        reason: String,
    },
}

impl FileState {
    /// Whether a restore can write this state back.
    #[must_use]
    pub fn restorable(&self) -> bool {
        !matches!(self, FileState::Omitted { .. })
    }
}

/// One file a tool call changed, with its content before the change.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileChange {
    /// Absolute path of the file.
    pub path: String,
    /// State before the call changed it.
    pub before: FileState,
    /// Whether inferred from observational git status.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub observed: bool,
}

/// One file a revert or unrevert wrote.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileRestore {
    /// Absolute path of the file.
    pub path: String,
    /// State written to disk.
    pub restored: FileState,
    /// State on disk just before the operation.
    pub saved: FileState,
    /// Whether inferred from observational git status.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub observed: bool,
    /// Write error, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

pub_struct! {
    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    FileChangeRecord {
        #[serde(default, skip_serializing_if = "Option::is_none")] call: Option<ToolCallId>,
        path: String, before: FileState,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")] observed: bool,
    };
    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    RevertProjection {
        message: MessageId, hidden: Vec<MessageProjection>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")] files: Vec<FileRestore>,
    };
}
