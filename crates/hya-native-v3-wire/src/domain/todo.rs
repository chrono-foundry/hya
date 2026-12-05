//! Session todo rows.

use serde::{Deserialize, Serialize};

/// One todo row stored for a session.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TodoItem {
    /// Stable item identifier.
    pub id: String,
    /// Task text.
    pub content: String,
    /// Lifecycle status.
    pub status: TodoStatus,
}

/// Lifecycle status of a [`TodoItem`].
#[derive(Copy, Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TodoStatus {
    /// Not started.
    Pending,
    /// Currently in progress.
    InProgress,
    /// Waiting on an external unblock.
    Blocked,
    /// Done.
    Completed,
}

impl TodoStatus {
    /// Borrow the wire spelling of the status.
    #[must_use]
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::InProgress => "in_progress",
            Self::Blocked => "blocked",
            Self::Completed => "completed",
        }
    }
}
