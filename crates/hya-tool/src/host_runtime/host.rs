//! The host services behind the native ABI v3 reverse RPCs.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::{AgentDef, SkillCatalogEntry};
use async_trait::async_trait;
use hya_native_v3_wire::domain::bundle::{ApiMethod, Bundle, BundleIdentity, PreparedAgent};
use hya_native_v3_wire::domain::{
    ActorClaim, AgentName, Envelope, Event, EventSeq, FinishReason, Message, MessageId, ModelRef,
    OwnerRunId, ProjectChanges, ProjectId, Projection, SessionId, TokenUsage, ToolCallId, ToolName,
    ToolSchema, UsagePurpose,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::{broadcast, mpsc};
use tokio_util::sync::CancellationToken;

use super::error::HostError;

/// Lightweight metadata summary for a persisted session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSummaryMeta {
    /// Session identifier.
    pub session: SessionId,
    /// Parent session id when spawned as a child session.
    pub parent: Option<SessionId>,
    /// Bound agent id, if known.
    pub agent: Option<AgentName>,
    /// Bound model reference, if known.
    pub model: Option<ModelRef>,
    /// Session working directory.
    pub workdir: Option<String>,
    /// Display title, if set.
    pub title: Option<String>,
    /// Owning project id, if any.
    pub project: Option<ProjectId>,
    /// Whether the session is archived.
    pub archived: bool,
    /// Arbitrary session metadata JSON.
    pub metadata: Value,
    /// Number of durable events currently recorded for this session.
    pub event_count: u64,
}

/// Filter parameters for listing sessions through [`HostSessionStore`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionListFilter {
    /// Restrict to direct children of `parent`.
    pub parent: Option<SessionId>,
    /// Restrict to sessions belonging to `project`.
    pub project: Option<ProjectId>,
    /// Include archived sessions when `true`.
    pub include_archived: bool,
    /// Optional maximum number of sessions to return.
    pub limit: Option<usize>,
}

/// One atomic write of [`HostSessionStore::append_batch`]: events across
/// session logs, with the leases taken and released in the same transaction.
#[derive(Clone, Debug, Default)]
pub struct AppendBatch {
    /// The session fence the batch commits under, as for `run_turn`.
    pub fence: Option<ActorClaim>,
    /// `(session, seq)` pairs each log must still end at (`0` for an empty log).
    pub expect: Vec<(SessionId, EventSeq)>,
    /// Events, each appended to its own session's log, in order.
    pub events: Vec<(SessionId, Event)>,
    /// Leases taken as [`HostBundleStorage::acquire_claim`] takes them.
    pub acquire: Vec<BundleClaimRequest>,
    /// Leases released as [`HostBundleStorage::release_claim`] releases them.
    pub release: Vec<BundleClaimLease>,
}

/// What a committed [`AppendBatch`] wrote.
#[derive(Clone, Debug)]
pub struct AppendedBatch {
    /// The appended envelopes, in order.
    pub envelopes: Vec<Envelope>,
    /// The leases `acquire` took, in its order.
    pub acquired: Vec<BundleClaimLease>,
}

/// One key-value entry stored in the host's `bundle_state` table.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BundleStateEntry {
    /// Owning bundle identity (e.g. `hya/multi-agent`).
    pub bundle: String,
    /// Logical scope key (e.g. `global`, `session:<id>`, `project:<id>`).
    pub scope: String,
    /// Entry key within `(bundle, scope)`.
    pub key: String,
    /// JSON value payload.
    pub value: Value,
    /// Monotonic optimistic-concurrency version counter.
    pub version: u64,
    /// Last update timestamp in Unix epoch milliseconds.
    pub updated_at_millis: i64,
}

/// Request to acquire or take over a fenced lease in `bundle_claim`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BundleClaimRequest {
    /// Owning bundle identity.
    pub bundle: String,
    /// Unique resource key within `bundle`.
    pub resource_key: String,
    /// Logical owner identifier acquiring the claim.
    pub owner_id: String,
    /// Requested lease duration in milliseconds.
    pub ttl_millis: u64,
    /// Optional metadata stored with the lease.
    pub metadata: Value,
}

