use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt;
use std::sync::{Arc, Mutex};

use crate::engine::hooks::*;
use crate::tool_loader::{Attachment, CallOptions, EventStager, LoadedV3, Slab, V3Client};
use hya_native_v3_wire::domain::{Envelope, Event, FinishCause, FinishReason, ModelRef, SessionId};
use hya_native_v3_wire::{
    dispatch::bundle::hook,
    ffi::{self, MEDIA_JSON},
    rpc::{CallError, Encoded, Method, Packet, WireMessage},
    wire::{self as w, bundle as b},
};
use hya_tool::host_runtime::{HostError, NativeTurnAdmitInput, NativeTurnAdmitOutcome};
use hya_tool::{Action, Decision, Resource, glob_match};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};

use super::AppHostRuntime;

pub(super) mod observe;
use futures::future::BoxFuture;
use observe::{ObservationSink, event_kind};

/// Stage intercept events: the stager and the setter for the request's staging token.
type Staging<I> = Option<(Arc<EventStager>, fn(&mut I, u64))>;

type Input = b::intercept_request::Input;
type Outcome = b::intercept_response::Outcome;
type Result<T> = std::result::Result<T, HostError>;

pub(crate) fn entries(
    bundle: &hya_bundle::Bundle,
    loaded: &LoadedV3,
    host: &Arc<AppHostRuntime>,
    requires_approver: bool,
) -> std::result::Result<Vec<HookEntry>, crate::core::CoreError> {
    use w::handshake::registration::Descriptor;
    let id = &bundle.identity().id;
    let invalid = |error: HostError| {
        crate::core::CoreError::Invalid(format!("bundle `{id}` native hooks: {error}"))
    };
    let mut entries = Vec::new();
    let mut has_approver = false;
    let mut sinks = HashMap::new();
    for registration in &loaded.description.registrations {
        let Some(Descriptor::Hook(descriptor)) = &registration.descriptor else {
            continue;
        };
        if !bundle.runtime().is_some_and(|runtime| {
            runtime
                .capabilities
                .contains(&hya_bundle::PreparedNativeCapability::Hooks)
        }) {
            return Err(invalid(bad("registration requires the hooks capability")));
        }
        let hook = Hook::new(
            id,
            loaded,
            registration.handle,
            descriptor,
            host,
            &mut sinks,
        )
        .map_err(invalid)?;
        has_approver |= hook
            .rows("permission.approve")
            .iter()
            .any(|row| row.sink.is_none());
        let hook = Arc::new(hook);
        let mut tool_hooks = Vec::new();
        for (point, rows) in &hook.interests {
            let Some(point @ (HookPoint::ToolExecuteBefore | HookPoint::ToolExecuteAfter)) =
                HookPoint::from_name(point)
            else {
                continue;
            };
            for interest in rows {
                // Retain engine-side matching and the turn-local grant lifetime.
                let mut row = HostToolHook::new(
                    point,
                    interest.tool_matcher.clone(),
                    if interest.sink.is_some() {
                        HookMode::Observe
                    } else {
                        HookMode::Intercept
                    },
                    Arc::new(ToolHook {
                        hook: hook.clone(),
                        interest: interest.clone(),
                    }),
                );
                if interest.sink.is_none() {
                    row = if point == HookPoint::ToolExecuteBefore {
                        row.caching_grants()
                    } else {
                        row.ordered_completion()
                    };
                }
                tool_hooks.push(row);
            }
        }
        entries.push(
            HookEntry::new(hook.clone())
                .with_tool_hooks(tool_hooks.into())
                .with_chat_params_hook(hook.clone())
                .with_scoped_hook(hook),
        );
    }
    if requires_approver && !has_approver {
        return Err(invalid(bad(
            "permission modes require a permission.approve interceptor",
        )));
    }
    Ok(entries)
}

#[derive(Clone)]
struct Interest {
    sink: Option<Arc<ObservationSink>>,
    key: u64,
    agents: Vec<String>,
    event_kinds: Vec<String>,
    tool_matcher: HookMatcher,
    history: ChatParamsScope,
    fields: Vec<String>,
}

impl Interest {
    fn matches(&self, agent: Option<&str>, kind: Option<&str>) -> bool {
        (self.agents.is_empty()
            || agent.is_some_and(|agent| self.agents.iter().any(|p| glob_match(p, agent))))
            && (self.event_kinds.is_empty()
                || kind.is_some_and(|kind| self.event_kinds.iter().any(|p| glob_match(p, kind))))
    }

    fn observe(
        &self,
        handle: u64,
        point: &str,
        session: Option<SessionId>,
        value: &impl Serialize,
    ) {
        if let Some(sink) = &self.sink {
            sink.send(self.key, handle, point, session, value);
        }
    }
}

struct Hook {
    id: String,
    handle: u64,
    client: V3Client,
    encoding: u32,
    host: Arc<AppHostRuntime>,
    points: Vec<HookPoint>,
    declared: Vec<String>,
    interests: HashMap<String, Vec<Interest>>,
    permission_identity: Option<[u8; 32]>,
    decisions: Mutex<HashMap<SessionId, Arc<Mutex<Decisions>>>>,
}

#[derive(Default)]
struct Decisions {
    turn: Option<u64>,
    turn_replies: HashMap<Vec<u8>, b::InterceptResponse>,
    session_replies: HashMap<Vec<u8>, b::InterceptResponse>,
}

const CHAT_FIELDS: &[&str] = &[
    "model",
    "system",
    "temperature",
    "top_p",
    "max_output_tokens",
    "reasoning_effort",
    "extra",
    "messages",
    "tools",
];

