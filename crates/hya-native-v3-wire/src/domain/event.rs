//! Canonical streaming `Event` and ordered `Envelope`.

use serde::{Deserialize, Serialize};

use crate::domain::ids::{
    ConfigGeneration, EventSeq, MessageId, PartId, ProjectId, SessionId, ToolCallId,
};
use crate::domain::message::{
    FinishCause, FinishReason, Role, TokenUsage, ToolPartState, UsagePurpose,
};
use crate::domain::model::{AgentName, ModelRef, ToolName};

/// Kind of a session: part of a Project, or a temporary scratch session.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionKind {
    /// Session working inside a Project's roots (or legacy).
    #[default]
    Project,
    /// Temporary session with a scratch workdir.
    Temporary,
}

impl SessionKind {
    /// Wire/storage label.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Project => "project",
            Self::Temporary => "temporary",
        }
    }
}

/// Reference to the view used to build a model round's request.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ViewRef {
    /// Last durable event in the view's prefix.
    pub cut: EventSeq,
    /// Hex SHA-256 of canonical system, tools, and messages.
    pub request_sha256: String,
}

/// Canonical runtime event stream: one tagged variant per discrete state change.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    /// Session created.
    SessionCreated {
        /// Session id.
        session: SessionId,
        /// Parent session for child lineage.
        parent: Option<SessionId>,
        /// Initial agent.
        agent: AgentName,
        /// Initial model.
        model: ModelRef,
        /// Absolute workdir.
        workdir: String,
        /// Owning project.
        #[serde(default)]
        project: Option<ProjectId>,
        /// Project or temporary session.
        #[serde(default)]
        kind: SessionKind,
    },
    /// Freeze initial workspace guidance.
    InitialContextRecorded {
        /// Session id.
        session: SessionId,
        /// Rendered context text.
        text: String,
    },
    /// Discard recorded initial context.
    InitialContextInvalidated {
        /// Session id.
        session: SessionId,
    },
    /// Set or clear a temporary agent model override.
    SessionAgentModelOverrideSet {
        /// Root session id.
        session: SessionId,
        /// Agent id.
        agent: AgentName,
        /// Override model or `None` to clear.
        model: Option<ModelRef>,
    },
    /// Set permission mode of a root session tree.
    SessionPermissionModeSet {
        /// Root session id.
        session: SessionId,
        /// Mode identifier.
        mode: String,
    },
    /// Session title updated.
    SessionTitled {
        /// Session id.
        session: SessionId,
        /// Display title.
        title: String,
    },
    /// Session metadata replaced.
    SessionMetadataSet {
        /// Session id.
        session: SessionId,
        /// Metadata value.
        metadata: serde_json::Value,
    },
    /// Root session archived.
    SessionArchived {
        /// Session id.
        session: SessionId,
        /// Archive timestamp (unix ms).
        archived: serde_json::Number,
    },
    /// Root session unarchived.
    SessionUnarchived {
        /// Session id.
        session: SessionId,
    },
    /// Ephemeral flag updated.
    SessionEphemeralSet {
        /// Session id.
        session: SessionId,
        /// Whether ephemeral.
        ephemeral: bool,
    },
    /// Active agent switched.
    AgentSwitched {
        /// Session id.
        session: SessionId,
        /// New agent.
        agent: AgentName,
    },
    /// Active model switched.
    ModelSwitched {
        /// Session id.
        session: SessionId,
        /// New model.
        model: ModelRef,
    },
    /// Slash command executed.
    CommandExecuted {
        /// Session id.
        session: SessionId,
        /// Command name.
        command: String,
        /// Argument string.
        arguments: String,
        /// Admitted user message id.
        message: MessageId,
    },
    /// Opens a message row in the projection.
    MessageStarted {
        /// Session id.
        session: SessionId,
        /// Message id.
        message: MessageId,
        /// Speaker role.
        role: Role,
        /// Assistant agent attribution.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        agent: Option<AgentName>,
        /// Requested model attribution.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<ModelRef>,
    },
    /// Records runtime snapshot generation and prompt/tool digests for a turn.
    TurnBindingRecorded {
        /// Session id.
        session: SessionId,
        /// Assistant message id.
        message: MessageId,
        /// Config generation.
        generation: ConfigGeneration,
        /// System prompt SHA-256.
        #[serde(default)]
        system_sha256: String,
        /// Tool schema list SHA-256.
        #[serde(default)]
        tools_sha256: String,
    },
    /// `@file` / `@agent` prompt context.
    UserPromptContextRecorded {
        /// Session id.
        session: SessionId,
        /// User message id.
        message: MessageId,
        /// File metadata.
        files: Vec<serde_json::Value>,
        /// Agent metadata.
        agents: Vec<serde_json::Value>,
    },
    /// Closes a message.
    MessageFinished {
        /// Session id.
        session: SessionId,
        /// Message id.
        message: MessageId,
        /// Role.
        role: Role,
        /// Terminal finish reason.
        finish: FinishReason,
        /// Aggregated token usage.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tokens: Option<TokenUsage>,
        /// Harness cause.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cause: Option<FinishCause>,
    },
    /// Removes one part from a message.
    PartDeleted {
        /// Session id.
        session: SessionId,
        /// Parent message.
        message: MessageId,
        /// Part to delete.
        part: PartId,
    },
    /// Provider round started.
    StepStarted {
        /// Session id.
        session: SessionId,
        /// Assistant message.
        message: MessageId,
        /// Zero-based round index.
        step: u32,
        /// Request view ref.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        view: Option<ViewRef>,
    },
    /// Provider round finished.
    StepFinished {
        /// Session id.
        session: SessionId,
        /// Assistant message.
        message: MessageId,
        /// Zero-based round index.
        step: u32,
        /// Round finish reason.
        #[serde(default = "default_step_finish_reason")]
        finish: FinishReason,
        /// Failure summary, if any.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    /// Audit a batch of tool permission decisions.
    PermissionBatchDecided {
        /// Session id.
        session: SessionId,
        /// Assistant message.
        message: MessageId,
        /// Compact decision payload.
        #[serde(flatten)]
        batch: Box<crate::domain::permission::PermissionBatch>,
    },
    /// Permission grant issued.
    PermissionGrantIssued {
        /// Session id.
        session: SessionId,
        /// Issued grant.
        grant: crate::domain::permission::PermissionGrant,
    },
    /// Permission grant budget updated.
    PermissionGrantBudgetChanged {
        /// Session id.
        session: SessionId,
        /// Grant id.
        id: String,
        /// Remaining uses.
        budget: u32,
    },
    /// Permission grant revoked or exhausted.
    PermissionGrantRevoked {
        /// Session id.
        session: SessionId,
        /// Grant at revocation.
        grant: crate::domain::permission::PermissionGrant,
        /// Revocation reason.
        reason: crate::domain::permission::PermissionRevocation,
    },
    /// Begin text part.
    TextStart {
        /// Session id.
        session: SessionId,
        /// Parent message.
        message: MessageId,
        /// Part id.
        part: PartId,
    },
    /// Append text chunk.
    TextDelta {
        /// Session id.
        session: SessionId,
        /// Parent message.
        message: MessageId,
        /// Part id.
        part: PartId,
        /// Text chunk.
        delta: String,
    },
    /// Replace text part.
    TextReplace {
        /// Session id.
        session: SessionId,
        /// Parent message.
        message: MessageId,
        /// Part id.
        part: PartId,
        /// Full replacement text.
        text: String,
    },
    /// End text stream.
    TextEnd {
        /// Session id.
        session: SessionId,
        /// Parent message.
        message: MessageId,
        /// Part id.
        part: PartId,
    },
    /// Begin reasoning part.
    ReasoningStart {
        /// Session id.
        session: SessionId,
        /// Parent message.
        message: MessageId,
        /// Part id.
        part: PartId,
        /// Requested reasoning effort.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    /// Append reasoning chunk.
    ReasoningDelta {
        /// Session id.
        session: SessionId,
        /// Parent message.
        message: MessageId,
        /// Part id.
        part: PartId,
        /// Text chunk.
        delta: String,
    },
    /// End reasoning part.
    ReasoningEnd {
        /// Session id.
        session: SessionId,
        /// Parent message.
        message: MessageId,
        /// Part id.
        part: PartId,
        /// Opaque provider state.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider_data: Option<serde_json::Value>,
    },
    /// Replace reasoning text.
    ReasoningReplace {
        /// Session id.
        session: SessionId,
        /// Parent message.
        message: MessageId,
        /// Part id.
        part: PartId,
        /// Full replacement text.
        text: String,
    },
    /// Tool part opened in `Pending`.
    ToolInputStart {
        /// Session id.
        session: SessionId,
        /// Parent message.
        message: MessageId,
        /// Part id.
        part: PartId,
        /// Tool call id.
        call: ToolCallId,
        /// Tool name.
        name: ToolName,
    },
    /// Live-only raw argument JSON fragment.
    ToolInputDelta {
        /// Session id.
        session: SessionId,
        /// Parent message.
        message: MessageId,
        /// Part id.
        part: PartId,
        /// Tool call id.
        call: ToolCallId,
        /// Tool name.
        name: ToolName,
        /// Argument fragment.
        delta: String,
    },
    /// Model requested a tool call (`Running`).
    ToolCallRequested {
        /// Session id.
        session: SessionId,
        /// Parent message.
        message: MessageId,
        /// Part id.
        part: PartId,
        /// Tool call id.
        call: ToolCallId,
        /// Tool name.
        name: ToolName,
        /// Parsed input arguments.
        input: serde_json::Value,
        /// Opaque provider metadata.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider_data: Option<serde_json::Value>,
    },
    /// Tool succeeded (`Completed`).
    ToolResult {
        /// Session id.
        session: SessionId,
        /// Parent message.
        message: MessageId,
        /// Part id.
        part: PartId,
        /// Tool call id.
        call: ToolCallId,
        /// Output JSON.
        output: serde_json::Value,
        /// Execution duration in ms.
        time_ms: u64,
        /// Final permission attribution override.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        authorization: Option<Box<crate::domain::permission::ToolAuthorization>>,
    },
    /// Tool failed/denied/blocked (`Error`).
    ToolError {
        /// Session id.
        session: SessionId,
        /// Parent message.
        message: MessageId,
        /// Part id.
        part: PartId,
        /// Tool call id.
        call: ToolCallId,
        /// Error string.
        message_text: String,
        /// Optional structured error payload.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        value: Option<serde_json::Value>,
        /// Final permission attribution override.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        authorization: Option<Box<crate::domain::permission::ToolAuthorization>>,
    },
    /// Direct tool-part state overwrite.
    ToolPartUpdated {
        /// Session id.
        session: SessionId,
        /// Parent message.
        message: MessageId,
        /// Part id.
        part: PartId,
        /// Replacement tool state.
        state: ToolPartState,
    },
    /// Compaction or rewrite folded part of the transcript.
    ContextCompacted {
        /// Session id.
        session: SessionId,
        /// Summary marker message.
        message: MessageId,
        /// Compaction strategy.
        strategy: CompactionStrategy,
        /// First folded message.
        from_message: MessageId,
        /// Last folded message.
        to_message: MessageId,
        /// Folded message count.
        folded_count: u32,
        /// Estimated input tokens at trigger.
        input_tokens_est: u64,
        /// Active threshold.
        threshold: u64,
        /// Optional in-flight step cut.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        step_cut: Option<StepCut>,
    },
    /// Session forked from another session.
    SessionForked {
        /// New forked session id.
        session: SessionId,
        /// Source session id.
        source: SessionId,
        /// Source cut message id.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        before_message: Option<MessageId>,
    },
    /// Billed usage of one provider call.
    UsageRecorded {
        /// Session id.
        session: SessionId,
        /// Assistant message id (or `None` for side calls).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<MessageId>,
        /// Zero-based round index.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        step: Option<u32>,
        /// Serving model.
        model: ModelRef,
        /// Call purpose.
        purpose: UsagePurpose,
        /// Normalized call usage.
        tokens: TokenUsage,
    },
    /// Session todo list replaced.
    TodosUpdated {
        /// Session id.
        session: SessionId,
        /// Full replacement list.
        todos: Vec<crate::domain::TodoItem>,
    },
    /// Files changed by a tool call.
    FilesChanged {
        /// Session id.
        session: SessionId,
        /// Assistant message.
        message: MessageId,
        /// Tool call id.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        call: Option<ToolCallId>,
        /// Changed files with prior state.
        files: Vec<crate::domain::revert::FileChange>,
    },
    /// File metadata observations.
    FilesObserved {
        /// Session id.
        session: SessionId,
        /// True for external change detection, false for tool observation.
        external: bool,
        /// Observed file stamps.
        files: Vec<FileStamp>,
    },
    /// Transcript reverted before `message`.
    SessionReverted {
        /// Session id.
        session: SessionId,
        /// First hidden message.
        message: MessageId,
        /// Restored files.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        files: Vec<crate::domain::revert::FileRestore>,
    },
    /// Pending revert undone.
    SessionUnreverted {
        /// Session id.
        session: SessionId,
        /// Written-back files.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        files: Vec<crate::domain::revert::FileRestore>,
    },
    /// Runtime error frame.
    Error {
        /// Optional session scope.
        session: Option<SessionId>,
        /// Machine-readable error code.
        code: String,
        /// Human-readable message.
        message: String,
        /// Failed assistant message, if any.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        failed_message: Option<MessageId>,
    },
    /// Bundle-defined extension event.
    Extension {
        /// Session id.
        session: SessionId,
        /// Owning bundle id.
        bundle: String,
        /// Event kind discriminator.
        kind: String,
        /// Opaque JSON payload.
        payload: serde_json::Value,
    },
}

fn default_step_finish_reason() -> FinishReason {
    FinishReason::Stop
}

/// Where a [`Event::ContextCompacted`] fold cut inside the in-flight assistant message.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepCut {
    /// Last folded part of `to_message`.
    pub through_part: PartId,
    /// First message kept after the marker.
    pub kept_head: MessageId,
}