/// Active lease returned by `bundle_claim` acquisition or renewal.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BundleClaimLease {
    /// Owning bundle identity.
    pub bundle: String,
    /// Claimed resource key.
    pub resource_key: String,
    /// Current owner identifier.
    pub owner_id: String,
    /// Monotonic fencing epoch incremented on each acquisition.
    pub epoch: u64,
    /// Expiration timestamp in Unix epoch milliseconds.
    pub expires_at_millis: i64,
    /// Metadata attached to the lease.
    pub metadata: Value,
}

/// Request to execute a single turn on an existing session.
///
/// A fenced turn (`actor_claim: Some`) runs as a child of its parent's
/// binding (a session without a parent is [`HostError::InvalidInput`]): the
/// fence is a `hya/multi-agent` claim keyed by the session id, and the host
/// admits the prompt under it, resolves the agent, its system prompt, roster, and
/// resource policy from the parent, re-validates the fence before each round
/// and before opening each stream, fences every append, and keeps one
/// sidecar for the session from its first fenced turn until the fence is
/// released or the process stops. A lost sidecar fails the running turn with
/// [`HostError::Unavailable`]`(`[`SIDECAR_LOST`]`)`. An unfenced turn binds
/// the session itself and starts a sidecar per turn.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TurnStartRequest {
    /// Target session id.
    pub session: SessionId,
    /// User/directive prompt admitted before the turn; `None` runs on the
    /// log tail the caller appended.
    pub prompt: Option<String>,
    /// Optional agent override for this turn.
    pub agent: Option<AgentName>,
    /// Optional model override for this turn.
    pub model: Option<ModelRef>,
    /// Optional system prompt addendum or override.
    pub system_override: Option<String>,
    /// Optional turn metadata payload.
    pub metadata: Option<Value>,
    /// Optional actor claim fencing this turn.
    pub actor_claim: Option<ActorClaim>,
    /// Guidance layer composed into the system prompt for this turn.
    pub guidance: Option<String>,
    /// Explicit model route resolved with [`HostModelCaller::resolve_model_route`].
    pub route: Option<ResolvedModelRoute>,
    /// Whether the turn queues behind an active turn or starts only when idle.
    pub start: TurnStart,
}

/// The [`HostError::Unavailable`] message of a fenced turn whose sidecar was lost.
pub const SIDECAR_LOST: &str = "sidecar lost";

/// How [`HostTurnRunner::run_turn`] takes the session's single turn lease.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnStart {
    /// Wait for an active turn to end, then run.
    #[default]
    Always,
    /// Take the lease atomically, or return [`HostError::Conflict`] without
    /// admitting the prompt when a turn is active; `run_turn` returns
    /// `Conflict` for no other reason.
    IfIdle,
}

/// Request to spawn a new session (and optionally immediately run a turn).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnSpawnRequest {
    /// Optional parent session id.
    pub parent: Option<SessionId>,
    /// Agent definition id to bind.
    pub agent: AgentName,
    /// Optional model override.
    pub model: Option<ModelRef>,
    /// Optional working directory override.
    pub workdir: Option<PathBuf>,
    /// Optional display title for the created session.
    pub title: Option<String>,
    /// Initial prompt text when running immediately.
    pub prompt: String,
    /// Optional initial metadata JSON.
    pub metadata: Option<Value>,
}

/// Terminal outcome of a driven turn.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnOutcome {
    /// Session that ran the turn.
    pub session: SessionId,
    /// Produced assistant message id, if any.
    pub message_id: Option<MessageId>,
    /// Terminal finish reason, if completed.
    pub finish_reason: Option<FinishReason>,
    /// Final visible assistant text produced by the turn.
    pub output_text: String,
    /// Error message when the turn failed.
    pub error: Option<String>,
    /// Attempts of the request's explicit route finalized during the turn,
    /// in order; empty without a route.
    pub route_outcomes: Vec<TurnRouteOutcome>,
}

/// Live execution status of a session's turn loop.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", content = "detail", rename_all = "snake_case")]
pub enum TurnStatus {
    /// Session is idle with no active turn.
    Idle,
    /// A turn is currently running.
    Running,
    /// Last turn completed cleanly.
    Completed,
    /// Last turn was cancelled.
    Cancelled,
    /// Last turn failed with a diagnostic.
    Failed(String),
}

