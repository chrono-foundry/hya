//! File snapshot and revert value types.

use serde::{Deserialize, Serialize};

use crate::domain::ids::{MessageId, ToolCallId};
use crate::domain::projection::MessageProjection;

pub_enum! {
    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(tag = "kind", rename_all = "snake_case")]
    FileState { Absent, Stored { hash: String, size: u64 }, Omitted { size: u64, reason: String } };
}

impl FileState {
    /// Whether a restore can write this state back.
    #[must_use]
    pub fn restorable(&self) -> bool {
        !matches!(self, FileState::Omitted { .. })
    }
}

pub_struct! {
    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    FileChange {
        path: String, before: FileState,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")] observed: bool,
    };
    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    FileRestore {
        path: String, restored: FileState, saved: FileState,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")] observed: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")] error: Option<String>,
    };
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