/// Which compaction path produced a [`Event::ContextCompacted`] record.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompactionStrategy {
    /// Provider-native compaction.
    Native,
    /// Historical local summarizer.
    LocalSummarizer,
    /// Historical deterministic archive.
    SnapCompact,
    /// Historical handoff document.
    Handoff,
    /// Kernel rewrite.
    #[default]
    Rewrite,
}

impl CompactionStrategy {
    /// Stable snake_case wire name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Native => "native",
            Self::LocalSummarizer => "local_summarizer",
            Self::SnapCompact => "snap_compact",
            Self::Handoff => "handoff",
            Self::Rewrite => "rewrite",
        }
    }
}

macro_rules! session_of {
    ($self:expr; $($var:ident),+ $(,)?) => {
        match $self {
            $(Event::$var { session, .. } => Some(*session),)+
            Event::Error { session, .. } => *session,
        }
    };
}

impl Event {
    /// The session this event belongs to, if any.
    #[must_use]
    pub fn session(&self) -> Option<SessionId> {
        session_of!(self;
            SessionCreated, InitialContextRecorded, InitialContextInvalidated,
            SessionAgentModelOverrideSet, SessionPermissionModeSet, SessionTitled,
            SessionMetadataSet, SessionArchived, SessionUnarchived, SessionEphemeralSet,
            AgentSwitched, ModelSwitched, CommandExecuted, MessageStarted,
            TurnBindingRecorded, UserPromptContextRecorded, MessageFinished, PartDeleted,
            StepStarted, StepFinished, PermissionBatchDecided, PermissionGrantIssued,
            PermissionGrantRevoked, PermissionGrantBudgetChanged, TextStart, TextDelta,
            TextReplace, TextEnd, ReasoningStart, ReasoningDelta, ReasoningEnd,
            ReasoningReplace, ToolInputStart, ToolInputDelta, ToolCallRequested,
            ToolResult, ToolError, ToolPartUpdated, ContextCompacted, SessionForked,
            UsageRecorded, TodosUpdated, FilesChanged, FilesObserved, SessionReverted,
            SessionUnreverted, Extension,
        )
    }
}

/// Metadata for one known path.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileStamp {
    /// Absolute path.
    pub path: String,
    /// Modification time in ns since Unix epoch.
    pub mtime_ns: Option<i64>,
    /// File size in bytes.
    pub size: Option<u64>,
}

/// Ordered, replayable event envelope.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Envelope {
    /// Global log sequence (`0` for live-only).
    pub seq: EventSeq,
    /// Unix-epoch milliseconds.
    pub ts_millis: i64,
    /// Event payload.
    pub event: Event,
}