/// Failure classification recorded when an explicit turn model route advances or fails.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnRouteFailureClass {
    /// Selected candidate succeeded with no failure.
    None,
    /// Retryable transport failure before a stream was established.
    Transport,
    /// Upstream rate limiting (`429`) before a stream was established.
    RateLimited,
    /// Retryable upstream server error (`5xx` or overloaded).
    Server,
    /// No provider route claimed the candidate model.
    UnknownModel,
    /// Authentication or authorization failure.
    Auth,
    /// Provider capability or request incompatibility.
    Incompatible,
    /// Non-retryable HTTP/provider response failure.
    Http,
    /// Malformed or truncated provider stream.
    Decode,
    /// Internal invariant, store, or claim failure after an attempt started.
    Internal,
    /// Sidecar loss or task abort after an attempt started.
    Aborted,
    /// Explicit cancellation.
    Cancelled,
}

/// One candidate in an ordered explicit model route request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelRouteEntry {
    /// Base model reference (without effort suffix).
    pub model: ModelRef,
    /// Optional authored reasoning effort label (e.g. `"low"`, `"medium"`, `"high"`).
    pub reasoning: Option<String>,
}

/// One host-validated candidate in a resolved explicit model route.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedModelRouteCandidate {
    /// Base model reference.
    pub model: ModelRef,
    /// Canonical reasoning effort string (e.g. `"off"`, `"medium"`, `"high"`).
    pub reasoning: String,
}

/// Ordered explicit model route validated against the host's provider router.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedModelRoute {
    /// Full declaration-order candidates.
    pub candidates: Vec<ResolvedModelRouteCandidate>,
    /// Index of the first routable candidate at admission time.
    pub selected_index: usize,
}

impl ResolvedModelRoute {
    /// Return the candidate selected at admission time.
    #[must_use]
    pub fn selected(&self) -> Option<&ResolvedModelRouteCandidate> {
        self.candidates.get(self.selected_index)
    }
}

/// One finalized candidate attempt outcome emitted during a routed turn.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnRouteOutcome {
    /// Zero-based stream-group step within the activation.
    pub step: u32,
    /// Zero-based index into [`ResolvedModelRoute::candidates`].
    pub candidate_index: u32,
    /// Model reference that handled or terminated the stream group.
    pub model: ModelRef,
    /// Canonical reasoning effort applied to that candidate.
    pub reasoning: String,
    /// Failure class causing a fallback advance or terminal failure, if any.
    pub failure_class: TurnRouteFailureClass,
}

/// Bundle-owned admission step executed by
/// [`HostTurnRunner::run_turn_with_admission`] under the session's turn lease
/// and after any fenced sidecar reaches readiness, right before the turn loop
/// starts.
#[async_trait]
pub trait TurnAdmission: Send + Sync {
    /// Persist the turn's prompt and state transitions under the active lease
    /// and ready sidecar. Returning `Ok(None)` skips the turn cleanly without
    /// running a model round.
    async fn admit(&self) -> Result<Option<MessageId>, HostError>;
}

/// Model completion request routed through the host's configured providers.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ModelCallRequest {
    /// Target model reference (`None` uses the runtime default).
    pub model: Option<ModelRef>,
    /// Optional system prompt text.
    pub system: Option<String>,
    /// Conversation messages to send.
    pub messages: Vec<Message>,
    /// Optional tool schemas advertised to the model.
    pub tools: Vec<ToolSchema>,
    /// Optional sampling temperature.
    pub temperature: Option<f32>,
    /// Optional maximum output token limit.
    pub max_tokens: Option<u32>,
    /// Optional reasoning effort label.
    pub reasoning_effort: Option<String>,
    /// Optional JSON schema constraining structured output.
    pub json_schema: Option<Value>,
    /// Optional billing/accounting purpose tag.
    pub purpose: Option<UsagePurpose>,
}

/// A tool call emitted by a model completion.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ModelToolCall {
    /// Provider tool call identifier.
    pub id: ToolCallId,
    /// Requested canonical tool name.
    pub name: ToolName,
    /// Parsed JSON arguments object.
    pub arguments: Value,
}