impl Hook {
    fn new(
        bundle: &str,
        loaded: &LoadedV3,
        handle: u64,
        descriptor: &b::HookRegistration,
        host: &Arc<AppHostRuntime>,
        sinks: &mut HashMap<String, Arc<ObservationSink>>,
    ) -> Result<Self> {
        let mut hook = Self {
            id: format!("{bundle}/hook/{handle}"),
            handle,
            client: loaded.client(),
            encoding: loaded.encoding as u32,
            host: host.clone(),
            points: Vec::new(),
            declared: Vec::new(),
            interests: HashMap::new(),
            permission_identity: descriptor
                .permission_identity
                .as_deref()
                .map(|bytes| {
                    bytes
                        .try_into()
                        .map_err(|_| bad("permission_identity must contain 32 bytes"))
                })
                .transpose()?,
            decisions: Mutex::default(),
        };
        let mut declared = HashSet::new();
        for point in descriptor
            .declared_points
            .iter()
            .chain(&loaded.description.declared_points)
        {
            if !point
                .split_once(':')
                .is_some_and(|(owner, local)| owner == bundle && !local.is_empty())
            {
                return Err(bad(format!("invalid custom point {point:?}")));
            }
            if declared.insert(point.as_str()) && descriptor.declared_points.contains(point) {
                hook.declared.push(point.clone());
            }
        }
        for row in &descriptor.interests {
            let point = resolve_point(row)?;
            let builtin = HookPoint::from_name(point);
            if builtin == Some(HookPoint::ModelStreamPermit) {
                return Err(bad(
                    "model.stream.permit uses the StreamGovernor policy RPC",
                ));
            }
            let custom = point
                .split_once(':')
                .is_some_and(|(owner, local)| owner == bundle && !local.is_empty());
            let observe_only = matches!(
                point,
                "event"
                    | "session.start"
                    | "session.end"
                    | "session.idle"
                    | "session.error"
                    | "compaction.after"
            );
            if builtin.is_none() && !observe_only && !custom {
                return Err(bad(format!("unknown hook point {point:?}")));
            }
            if custom && !hook.declared.iter().any(|name| name == point) {
                hook.declared.push(point.to_owned());
            }
            let sink = match row.mode() {
                b::HookMode::Observe => {
                    let sink = if let Some(sink) = sinks.get(&row.observe_conduit) {
                        sink.clone()
                    } else {
                        let id = loaded
                            .conduits
                            .iter()
                            .find(|grant| grant.name == row.observe_conduit)
                            .and_then(|grant| grant.conduit.as_ref())
                            .ok_or_else(|| {
                                bad(format!("missing observe conduit {:?}", row.observe_conduit))
                            })?
                            .id;
                        let conduit = loaded.client().take_conduit(id).map_err(status)?;
                        let sink = Arc::new(ObservationSink::new(conduit, hook.encoding));
                        sinks.insert(row.observe_conduit.clone(), sink.clone());
                        sink
                    };
                    Some(sink)
                }
                b::HookMode::Intercept if !observe_only && row.observe_conduit.is_empty() => None,
                _ => return Err(bad(format!("invalid mode for {point}"))),
            };
            let tool_point = matches!(
                builtin,
                Some(HookPoint::ToolExecuteBefore | HookPoint::ToolExecuteAfter)
            );
            if !tool_point && (!row.tools.is_empty() || !row.tool_matcher.is_empty())
                || !row.event_kinds.is_empty()
                    && !matches!(point, "event" | "session.idle" | "session.error")
                || !row.agents.is_empty()
                    && !matches!(
                        point,
                        "tool.visibility"
                            | "turn.admit"
                            | "chat.params"
                            | "model.fallback"
                            | "permission.approve"
                    )
                || !row.tools.is_empty() && !row.tool_matcher.is_empty()
            {
                return Err(bad(format!("unsupported matcher for {point}")));
            }
            let matcher = if row.tools.is_empty() {
                row.tool_matcher.clone()
            } else {
                row.tools.join("|")
            };
            let tool_matcher = if matcher.is_empty() {
                HookMatcher::default()
            } else {
                HookMatcher::parse(&matcher, point == "tool.execute.after").map_err(bad)?
            };
            let fields = row
                .chat_fields
                .as_ref()
                .map_or_else(Vec::new, |mask| mask.paths.clone());
            if fields
                .iter()
                .any(|field| !CHAT_FIELDS.contains(&field.as_str()))
                || (row.chat_history != 0 || row.chat_fields.is_some()) && point != "chat.params"
            {
                return Err(bad(format!("invalid chat field projection for {point}")));
            }
            let history = match b::ChatHistory::try_from(row.chat_history) {
                Ok(b::ChatHistory::ParamsOnly) => ChatParamsScope::ParamsOnly,
                Ok(b::ChatHistory::LastMessage) => ChatParamsScope::LastMessage,
                Ok(b::ChatHistory::FullHistory) => ChatParamsScope::FullHistory,
                Err(_) => return Err(bad("invalid chat history scope")),
            };
            let key = sink.as_ref().map_or(0, |sink| sink.next_key());
            let rows = hook.interests.entry(point.to_owned()).or_default();
            if sink.is_none() && !tool_point && rows.iter().any(|row| row.sink.is_none()) {
                return Err(bad(format!(
                    "only one interceptor per registration for {point}"
                )));
            }
            rows.push(Interest {
                sink,
                key,
                agents: row.agents.clone(),
                event_kinds: row.event_kinds.clone(),
                tool_matcher,
                history,
                fields,
            });
            if let Some(point) = builtin.or_else(|| {
                matches!(point, "session.idle" | "session.error").then_some(HookPoint::EventObserve)
            }) && !hook.points.contains(&point)
            {
                hook.points.push(point);
            }
        }
        if hook.points.iter().any(|point| {
            matches!(
                point,
                HookPoint::PermissionAsk | HookPoint::PermissionApprove | HookPoint::ToolVisibility
            )
        }) && !hook.points.contains(&HookPoint::SessionEnd)
        {
            hook.points.push(HookPoint::SessionEnd);
        }
        Ok(hook)
    }

    fn rows(&self, point: &str) -> &[Interest] {
        self.interests.get(point).map_or(&[], Vec::as_slice)
    }

