use serde::{Deserialize, Serialize};

use crate::domain::SessionId;

/// What the sessions of one Project did since a time, read from the event
/// log: the sessions updated since then and the last change of each path.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectChanges {
    /// Sessions whose latest event is at or after the time, newest first.
    pub sessions: Vec<ProjectSessionChange>,
    /// The last `FilesChanged` entry per path since the time, newest first.
    pub files: Vec<ProjectFileChange>,
}

/// One session of [`ProjectChanges::sessions`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectSessionChange {
    /// Session id.
    pub session: SessionId,
    /// Time of the session's latest event (unix millis).
    pub updated_ms: i64,
}

/// One path of [`ProjectChanges::files`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectFileChange {
    /// Changed path.
    pub path: String,
    /// Session that changed it last.
    pub session: SessionId,
    /// Time of that change (unix millis).
    pub changed_ms: i64,
    /// Whether the path was absent before that change.
    pub created: bool,
}