/// Completed non-streaming model response.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ModelCallResponse {
    /// Resolved serving model reference.
    pub model: ModelRef,
    /// Assistant visible text.
    pub text: String,
    /// Optional reasoning text, when returned by the route.
    pub reasoning: Option<String>,
    /// Tool calls emitted by the model.
    pub tool_calls: Vec<ModelToolCall>,
    /// Terminal finish reason.
    pub finish_reason: FinishReason,
    /// Token usage metrics, when reported.
    pub usage: Option<TokenUsage>,
}

/// Incremental chunk from a streaming model request.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum ModelStreamChunk {
    /// Appended visible text delta.
    TextDelta(String),
    /// Appended reasoning delta.
    ReasoningDelta(String),
    /// Emitted tool call.
    ToolCall(ModelToolCall),
    /// Token usage update.
    Usage(TokenUsage),
    /// Terminal stream completion.
    Finished(FinishReason),
}

/// Model context window capabilities reported by the host's provider route.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelWindowInfo {
    /// Maximum context window in tokens.
    pub max_context: u32,
    /// Whether the route reports token usage.
    pub usage_reporting: bool,
    /// Whether the route transmits tool-result images.
    pub sends_tool_images: bool,
}

/// One model entry in [`ModelCatalogSnapshot`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelCatalogEntry {
    /// Owning provider identifier.
    pub provider_id: String,
    /// Provider-local model identifier.
    pub model_id: String,
    /// Whether the exact `provider_id/model_id` is currently servable.
    pub servable: bool,
    /// Advertised reasoning effort variant labels (empty when unadvertised).
    pub reasoning_variants: Vec<String>,
}

/// Read-only snapshot of configured models, providers, and logical model
/// categories for bundle-owned model selection policies.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelCatalogSnapshot {
    /// Process default model reference.
    pub default_model: ModelRef,
    /// Configured provider (vendor) identifiers.
    pub providers: Vec<String>,
    /// Catalog models in stable order.
    pub models: Vec<ModelCatalogEntry>,
    /// Configured model categories mapped to ordered failover candidate lists.
    pub categories: BTreeMap<String, Vec<ModelRef>>,
}

/// Summary metadata for a bundle known to the host catalog.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BundleCatalogSummary {
    /// Bundle identity block.
    pub identity: BundleIdentity,
    /// Whether this bundle is enabled in the active profile/config.
    pub enabled: bool,
    /// Optional bundle description.
    pub description: Option<String>,
}

/// Resolved scope-aware catalog snapshot for directory- or session-bound lookups.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScopeCatalogSnapshot {
    /// Effective working directory for this scope.
    pub workdir: PathBuf,
    /// Registered project roots (empty outside a registered project).
    pub project_roots: Vec<PathBuf>,
    /// Active prepared bundles in this scope.
    pub bundles: Vec<Bundle>,
    /// Stable runtime fingerprint covering active catalogs/bundles.
    pub runtime_fingerprint: String,
    /// Sources the scope skipped, one line each (`installed bundle <id>:
    /// <error>`, `project bundle <dir>: <error>`), in load order.
    pub diagnostics: Vec<String>,
}

/// Call options of an agent for a one-off model call made in a session
/// ([`HostCatalogReader::agent_call_options`]).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentCallOptions {
    /// The agent's prepared prompt, as the call's system prompt.
    pub system: Option<String>,
    /// The agent's effective model: its configured model or category, else
    /// its eligible remembered preference. `None` leaves the choice to the
    /// caller.
    pub model: Option<ModelRef>,
    /// The agent's reasoning effort label.
    pub reasoning: Option<String>,
}

/// Category of a registered native or JS extension.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExtensionKind {
    /// Model-callable tool.
    Tool,
    /// Context rewriter extension.
    Rewriter,
    /// Long-lived managed native service.
    Service,
    /// Runtime lifecycle/execution hook.
    Hook,
    /// Bundle API endpoint handler.
    Api,
    /// Event-log projection reducer.
    ProjectionReducer,
    /// Custom URI scheme handler (`scheme://`).
    UriScheme,
    /// Run driver.
    Driver,
}