    async fn rpc<I: WireMessage, O: WireMessage>(
        &self,
        method: Method<I, O>,
        session: Option<SessionId>,
        packet: Packet<I, Attachment>,
        stage: Staging<I>,
    ) -> Result<Packet<O, Attachment>> {
        let options = CallOptions {
            interface_id: method.id.interface,
            method_id: method.id.method,
            encoding: self.encoding,
            deadline_mono_ns: 0,
            budget_ns: 0,
            context_token: 0,
        };
        let encode = |packet: Packet<I, Attachment>| {
            let payload = packet.encode(self.encoding).map_err(|error| error.code)?;
            if payload.message.len() > crate::tool_loader::HOST_MESSAGE_BYTES {
                return Err(ffi::STATUS_RESOURCE_EXHAUSTED);
            }
            Ok(payload)
        };
        let running = match (session, stage) {
            (Some(session), Some((stage, set_token))) => {
                let mut packet = packet;
                self.client
                    .invoke_with_staging_token(session, options, stage, |token| {
                        set_token(&mut packet.message, token);
                        encode(packet)
                    })
            }
            (Some(session), None) => self.client.invoke_for_session(
                session,
                options,
                encode(packet).map_err(status)?,
                None,
            ),
            (None, _) => self
                .client
                .invoke(options, encode(packet).map_err(status)?, None),
        }
        .map_err(status)?;

        struct Cancel<'a>(&'a V3Client, Option<u64>);
        impl Drop for Cancel<'_> {
            fn drop(&mut self) {
                if let Some(id) = self.1 {
                    self.0.cancel(id);
                }
            }
        }
        let mut guard = Cancel(&self.client, Some(running.id()));
        let reply = running.wait().await;
        guard.1 = None;
        let payload = std::result::Result::<Encoded<Attachment>, CallError>::from(reply)
            .map_err(rpc_error)?;
        if payload.message.len() > crate::tool_loader::HOST_MESSAGE_BYTES {
            return Err(status(ffi::STATUS_RESOURCE_EXHAUSTED));
        }
        payload.decode(self.encoding).map_err(rpc_error)
    }

    fn intercept(
        &self,
        point: HookPoint,
        session: Option<SessionId>,
    ) -> Packet<b::InterceptRequest, Attachment> {
        Packet::new(b::InterceptRequest {
            handle: self.handle,
            session: session.map(|session| session.to_string()),
            point: wire_point(point) as i32,
            input: None,
        })
    }

    async fn call(
        &self,
        point: HookPoint,
        session: Option<SessionId>,
        input: Input,
    ) -> Result<Option<Outcome>> {
        let mut packet = self.intercept(point, session);
        packet.message.input = Some(input);
        Ok(self
            .rpc(hook::INTERCEPT, session, packet, None)
            .await?
            .message
            .outcome)
    }

    fn selected<T: Serialize>(
        &self,
        point: HookPoint,
        session: Option<SessionId>,
        agent: Option<&str>,
        value: &T,
    ) -> bool {
        let mut intercept = false;
        for row in self
            .rows(point.name())
            .iter()
            .filter(|row| row.matches(agent, None))
        {
            if row.sink.is_some() {
                row.observe(self.handle, point.name(), session, value);
            } else {
                intercept = true;
            }
        }
        intercept
    }

    async fn decision(
        &self,
        point: HookPoint,
        session: Option<SessionId>,
        input: Input,
    ) -> Result<Option<Outcome>> {
        let mut packet = self.intercept(point, session);
        packet.message.input = Some(input);
        let Some(session) = session else {
            return Ok(self
                .rpc(hook::INTERCEPT, None, packet, None)
                .await?
                .message
                .outcome);
        };
        const MAX_SESSIONS: usize = 1024;
        const MAX_DECISIONS: usize = 256;
        let engine = self.host.engine()?;
        let key = serde_json::to_vec(&packet.message).map_err(|error| bad(error.to_string()))?;
        let cache = {
            let mut sessions = self
                .decisions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if sessions.len() == MAX_SESSIONS && !sessions.contains_key(&session) {
                sessions.clear();
            }
            sessions.entry(session).or_default().clone()
        };
        let turn = {
            let mut decisions = cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let turn = engine.active_turn_identity(session);
            if decisions.turn != turn {
                decisions.turn = turn;
                decisions.turn_replies.clear();
            }
            if let Some(reply) = decisions
                .turn_replies
                .get(&key)
                .or_else(|| decisions.session_replies.get(&key))
            {
                return Ok(reply.outcome.clone());
            }
            turn
        };
        let response = self
            .rpc(hook::INTERCEPT, Some(session), packet, None)
            .await?
            .message;
        validate_decision(point, response.outcome.as_ref())?;
        let mut decisions = cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let replies = match b::DecisionScope::try_from(response.decision_scope) {
            Ok(b::DecisionScope::Session) => Some(&mut decisions.session_replies),
            Ok(b::DecisionScope::Turn)
                if turn.is_some()
                    && decisions.turn == turn
                    && engine.active_turn_identity(session) == turn =>
            {
                Some(&mut decisions.turn_replies)
            }
            Ok(_) => None,
            Err(_) => return Err(bad("invalid decision_scope")),
        };
        if let Some(replies) = replies {
            if replies.len() == MAX_DECISIONS && !replies.contains_key(&key) {
                replies.clear();
            }
            replies.insert(key, response.clone());
        }
        Ok(response.outcome)
    }
}

fn bad(message: impl Into<String>) -> HostError {
    HostError::InvalidInput(message.into())
}

fn status(code: u32) -> HostError {
    rpc_error(code.into())
}

fn rpc_error(error: CallError) -> HostError {
    match error.code {
        ffi::STATUS_CANCELLED => HostError::Cancelled,
        ffi::STATUS_PERMISSION_DENIED => HostError::PermissionDenied(error.to_string()),
        ffi::STATUS_INVALID_ARGUMENT => bad(error.to_string()),
        _ => HostError::Unavailable(error.to_string()),
    }
}

fn attach<M>(
    packet: &mut Packet<M, Attachment>,
    value: &impl Serialize,
) -> Result<w::AttachmentRef> {
    let data = serde_json::to_vec(value).map_err(|e| bad(e.to_string()))?;
    packet
        .attach(Attachment::Slab(Slab::new(
            MEDIA_JSON,
            data.into_boxed_slice(),
        )))
        .map_err(rpc_error)
}

fn body<M, T: DeserializeOwned>(
    packet: &Packet<M, Attachment>,
    reference: &w::AttachmentRef,
) -> Result<T> {
    let (media, bytes) = match packet.attachment(reference).map_err(rpc_error)? {
        Attachment::Bytes { media, data } => (*media, data.as_slice()),
        Attachment::Slab(slab) => (slab.media(), slab.bytes()),
    };
    if media != MEDIA_JSON {
        return Err(bad("expected JSON attachment"));
    }
    serde_json::from_slice(bytes).map_err(|e| bad(e.to_string()))
}

fn resolve_point(row: &b::HookInterest) -> Result<&str> {
    let point = HookPoint::ALL
        .into_iter()
        .find(|&point| wire_point(point) as i32 == row.point);
    match (row.hook_point_id.as_str(), point, row.point) {
        ("", Some(point), _) => Ok(point.name()),
        (id, _, 0) if !id.is_empty() => Ok(id),
        (id, Some(point), _) if id == point.name() => Ok(id),
        _ => Err(bad("missing or inconsistent hook_point_id")),
    }
}

fn wire_point(point: HookPoint) -> b::HookPoint {
    macro_rules! points {
        ($($name:ident),+ $(,)?) => { match point { $(HookPoint::$name => b::HookPoint::$name,)+ } };
    }
    points!(
        ToolExecuteBefore,
        ToolExecuteAfter,
        ToolVisibility,
        CompactionBefore,
        CompactionAfter,
        SessionStart,
        SessionEnd,
        CommandExecuteBefore,
        MessageUserBefore,
        TurnAdmit,
        TextComplete,
        ChatParams,
        ModelFallback,
        PermissionAsk,
        PermissionApprove,
        EventObserve,
        ModelStreamPermit,
        TurnStop,
        SessionClose,
        HeadlessRun,
        SessionRestore,
        RuntimeRestored
    )
}