/// Descriptor for one registered extension item.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtensionEntry {
    /// Owning bundle id.
    pub bundle_id: String,
    /// Extension kind.
    pub kind: ExtensionKind,
    /// Extension name, endpoint id, scheme, or hook id.
    pub name: String,
    /// Extension-specific metadata JSON.
    pub metadata: Value,
}

/// Request parameters for invoking a bundle API endpoint through the host.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BundleApiInvocation {
    /// Target bundle id.
    pub bundle: String,
    /// HTTP method.
    pub method: ApiMethod,
    /// Optional session scope.
    pub session: Option<SessionId>,
    /// Request path below the bundle mount.
    pub path: String,
    /// Query parameters.
    pub query: BTreeMap<String, String>,
    /// JSON request body (`Value::Null` when absent).
    pub body: Value,
}

/// Result returned by invoking a bundle API endpoint through the host.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BundleApiResult {
    /// HTTP-style status code (`200..=599`).
    pub status: u16,
    /// JSON response body.
    pub body: Value,
}

fn unavailable<T>(what: &str) -> Result<T, HostError> {
    Err(HostError::Unavailable(what.into()))
}

/// Host services a native bundle reaches through its scoped ABI v3 reverse
/// RPCs. Every method defaults to the behavior of a host without a session
/// runtime: reads see nothing and writes are unavailable.
#[async_trait]
pub trait HostRuntime: Send + Sync {
    /// Whether `session` exists.
    async fn session_exists(&self, _session: SessionId) -> Result<bool, HostError> {
        Ok(false)
    }

    /// Events after `after_seq`, at most `limit`.
    async fn read_events(
        &self,
        _session: SessionId,
        _after_seq: Option<EventSeq>,
        _limit: Option<usize>,
    ) -> Result<Vec<Envelope>, HostError> {
        Ok(Vec::new())
    }

    /// Append events, fenced by `claim` when set.
    async fn append_events(
        &self,
        _session: SessionId,
        _claim: Option<ActorClaim>,
        _events: Vec<Event>,
    ) -> Result<Vec<Envelope>, HostError> {
        unavailable("session store unavailable")
    }

    /// Append one extension event.
    async fn append_extension_event(
        &self,
        _session: SessionId,
        _bundle: &str,
        _kind: &str,
        _payload: Value,
        _claim: Option<ActorClaim>,
    ) -> Result<Envelope, HostError> {
        unavailable("session store unavailable")
    }

    /// The session projection.
    async fn read_projection(&self, _session: SessionId) -> Result<Arc<Projection>, HostError> {
        unavailable("session store unavailable")
    }

    /// `bundle`'s projected extension state in `session`.
    async fn read_extension_state(
        &self,
        _session: SessionId,
        _bundle: &str,
    ) -> Result<Option<Value>, HostError> {
        Ok(None)
    }

    /// Summary metadata of `session`.
    async fn session_metadata(
        &self,
        _session: SessionId,
    ) -> Result<Option<SessionSummaryMeta>, HostError> {
        Ok(None)
    }

    /// Sessions matching `filter`.
    async fn list_sessions(
        &self,
        _filter: SessionListFilter,
    ) -> Result<Vec<SessionSummaryMeta>, HostError> {
        Ok(Vec::new())
    }

    /// Owner id of this runtime, used for session fences.
    fn runtime_owner_id(&self) -> Option<OwnerRunId> {
        None
    }

    /// Sessions holding a `bundle` extension event of `kind`.
    async fn find_sessions_with_extension(
        &self,
        _bundle: &str,
        _kind: &str,
    ) -> Result<Vec<SessionId>, HostError> {
        Ok(Vec::new())
    }

    /// Stage an extension event into the running tool call of `during`; it
    /// commits with that call's result and then runs `on_commit`.
    fn stage_extension_event(
        &self,
        _during: SessionId,
        _target: SessionId,
        _bundle: &str,
        _kind: &str,
        _payload: Value,
        _on_commit: Option<Box<dyn FnOnce() + Send>>,
    ) -> Result<(), HostError> {
        unavailable("staged extension events are unavailable")
    }