fn model(value: &ModelRef) -> w::ModelRef {
    let (provider, model) = value
        .as_str()
        .split_once('/')
        .unwrap_or(("", value.as_str()));
    w::ModelRef {
        provider: provider.into(),
        model: model.into(),
        reasoning: None,
    }
}

fn model_ref(value: w::ModelRef) -> ModelRef {
    if value.provider.is_empty() {
        value.model.into()
    } else {
        format!("{}/{}", value.provider, value.model).into()
    }
}

fn permission(action: &Action, resource: &Resource) -> b::PermissionAskInput {
    let kind = match resource {
        Resource::Tool(_) => "tool",
        Resource::Path(_) => "path",
        Resource::Glob(_) => "glob",
        Resource::Command(_) => "command",
        Resource::Agent(_) => "agent",
        Resource::Url(_) => "url",
        Resource::WebSearch(_) => "web_search",
        Resource::Skill(_) => "skill",
        Resource::Any => "any",
    };
    b::PermissionAskInput {
        action: Some(w::PermissionAction {
            name: action.as_str().into(),
        }),
        resource: Some(w::PermissionResource {
            kind: kind.into(),
            identifier: (!matches!(resource, Resource::Path(_) | Resource::Any))
                .then(|| resource.pattern()),
            path: match resource {
                Resource::Path(path) => Some(path.as_bytes().to_vec()),
                _ => None,
            },
        }),
    }
}

fn permission_decision(value: &w::PermissionOutcome) -> Result<Option<Decision>> {
    Ok(match w::PermissionDecision::try_from(value.decision) {
        Ok(w::PermissionDecision::Unspecified) => None,
        Ok(w::PermissionDecision::AllowOnce) => Some(Decision::AllowOnce),
        Ok(w::PermissionDecision::AllowAlways) => Some(Decision::AllowAlways),
        Ok(w::PermissionDecision::Reject) => Some(Decision::Reject {
            feedback: value.feedback.clone(),
        }),
        Err(_) => return Err(bad("invalid permission decision")),
    })
}

fn visibility(value: b::VisibilityOutcome) -> Result<ToolVisibilityOutcome> {
    Ok(match b::VisibilityDecision::try_from(value.decision) {
        Ok(b::VisibilityDecision::Preserve) => ToolVisibilityOutcome::Preserve,
        Ok(b::VisibilityDecision::Hide) => ToolVisibilityOutcome::Hide { tools: value.tools },
        Ok(b::VisibilityDecision::AllowOnly) => {
            ToolVisibilityOutcome::AllowOnly { tools: value.tools }
        }
        _ => return Err(bad("invalid visibility decision")),
    })
}

fn validate_decision(point: HookPoint, outcome: Option<&Outcome>) -> Result<()> {
    match (point, outcome) {
        (_, None) => Ok(()),
        (HookPoint::PermissionAsk, Some(Outcome::PermissionAsk(value)))
        | (HookPoint::PermissionApprove, Some(Outcome::PermissionApprove(value))) => {
            permission_decision(value).map(|_| ())
        }
        (HookPoint::ToolVisibility, Some(Outcome::Visibility(value))) => {
            visibility(value.clone()).map(|_| ())
        }
        _ => Err(bad("unexpected intercept outcome")),
    }
}

// `NativeHook` is hya-tool's `#[async_trait]` trait. Each method spells out the
// expanded early-bound signature and returns a future boxed by an inherent fn,
// so rustc proves its `Send` once instead of under async_trait's where-clauses.
impl NativeHook for Hook {
    fn id(&self) -> &str {
        &self.id
    }

    fn hook_points(&self) -> &[HookPoint] {
        &self.points
    }

    fn declared_points(&self) -> &[String] {
        &self.declared
    }

    fn permission_identity(&self) -> Option<[u8; 32]> {
        self.permission_identity
    }

    fn permission_ask<'life0, 'life1, 'async_trait>(
        &'life0 self,
        session: Option<SessionId>,
        action: Action,
        resource: &'life1 Resource,
    ) -> BoxFuture<'async_trait, Result<Option<Decision>>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
    {
        self.native_permission_ask(session, action, resource)
    }

    fn permission_approve<'life0, 'async_trait>(
        &'life0 self,
        input: NativePermissionApproveInput,
    ) -> BoxFuture<'async_trait, Result<Option<Decision>>>
    where
        'life0: 'async_trait,
    {
        self.native_permission_approve(input)
    }

    fn tool_visibility<'life0, 'async_trait>(
        &'life0 self,
        input: ToolVisibilityInput,
    ) -> BoxFuture<'async_trait, Result<ToolVisibilityOutcome>>
    where
        'life0: 'async_trait,
    {
        self.native_tool_visibility(input)
    }

    fn turn_admit<'life0, 'async_trait>(
        &'life0 self,
        input: NativeTurnAdmitInput,
    ) -> BoxFuture<'async_trait, Result<NativeTurnAdmitOutcome>>
    where
        'life0: 'async_trait,
    {
        self.native_turn_admit(input)
    }

    fn command_execute_before<'life0, 'async_trait>(
        &'life0 self,
        input: NativeCommandBeforeInput,
    ) -> BoxFuture<'async_trait, Result<NativeCommandBeforeOutcome>>
    where
        'life0: 'async_trait,
    {
        self.native_command_execute_before(input)
    }

    fn message_user_before<'life0, 'async_trait>(
        &'life0 self,
        input: NativeMessageUserBeforeInput,
    ) -> BoxFuture<'async_trait, Result<String>>
    where
        'life0: 'async_trait,
    {
        self.native_message_user_before(input)
    }

    fn text_complete<'life0, 'async_trait>(
        &'life0 self,
        input: NativeTextCompleteInput,
    ) -> BoxFuture<'async_trait, Result<String>>
    where
        'life0: 'async_trait,
    {
        self.native_text_complete(input)
    }

    fn model_fallback<'life0, 'async_trait>(
        &'life0 self,
        input: NativeModelFallbackInput,
    ) -> BoxFuture<'async_trait, Result<Option<ModelRef>>>
    where
        'life0: 'async_trait,
    {
        self.native_model_fallback(input)
    }

    fn compaction_before<'life0, 'async_trait>(
        &'life0 self,
        input: NativeCompactionBeforeInput,
    ) -> BoxFuture<'async_trait, Result<NativeCompactionDecision>>
    where
        'life0: 'async_trait,
    {
        self.native_compaction_before(input)
    }

    fn compaction_after<'life0, 'async_trait>(
        &'life0 self,
        input: NativeCompactionAfterInput,
    ) -> BoxFuture<'async_trait, Result<()>>
    where
        'life0: 'async_trait,
    {
        self.native_compaction_after(input)
    }

    fn session_start<'life0, 'async_trait>(
        &'life0 self,
        input: NativeSessionLifecycleInput,
    ) -> BoxFuture<'async_trait, Result<()>>
    where
        'life0: 'async_trait,
    {
        self.native_session_start(input)
    }

    fn session_end<'life0, 'async_trait>(
        &'life0 self,
        input: NativeSessionLifecycleInput,
    ) -> BoxFuture<'async_trait, Result<()>>
    where
        'life0: 'async_trait,
    {
        self.native_session_end(input)
    }

    fn turn_stop<'life0, 'async_trait>(
        &'life0 self,
        input: NativeTurnStopInput,
    ) -> BoxFuture<'async_trait, Result<bool>>
    where
        'life0: 'async_trait,
    {
        self.native_turn_stop(input)
    }

    fn session_close<'life0, 'async_trait>(
        &'life0 self,
        input: NativeSessionCloseInput,
    ) -> BoxFuture<'async_trait, Result<()>>
    where
        'life0: 'async_trait,
    {
        self.native_session_close(input)
    }

    fn headless_run<'life0, 'async_trait>(
        &'life0 self,
        input: NativeHeadlessRunInput,
    ) -> BoxFuture<'async_trait, Result<Option<String>>>
    where
        'life0: 'async_trait,
    {
        self.native_headless_run(input)
    }

    fn session_restore<'life0, 'async_trait>(
        &'life0 self,
        input: NativeSessionRestoreInput,
    ) -> BoxFuture<'async_trait, Result<Option<String>>>
    where
        'life0: 'async_trait,
    {
        self.native_session_restore(input)
    }

    fn runtime_restored<'life0, 'async_trait>(&'life0 self) -> BoxFuture<'async_trait, Result<()>>
    where
        'life0: 'async_trait,
    {
        self.native_runtime_restored()
    }
}

impl Hook {
    fn native_permission_ask<'a>(
        &'a self,
        session: Option<SessionId>,
        action: Action,
        resource: &'a Resource,
    ) -> BoxFuture<'a, Result<Option<Decision>>> {
        Box::pin(async move {
            let point = HookPoint::PermissionAsk;
            let input = permission(&action, resource);
            if !self.selected(point, session, None, &input) {
                return Ok(None);
            }
            match self
                .decision(point, session, Input::PermissionAsk(input))
                .await?
            {
                Some(Outcome::PermissionAsk(value)) => permission_decision(&value),
                None => Ok(None),
                _ => Err(bad("unexpected permission.ask outcome")),
            }
        })
    }

    fn native_permission_approve<'a>(
        &'a self,
        input: NativePermissionApproveInput,
    ) -> BoxFuture<'a, Result<Option<Decision>>> {
        Box::pin(async move {
            let point = HookPoint::PermissionApprove;
            let session = Some(input.session);
            let value = b::PermissionApproveInput {
                root_session: input.root_session.to_string(),
                agent: input.agent.as_ref().map(ToString::to_string),
                mode: input.mode,
                permission: Some(permission(&input.action, &input.resource)),
            };
            if !self.selected(point, session, value.agent.as_deref(), &value) {
                return Ok(None);
            }
            match self
                .decision(point, session, Input::PermissionApprove(value))
                .await?
            {
                Some(Outcome::PermissionApprove(value)) => permission_decision(&value),
                None => Ok(None),
                _ => Err(bad("unexpected permission.approve outcome")),
            }
        })
    }

    fn native_tool_visibility<'a>(
        &'a self,
        input: ToolVisibilityInput,
    ) -> BoxFuture<'a, Result<ToolVisibilityOutcome>> {
        Box::pin(async move {
            let point = HookPoint::ToolVisibility;
            let session = Some(input.session);
            let value = b::ToolVisibilityInput {
                agent: input.agent.as_ref().map(ToString::to_string),
                candidate_tools: input.candidate_tools,
                interactive: input.interactive,
                depth: input.depth,
            };
            if !self.selected(point, session, value.agent.as_deref(), &value) {
                return Ok(ToolVisibilityOutcome::Preserve);
            }
            match self
                .decision(point, session, Input::Visibility(value))
                .await?
            {
                Some(Outcome::Visibility(value)) => visibility(value),
                None => Ok(ToolVisibilityOutcome::Preserve),
                _ => Err(bad("unexpected tool.visibility outcome")),
            }
        })
    }

    fn native_turn_admit<'a>(
        &'a self,
        input: NativeTurnAdmitInput,
    ) -> BoxFuture<'a, Result<NativeTurnAdmitOutcome>> {
        Box::pin(async move {
            use NativeTurnAdmitOutcome as Admission;
            use b::turn_admit_outcome::Decision::*;
            let point = HookPoint::TurnAdmit;
            let session = Some(input.session);
            let value = b::TurnAdmitInput {
                root_session: input.root.to_string(),
                agent: input.agent.as_ref().map(ToString::to_string),
                actor_claim: input.actor_claim.map(|claim| w::SessionFence {
                    session: claim.actor_id.to_string(),
                    epoch: claim.epoch.get(),
                    owner_run_id: claim.owner_run_id.as_uuid().to_string(),
                    ..Default::default()
                }),
            };
            if !self.selected(point, session, value.agent.as_deref(), &value) {
                return Ok(Admission::Admit);
            }
            match self.call(point, session, Input::TurnAdmit(value)).await? {
                Some(Outcome::TurnAdmit(value)) => match value.decision {
                    Some(Admit(_)) => Ok(Admission::Admit),
                    Some(RefuseReason(reason)) => Ok(Admission::Refuse { reason }),
                    Some(SteerText(message)) => Ok(Admission::Steer { message }),
                    Some(ReadinessHandle(readiness_handle)) if readiness_handle != 0 => {
                        return self
                            .await_readiness(session, readiness_handle)
                            .await
                            .map(|()| Admission::Admit);
                    }
                    _ => Err(bad("turn.admit requires an explicit decision")),
                },
                _ => Err(bad("turn.admit requires an explicit decision")),
            }
        })
    }

    fn native_command_execute_before<'a>(
        &'a self,
        input: NativeCommandBeforeInput,
    ) -> BoxFuture<'a, Result<NativeCommandBeforeOutcome>> {
        Box::pin(async move {
            use NativeCommandBeforeOutcome as Command;
            use b::command_outcome::Decision::*;
            let point = HookPoint::CommandExecuteBefore;
            let session = Some(input.session);
            if !self.selected(point, session, None, &input) {
                return Ok(Command::Continue { text: input.text });
            }
            let mut packet = self.intercept(point, session);
            packet.message.input = Some(Input::Command(b::CommandInput {
                command: input.command,
                arguments: input.arguments,
                text: input.text.clone(),
            }));
            let response = self.rpc(hook::INTERCEPT, session, packet, None).await?;
            match response.message.outcome.as_ref() {
                Some(Outcome::Command(value)) => match &value.decision {
                    Some(RewrittenText(text)) => Ok(Command::Continue { text: text.clone() }),
                    Some(ExecuteUserTool(call)) => {
                        let arguments = call
                            .arguments
                            .as_ref()
                            .ok_or_else(|| bad("missing command tool arguments"))?;
                        Ok(Command::ExecuteUserTool {
                            tool: call.tool.clone(),
                            input: body(&response, arguments)?,
                        })
                    }
                    None => Err(bad("missing command decision")),
                },
                None => Ok(Command::Continue { text: input.text }),
                _ => Err(bad("unexpected command.execute.before outcome")),
            }
        })
    }

    fn native_message_user_before<'a>(
        &'a self,
        input: NativeMessageUserBeforeInput,
    ) -> BoxFuture<'a, Result<String>> {
        Box::pin(async move {
            let point = HookPoint::MessageUserBefore;
            let session = Some(input.session);
            if !self.selected(point, session, None, &input) {
                return Ok(input.text);
            }
            match self
                .call(point, session, Input::UserText(input.text.clone()))
                .await?
            {
                Some(Outcome::UserText(text)) => Ok(text),
                None => Ok(input.text),
                _ => Err(bad("unexpected message.user.before outcome")),
            }
        })
    }

    fn native_text_complete<'a>(
        &'a self,
        input: NativeTextCompleteInput,
    ) -> BoxFuture<'a, Result<String>> {
        Box::pin(async move {
            let point = HookPoint::TextComplete;
            let session = Some(input.session);
            if !self.selected(point, session, None, &input) {
                return Ok(input.text);
            }
            let request = b::TextCompleteInput {
                message_id: input.message.to_string(),
                part_id: input.part.to_string(),
                text: input.text.clone(),
            };
            match self
                .call(point, session, Input::TextComplete(request))
                .await?
            {
                Some(Outcome::TextComplete(text)) => Ok(text),
                None => Ok(input.text),
                _ => Err(bad("unexpected experimental.text.complete outcome")),
            }
        })
    }

    fn native_model_fallback<'a>(
        &'a self,
        input: NativeModelFallbackInput,
    ) -> BoxFuture<'a, Result<Option<ModelRef>>> {
        Box::pin(async move {
            let point = HookPoint::ModelFallback;
            let session = Some(input.session);
            let value = b::ModelFallbackInput {
                root_session: input.root_session.to_string(),
                agent: input.agent.as_ref().map(ToString::to_string),
                message_id: input.message.to_string(),
                model: Some(model(&input.model)),
                error_class: input.error_class,
                error_message: input.error_message,
                attempt: input.attempt,
                tried: input.tried.iter().map(model).collect(),
            };
            if !self.selected(point, session, value.agent.as_deref(), &value) {
                return Ok(None);
            }
            match self
                .call(point, session, Input::ModelFallback(value))
                .await?
            {
                Some(Outcome::ModelFallback(model)) => Ok(Some(model_ref(model))),
                None => Ok(None),
                _ => Err(bad("unexpected model.fallback outcome")),
            }
        })
    }

    fn native_compaction_before<'a>(
        &'a self,
        input: NativeCompactionBeforeInput,
    ) -> BoxFuture<'a, Result<NativeCompactionDecision>> {
        Box::pin(async move {
            use NativeCompactionDecision as Compaction;
            use b::compaction_outcome::Decision::*;
            let point = HookPoint::CompactionBefore;
            let session = Some(input.session);
            if !self.selected(point, session, None, &input) {
                return Ok(Compaction::Proceed);
            }
            let value = b::CompactionInput {
                trigger: match input.trigger {
                    NativeCompactionTrigger::Overflow => "overflow",
                    NativeCompactionTrigger::Proactive => "proactive",
                }
                .into(),
                messages_token_estimate: input.messages_token_estimate as u64,
            };
            match self
                .call(point, session, Input::CompactionBefore(value))
                .await?
            {
                Some(Outcome::CompactionBefore(outcome)) => match outcome.decision {
                    Some(ReplacementInstructions(instructions)) => {
                        Ok(Compaction::Replace { instructions })
                    }
                    Some(SkipReason(reason)) => Ok(Compaction::Skip { reason }),
                    None => Ok(Compaction::Proceed),
                },
                None => Ok(Compaction::Proceed),
                _ => Err(bad("unexpected compaction.before outcome")),
            }
        })
    }

    fn native_compaction_after<'a>(
        &'a self,
        input: NativeCompactionAfterInput,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            self.selected(
                HookPoint::CompactionAfter,
                Some(input.session),
                None,
                &input,
            );
            Ok(())
        })
    }

    fn native_session_start<'a>(
        &'a self,
        input: NativeSessionLifecycleInput,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            self.selected(
                HookPoint::SessionStart,
                Some(input.session),
                None,
                &json!({"session": input.session}),
            );
            Ok(())
        })
    }

    fn native_session_end<'a>(
        &'a self,
        input: NativeSessionLifecycleInput,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            self.decisions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&input.session);
            self.selected(
                HookPoint::SessionEnd,
                Some(input.session),
                None,
                &json!({"session": input.session}),
            );
            Ok(())
        })
    }

    fn native_turn_stop<'a>(&'a self, input: NativeTurnStopInput) -> BoxFuture<'a, Result<bool>> {
        Box::pin(async move {
            let point = HookPoint::TurnStop;
            let session = Some(input.session);
            if !self.selected(point, session, None, &json!({"cause": input.cause})) {
                return Ok(false);
            }
            let cause = match input.cause {
                FinishCause::UserCancel => w::FinishCause::UserCancel,
                FinishCause::Shutdown => w::FinishCause::Shutdown,
                FinishCause::LeaderFailed => w::FinishCause::LeaderFailed,
                FinishCause::Interrupted => w::FinishCause::Interrupted,
                FinishCause::ProviderError => w::FinishCause::ProviderError,
                FinishCause::Archived => w::FinishCause::Archived,
                FinishCause::Other => w::FinishCause::Other,
            };
            match self
                .call(point, session, Input::TurnStop(cause as i32))
                .await?
            {
                Some(Outcome::HeldWork(held)) => Ok(held),
                None => Ok(false),
                _ => Err(bad("unexpected turn.stop outcome")),
            }
        })
    }

    fn native_session_close<'a>(
        &'a self,
        input: NativeSessionCloseInput,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let point = HookPoint::SessionClose;
            let session = Some(input.session);
            if self.selected(point, session, None, &json!({})) {
                expect_empty(
                    self.call(point, session, Input::SessionClose(w::Empty {}))
                        .await?,
                )?;
            }
            Ok(())
        })
    }

    fn native_headless_run<'a>(
        &'a self,
        input: NativeHeadlessRunInput,
    ) -> BoxFuture<'a, Result<Option<String>>> {
        Box::pin(async move {
            let point = HookPoint::HeadlessRun;
            let session = Some(input.session);
            if !self.selected(point, session, None, &input) {
                return Ok(None);
            }
            let (phase, finish) = match input.phase {
                HeadlessRunPhase::Start => (b::HeadlessPhase::Start, w::FinishReason::Unspecified),
                HeadlessRunPhase::End => (b::HeadlessPhase::End, w::FinishReason::Unspecified),
                HeadlessRunPhase::TurnEnded { finish } => (
                    b::HeadlessPhase::TurnEnded,
                    match finish {
                        FinishReason::Stop => w::FinishReason::Stop,
                        FinishReason::Length => w::FinishReason::Length,
                        FinishReason::ToolCalls => w::FinishReason::ToolCalls,
                        FinishReason::Cancelled => w::FinishReason::Cancelled,
                        FinishReason::Error => w::FinishReason::Error,
                    },
                ),
            };
            match self
                .call(
                    point,
                    session,
                    Input::Headless(b::HeadlessInput {
                        phase: phase as i32,
                        finish_reason: finish as i32,
                    }),
                )
                .await?
            {
                Some(Outcome::PendingLine(text)) => Ok(Some(text)),
                None => Ok(None),
                _ => Err(bad("unexpected run.headless outcome")),
            }
        })
    }

    fn native_session_restore<'a>(
        &'a self,
        input: NativeSessionRestoreInput,
    ) -> BoxFuture<'a, Result<Option<String>>> {
        Box::pin(async move {
            let point = HookPoint::SessionRestore;
            let session = Some(input.session);
            if !self.selected(point, session, None, &json!({})) {
                return Ok(None);
            }
            match self
                .call(point, session, Input::SessionRestore(w::Empty {}))
                .await?
            {
                Some(Outcome::RestoreText(text)) => Ok(Some(text)),
                None => Ok(None),
                _ => Err(bad("unexpected session.restore outcome")),
            }
        })
    }

    fn native_runtime_restored<'a>(&'a self) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let point = HookPoint::RuntimeRestored;
            if self.selected(point, None, None, &json!({})) {
                expect_empty(
                    self.call(point, None, Input::RuntimeRestored(w::Empty {}))
                        .await?,
                )?;
            }
            Ok(())
        })
    }
}