    /// Atomically check `expect`, append events and mutate claims.
    async fn append_batch(&self, _batch: AppendBatch) -> Result<AppendedBatch, HostError> {
        unavailable("batch append is unavailable")
    }

    /// File changes recorded in `project` since `since_ms`.
    async fn project_changes(
        &self,
        _project: ProjectId,
        _since_ms: i64,
        _limit: usize,
        _exclude: Option<SessionId>,
    ) -> Result<ProjectChanges, HostError> {
        unavailable("project changes are unavailable")
    }

    /// Roots a bundle may name as a workspace.
    async fn allowed_workspace_roots(&self) -> Result<Vec<PathBuf>, HostError> {
        Ok(Vec::new())
    }

    /// Read in-memory per-session bundle state.
    fn get_transient_state(
        &self,
        _bundle: &str,
        _session: SessionId,
        _key: &str,
    ) -> Result<Option<Value>, HostError> {
        unavailable("transient state is unavailable")
    }

    /// Write (or clear) in-memory per-session bundle state.
    fn set_transient_state(
        &self,
        _bundle: &str,
        _session: SessionId,
        _key: &str,
        _value: Option<Value>,
    ) -> Result<(), HostError> {
        unavailable("transient state is unavailable")
    }

    /// Watch in-memory per-session bundle state.
    fn subscribe_transient_state(
        &self,
        _bundle: &str,
        _session: SessionId,
        _key: &str,
    ) -> Result<tokio::sync::watch::Receiver<Option<Value>>, HostError> {
        unavailable("transient state is unavailable")
    }

    /// Read a durable bundle state entry.
    async fn get_state(
        &self,
        _bundle: &str,
        _scope: &str,
        _key: &str,
    ) -> Result<Option<BundleStateEntry>, HostError> {
        Ok(None)
    }

    /// Compare-and-set write; `expected_version` `Some(0)` means "absent".
    async fn put_state(
        &self,
        _bundle: &str,
        _scope: &str,
        _key: &str,
        _value: Value,
        _expected_version: Option<u64>,
    ) -> Result<BundleStateEntry, HostError> {
        unavailable("bundle storage unavailable")
    }

    /// Delete a durable bundle state entry.
    async fn delete_state(
        &self,
        _bundle: &str,
        _scope: &str,
        _key: &str,
    ) -> Result<bool, HostError> {
        unavailable("bundle storage unavailable")
    }

    /// List durable bundle state entries under `prefix`.
    async fn list_state(
        &self,
        _bundle: &str,
        _scope: &str,
        _prefix: Option<&str>,
    ) -> Result<Vec<BundleStateEntry>, HostError> {
        Ok(Vec::new())
    }

    /// Acquire a leased claim.
    async fn acquire_claim(
        &self,
        _request: BundleClaimRequest,
    ) -> Result<BundleClaimLease, HostError> {
        unavailable("bundle storage unavailable")
    }

    /// Extend a held claim.
    async fn renew_claim(
        &self,
        _lease: &BundleClaimLease,
        _ttl_millis: u64,
    ) -> Result<BundleClaimLease, HostError> {
        unavailable("bundle storage unavailable")
    }

    /// Release a held claim.
    async fn release_claim(&self, _lease: &BundleClaimLease) -> Result<(), HostError> {
        unavailable("bundle storage unavailable")
    }

    /// The live claim on `resource_key`.
    async fn read_claim(
        &self,
        _bundle: &str,
        _resource_key: &str,
    ) -> Result<Option<BundleClaimLease>, HostError> {
        Ok(None)
    }

    /// The live claims in `bundle`.
    async fn list_claims(&self, _bundle: &str) -> Result<Vec<BundleClaimLease>, HostError> {
        Ok(Vec::new())
    }

    /// Create a child session.
    async fn spawn_session(&self, _request: TurnSpawnRequest) -> Result<SessionId, HostError> {
        unavailable("turn runner unavailable")
    }

    /// Direct children of `parent`.
    async fn list_child_sessions(&self, _parent: SessionId) -> Result<Vec<SessionId>, HostError> {
        unavailable("session tree is unavailable")
    }

    /// Run one turn to completion.
    async fn run_turn(
        &self,
        _request: TurnStartRequest,
        _cancel: CancellationToken,
    ) -> Result<TurnOutcome, HostError> {
        unavailable("turn runner unavailable")
    }