impl ScopedHook for Hook {
    fn observes(&self, admits: &dyn Fn(&str) -> bool) -> bool {
        ["event", "session.idle", "session.error"]
            .into_iter()
            .any(|point| admits(point) && !self.rows(point).is_empty())
    }

    fn observe(&self, envelope: &Envelope, admits: &dyn Fn(&str) -> bool) {
        let session = envelope.event.session();
        let kind = event_kind(&envelope.event);
        let lifecycle = match &envelope.event {
            Event::Error {
                session: Some(_), ..
            } => Some("session.error"),
            Event::MessageFinished {
                role: hya_native_v3_wire::domain::Role::Assistant,
                ..
            } => Some("session.idle"),
            _ => None,
        };
        for point in std::iter::once("event")
            .chain(lifecycle)
            .filter(|point| admits(point))
        {
            for row in self
                .rows(point)
                .iter()
                .filter(|row| row.matches(None, Some(kind)))
            {
                row.observe(self.handle, point, session, envelope);
            }
        }
    }

    fn invoke_declared<'a>(
        &'a self,
        session: Option<SessionId>,
        point: &'a str,
        input: Value,
    ) -> BoxFuture<'a, Result<Option<Value>>> {
        Box::pin(async move {
            let rows = self.rows(point);
            for row in rows {
                row.observe(self.handle, point, session, &input);
            }
            if !rows.is_empty() && rows.iter().all(|row| row.sink.is_some()) {
                return Ok(None);
            }
            let mut packet = Packet::new(b::InvokeDeclaredRequest {
                handle: self.handle,
                session: session.map(|session| session.to_string()),
                declared: None,
            });
            packet.message.declared = Some(b::DeclaredHookInput {
                point: point.into(),
                input: Some(attach(&mut packet, &input)?),
            });
            let response = self
                .rpc(hook::INVOKE_DECLARED, session, packet, None)
                .await?;
            response
                .message
                .output
                .as_ref()
                .map(|value| body(&response, value))
                .transpose()
        })
    }
}

impl Hook {
    async fn await_readiness(
        &self,
        session: Option<SessionId>,
        readiness_handle: u64,
    ) -> Result<()> {
        self.rpc(
            hook::AWAIT_READINESS,
            session,
            Packet::new(b::AwaitReadinessRequest {
                handle: self.handle,
                readiness_handle,
            }),
            None,
        )
        .await?;
        Ok(())
    }
}

fn expect_empty(outcome: Option<Outcome>) -> Result<()> {
    if outcome.is_some() {
        Err(bad("expected an empty hook outcome"))
    } else {
        Ok(())
    }
}

impl ChatParamsHook for Hook {
    fn patch_chat_params<'a, 'b>(
        &'a self,
        context: &'a ChatParamsContext,
        state: &'a mut ChatParamsState<'b>,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            for row in self
                .rows("chat.params")
                .iter()
                .filter(|row| row.matches(context.agent.as_ref().map(|a| a.as_str()), None))
            {
                if let Err(error) = self.patch_chat(row, context, state).await {
                    tracing::warn!(hook_id = self.id, %error, "native chat.params hook failed");
                }
            }
        })
    }
}

impl Hook {
    async fn patch_chat(
        &self,
        row: &Interest,
        context: &ChatParamsContext,
        state: &mut ChatParamsState<'_>,
    ) -> Result<()> {
        let params = state.project(row.history, &row.fields);
        if row.sink.is_some() {
            row.observe(
                self.handle,
                "chat.params",
                Some(context.session),
                &json!({
                    "root_session": context.root_session, "agent": context.agent,
                    "message": context.message, "params": params,
                }),
            );
            return Ok(());
        }
        let session = Some(context.session);
        let mut packet = self.intercept(HookPoint::ChatParams, session);
        packet.message.input = Some(Input::ChatParams(b::ChatParamsInput {
            root_session: context.root_session.to_string(),
            agent: context.agent.as_ref().map(ToString::to_string),
            message_id: context.message.to_string(),
            params: Some(attach(&mut packet, &params)?),
        }));
        let response = self.rpc(hook::INTERCEPT, session, packet, None).await?;
        match response.message.outcome.as_ref() {
            Some(Outcome::ChatParams(patch)) => {
                let patch: Value = body(&response, patch)?;
                if !patch.as_object().is_some_and(|object| {
                    object.keys().all(|key| {
                        CHAT_FIELDS.contains(&key.as_str())
                            && (row.fields.is_empty() || row.fields.contains(key))
                            && match key.as_str() {
                                "messages" => row.history != ChatParamsScope::ParamsOnly,
                                "tools" => row.history == ChatParamsScope::FullHistory,
                                _ => true,
                            }
                    })
                }) {
                    return Err(bad("chat.params patch includes an unprojected field"));
                }
                state.apply_patch(row.history, patch)
            }
            None => Ok(()),
            _ => Err(bad("unexpected chat.params outcome")),
        }
    }
}