    /// Run a turn after `admission` publishes its prompt; `TurnStart::IfIdle`
    /// refuses a session with an active turn.
    async fn run_turn_with_admission(
        &self,
        request: TurnStartRequest,
        admission: Arc<dyn TurnAdmission>,
        cancel: CancellationToken,
    ) -> Result<TurnOutcome, HostError> {
        if request.start == TurnStart::IfIdle
            && matches!(
                self.turn_status(request.session).await?,
                TurnStatus::Running
            )
        {
            return Err(HostError::Conflict(format!(
                "session `{}` has an active turn",
                request.session
            )));
        }
        let Some(_prompt) = admission.admit().await? else {
            return Ok(TurnOutcome {
                session: request.session,
                message_id: None,
                finish_reason: None,
                output_text: String::new(),
                error: None,
                route_outcomes: Vec::new(),
            });
        };
        self.run_turn(request, cancel).await
    }

    /// Stop the sidecar fenced by `claim`.
    async fn stop_fenced_sidecar(&self, _claim: ActorClaim) -> Result<(), HostError> {
        Ok(())
    }

    /// Create a child session and run its first turn.
    async fn spawn_session_and_run(
        &self,
        _request: TurnSpawnRequest,
        _cancel: CancellationToken,
    ) -> Result<TurnOutcome, HostError> {
        unavailable("turn runner unavailable")
    }

    /// Queue guidance for the active turn of `session`.
    async fn steer_turn(&self, _session: SessionId, _message: String) -> Result<(), HostError> {
        unavailable("turn runner unavailable")
    }

    /// Cancel the active turn of `session`.
    async fn cancel_turn(
        &self,
        _session: SessionId,
        _reason: Option<String>,
    ) -> Result<bool, HostError> {
        unavailable("turn runner unavailable")
    }

    /// Turn status of `session`.
    async fn turn_status(&self, _session: SessionId) -> Result<TurnStatus, HostError> {
        Ok(TurnStatus::Idle)
    }

    /// Expand a user prompt the way the session's turn would.
    async fn user_text(&self, _session: SessionId, text: String) -> Result<String, HostError> {
        Ok(text)
    }

    /// The finish cause of a host drain in progress.
    fn drain_cause(&self) -> Option<hya_native_v3_wire::domain::FinishCause> {
        None
    }

    /// One non-streaming model call.
    async fn complete(
        &self,
        _request: ModelCallRequest,
        _cancel: CancellationToken,
    ) -> Result<ModelCallResponse, HostError> {
        unavailable("model caller unavailable")
    }

    /// One streaming model call.
    async fn stream(
        &self,
        _request: ModelCallRequest,
        _cancel: CancellationToken,
    ) -> Result<mpsc::Receiver<Result<ModelStreamChunk, HostError>>, HostError> {
        unavailable("model caller unavailable")
    }

    /// Summarize `messages` to fit the window of `model`.
    async fn compact_window(
        &self,
        _model: &ModelRef,
        _messages: &[Message],
    ) -> Result<Option<String>, HostError> {
        Ok(None)
    }

    /// Window facts of `model`.
    async fn model_window(&self, _model: &ModelRef) -> Result<Option<ModelWindowInfo>, HostError> {
        Ok(None)
    }

    /// Resolve an explicit model route.
    async fn resolve_model_route(
        &self,
        _entries: &[ModelRouteEntry],
    ) -> Result<ResolvedModelRoute, HostError> {
        unavailable("explicit model route resolution is unavailable in this runtime")
    }

    /// Snapshot of configured providers and models.
    async fn model_catalog(&self) -> Result<ModelCatalogSnapshot, HostError> {
        unavailable("model catalog snapshot is unavailable in this runtime")
    }

    /// Publish a live envelope.
    fn publish(&self, _envelope: Envelope) -> Result<(), HostError> {
        unavailable("event bus unavailable")
    }

    /// Subscribe to live envelopes.
    fn subscribe(&self) -> Result<broadcast::Receiver<Envelope>, HostError> {
        unavailable("event bus unavailable")
    }