struct ToolHook {
    hook: Arc<Hook>,
    interest: Interest,
}

impl HostHook for ToolHook {
    fn id(&self) -> &str {
        self.hook.id()
    }

    fn enqueue_before(&self, input: &NativeToolBeforeInput) -> bool {
        self.interest.observe(
            self.hook.handle,
            "tool.execute.before",
            Some(input.session),
            input,
        );
        true
    }

    fn enqueue_after(&self, input: &NativeToolAfterInput) -> bool {
        self.interest.observe(
            self.hook.handle,
            "tool.execute.after",
            Some(input.session),
            input,
        );
        true
    }

    fn before<'a>(
        &'a self,
        input: Arc<NativeToolBeforeInput>,
    ) -> BoxFuture<'a, Result<BeforeHookOutcome>> {
        Box::pin(async move {
            use b::tool_before_outcome::Decision::*;
            let point = HookPoint::ToolExecuteBefore;
            let session = Some(input.session);
            let mut packet = self.hook.intercept(point, session);
            packet.message.input = Some(Input::ToolBefore(b::ToolBeforeInput {
                message_id: input.message.to_string(),
                call: Some(tool_call(
                    &mut packet,
                    input.call,
                    &input.tool,
                    &input.input,
                )?),
            }));
            let response = self
                .hook
                .rpc(hook::INTERCEPT, session, packet, None)
                .await?;
            match response.message.outcome.as_ref() {
                Some(Outcome::ToolBefore(outcome)) => Ok(match &outcome.decision {
                    Some(Arguments(arguments)) => {
                        BeforeHookOutcome::Rewrite(body(&response, arguments)?)
                    }
                    Some(Veto(reason)) => BeforeHookOutcome::Veto(reason.clone()),
                    Some(Grant(grant)) => BeforeHookOutcome::Grant {
                        directory: grant
                            .directory
                            .clone()
                            .map(OsString::from_vec)
                            .map(Into::into),
                    },
                    None => BeforeHookOutcome::Continue,
                }),
                None => Ok(BeforeHookOutcome::Continue),
                _ => Err(bad("unexpected tool.execute.before outcome")),
            }
        })
    }

    fn after<'a>(
        &'a self,
        input: Arc<NativeToolAfterInput>,
    ) -> BoxFuture<'a, Result<Option<NativeToolResult>>> {
        Box::pin(async move {
            let point = HookPoint::ToolExecuteAfter;
            let session = Some(input.session);
            let mut packet = self.hook.intercept(point, session);
            packet.message.input = Some(Input::ToolAfter(b::ToolAfterInput {
                message_id: input.message.to_string(),
                call: Some(tool_call(
                    &mut packet,
                    input.call,
                    &input.tool,
                    &input.input,
                )?),
                result: Some(encode_result(&mut packet, &input.result)?),
                notices: input.notices,
                staging_token: 0,
            }));
            let stager = self.hook.host.engine()?.capture_event_stager(input.session);
            let staged = Arc::new(Mutex::new(Vec::new()));
            let stage = stager.as_ref().map(|_| {
                let staged = staged.clone();
                let collect: Arc<EventStager> = Arc::new(move |event, receipt| {
                    staged
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .push((event, receipt));
                    Ok(())
                });
                (
                    collect,
                    set_staging_token as fn(&mut b::InterceptRequest, u64),
                )
            });
            let response = self
                .hook
                .rpc(hook::INTERCEPT, session, packet, stage)
                .await?;
            let result = match response.message.outcome.as_ref() {
                Some(Outcome::ToolAfter(result)) => Some(decode_result(&response, result)?),
                None => None,
                _ => return Err(bad("unexpected tool.execute.after outcome")),
            };
            if let Some(stager) = stager {
                let offers = std::mem::take(
                    &mut *staged
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner),
                );
                for (event, receipt) in offers {
                    stager(event, receipt)?;
                }
            }
            Ok(result)
        })
    }
}

fn set_staging_token(request: &mut b::InterceptRequest, token: u64) {
    let Some(Input::ToolAfter(input)) = &mut request.input else {
        unreachable!()
    };
    input.staging_token = token;
}

fn tool_call<M>(
    packet: &mut Packet<M, Attachment>,
    call: hya_native_v3_wire::domain::ToolCallId,
    tool: &str,
    arguments: &Value,
) -> Result<w::ToolInvocation> {
    Ok(w::ToolInvocation {
        call_id: call.to_string(),
        tool: tool.into(),
        arguments: Some(attach(packet, arguments)?),
    })
}

fn encode_result<M>(
    packet: &mut Packet<M, Attachment>,
    result: &NativeToolResult,
) -> Result<w::ToolResult> {
    use w::tool_result::Outcome::*;
    let (outcome, time_millis) = match result {
        NativeToolResult::Ok { output, time_ms } => {
            (Output(attach(packet, output)?), Some(*time_ms))
        }
        NativeToolResult::Err { message } => (
            Error(w::OperationError {
                code: ffi::STATUS_UNKNOWN,
                message: message.clone(),
                detail: None,
            }),
            None,
        ),
    };
    Ok(w::ToolResult {
        outcome: Some(outcome),
        time_millis,
        notices: 0,
    })
}

fn decode_result<M>(
    packet: &Packet<M, Attachment>,
    result: &w::ToolResult,
) -> Result<NativeToolResult> {
    use w::tool_result::Outcome::*;
    match result.outcome.as_ref() {
        Some(Output(reference)) => Ok(NativeToolResult::Ok {
            output: body(packet, reference)?,
            time_ms: result.time_millis.unwrap_or_default(),
        }),
        Some(Error(error)) if error.code != ffi::STATUS_OK => Ok(NativeToolResult::Err {
            message: error.message.clone(),
        }),
        _ => Err(bad("invalid tool result outcome")),
    }
}