    /// Publish a live (not persisted) extension event.
    async fn publish_extension(
        &self,
        _session: SessionId,
        _bundle: &str,
        _kind: &str,
        _payload: Value,
    ) -> Result<(), HostError> {
        unavailable("event bus unavailable")
    }

    /// Agents visible to `session`.
    async fn list_agents(&self, _session: Option<SessionId>) -> Result<Vec<AgentDef>, HostError> {
        Ok(Vec::new())
    }

    /// The prepared agent `name`.
    async fn get_agent(
        &self,
        _name: &AgentName,
        _session: Option<SessionId>,
    ) -> Result<Option<PreparedAgent>, HostError> {
        Ok(None)
    }

    /// Skills visible to `session`.
    async fn list_skills(
        &self,
        _session: Option<SessionId>,
    ) -> Result<Vec<SkillCatalogEntry>, HostError> {
        Ok(Vec::new())
    }

    /// Loaded bundles.
    async fn list_bundles(&self) -> Result<Vec<BundleCatalogSummary>, HostError> {
        Ok(Vec::new())
    }

    /// The loaded bundle `id`.
    async fn get_bundle(&self, _id: &str) -> Result<Option<Bundle>, HostError> {
        Ok(None)
    }

    /// Configuration of `bundle_id`.
    async fn bundle_config(&self, _bundle_id: &str) -> Result<Value, HostError> {
        Ok(Value::Null)
    }

    /// The global configuration.
    async fn global_config(&self) -> Result<Value, HostError> {
        Ok(Value::Null)
    }

    /// The catalog in scope for `session` or `directory`.
    async fn resolve_scope_catalog(
        &self,
        _session: Option<SessionId>,
        _directory: Option<&Path>,
    ) -> Result<ScopeCatalogSnapshot, HostError> {
        unavailable("scope catalog resolution is unavailable in this runtime")
    }

    /// Prompt, model and reasoning `agent` runs with in `session`.
    async fn agent_call_options(
        &self,
        _session: SessionId,
        _agent: &AgentName,
    ) -> Result<Option<AgentCallOptions>, HostError> {
        unavailable("agent call options are unavailable in this runtime")
    }

    /// Whether `caller` in `session` may run `agent`.
    async fn authorize_agent_run(
        &self,
        _session: SessionId,
        _caller: &AgentName,
        _agent: &AgentName,
    ) -> Result<(), HostError> {
        Ok(())
    }

    /// Check a permission without asking; fails closed.
    async fn authorize_permission(
        &self,
        _action: crate::Action,
        _resource: crate::Resource,
        _tool: Option<&str>,
        _read_only: bool,
    ) -> Result<(), HostError> {
        Err(HostError::PermissionDenied(
            "permission authorization unavailable".into(),
        ))
    }

    /// Registered extensions of `kind`.
    async fn list_extensions(
        &self,
        _kind: Option<ExtensionKind>,
    ) -> Result<Vec<ExtensionEntry>, HostError> {
        Ok(Vec::new())
    }

    /// Whether `bundle_id` is loaded.
    async fn has_bundle(&self, _bundle_id: &str) -> Result<bool, HostError> {
        Ok(false)
    }

    /// Call a bundle API endpoint.
    async fn invoke_bundle_api(
        &self,
        _call: BundleApiInvocation,
    ) -> Result<BundleApiResult, HostError> {
        unavailable("extension registry unavailable")
    }

    /// Call a registered tool.
    async fn invoke_tool(
        &self,
        _session: Option<SessionId>,
        _tool_name: &str,
        _input: Value,
        _cancel: CancellationToken,
    ) -> Result<Value, HostError> {
        unavailable("extension registry unavailable")
    }

    /// Whether a bundle declares hook `point`.
    async fn has_hook(&self, _session: Option<SessionId>, _point: &str) -> Result<bool, HostError> {
        Ok(false)
    }

    /// Invoke the bundle-declared hook `point`.
    async fn invoke_hook(
        &self,
        _session: Option<SessionId>,
        _point: &str,
        _input: Value,
    ) -> Result<Option<Value>, HostError> {
        Ok(None)
    }
}

/// A host without a session runtime.
pub struct NoHost;

impl HostRuntime for NoHost {}
