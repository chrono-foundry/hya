//! `POST /send`: the one send path for other bundles. Mail goes out as the
//! scoped session (or as the harness, to a live member), with the
//! parent/child channels ensured on first use; an archived direct child is
//! revived through `hya/multi-agent`, which commits the mail with the
//! revival.

use std::sync::Arc;

use crate::mail::{ChannelKind, MailEndpoint, MailKind, mint_channel_id};
use crate::model::{
    BUNDLE_CHANNELS, ExtensionEvent, SubagentMode, TeamProjection, scope, team_projection,
};
use crate::team_reducer::ChannelsTeamReducer;
use async_trait::async_trait;
use hya_bundle::{ApiMethod, ApiScope};
use hya_proto::{AgentName, EventSeq, SessionId};
use hya_runtime_abi::{
    AppendBatch, ExtensionEventContext, HostError, HostRuntime, NativeApiEndpoint,
    NativeBundleApiHandler, NativeBundleApiReply, NativeBundleApiRequest, ProjectionReducer as _,
    SESSION_FENCE_CLAIMS,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::service::{
    AgentChannelsService, MailAuthOutcome, append_extension, authorize_channel_mail, mail_rejected,
};
use crate::team_contract;

/// One `/send` request.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SendRequest {
    /// Target handle (or `#channel`).
    pub to: String,
    /// Mail kind.
    #[serde(default)]
    pub kind: MailKind,
    /// Body.
    pub body: String,
    /// The user steers: pass a user stop of the target.
    #[serde(default)]
    pub user_steer: bool,
    /// A harness notice to a live member of the scoped session's team.
    #[serde(default)]
    pub harness: bool,
}

/// The channel events `from` and its direct child or parent `peer` need:
/// their DM pair and the parent's unit group with the child in it.
fn missing_channels(
    team: &TeamProjection,
    root: SessionId,
    from: &str,
    peer: &str,
) -> Vec<ExtensionEvent> {
    let (parent, child) = if scope::parent_path(peer) == Some(from) {
        (from, peer)
    } else if scope::parent_path(from) == Some(peer) {
        (peer, from)
    } else {
        return Vec::new();
    };
    if !team.roster.contains_key(child) && !team.archived.contains_key(child) {
        return Vec::new();
    }
    let pair = [parent.to_owned(), child.to_owned()];
    let mut events = Vec::new();
    let has_dm = team.channels.values().any(|channel| {
        channel.kind == ChannelKind::Dm
            && channel.members.len() == 2
            && pair.iter().all(|member| channel.members.contains(member))
    });
    if !has_dm {
        events.push(ExtensionEvent::ChannelCreated {
            session: root,
            channel: mint_channel_id(ChannelKind::Dm),
            kind: ChannelKind::Dm,
            unit: None,
            members: pair.to_vec(),
        });
    }
    let group = team.channels.iter().find(|(_, channel)| {
        channel.kind == ChannelKind::Group && channel.unit.as_deref() == Some(parent)
    });
    match group {
        Some((_, channel))
            if channel.members.contains(child) || !team.roster.contains_key(child) => {}
        Some((id, _)) => events.push(ExtensionEvent::ChannelCreated {
            session: root,
            channel: id.clone(),
            kind: ChannelKind::Group,
            unit: Some(parent.to_owned()),
            members: vec![child.to_owned()],
        }),
        None if team.roster.contains_key(child) => events.push(ExtensionEvent::ChannelCreated {
            session: root,
            channel: mint_channel_id(ChannelKind::Group),
            kind: ChannelKind::Group,
            unit: Some(parent.to_owned()),
            members: pair.to_vec(),
        }),
        None => {}
    }
    events
}

/// Fold the channel events [`missing_channels`] returned into `team`.
fn apply_created(team: &mut TeamProjection, events: &[ExtensionEvent]) {
    for event in events {
        if let ExtensionEvent::ChannelCreated {
            channel,
            kind,
            unit,
            members,
            ..
        } = event
        {
            let state = team.channels.entry(channel.clone()).or_default();
            state.kind = *kind;
            if unit.is_some() {
                state.unit.clone_from(unit);
            }
            state.members.extend(members.iter().cloned());
        }
    }
}

/// Decisions retried on a moved root log before `send` gives up.
const MAX_CONFLICTS: u32 = 16;

/// Send `request` as `from_session`.
///
/// The channels created on first use and the mail commit in one batch
/// expecting the root log unchanged since the decision; a `Conflict`
/// decides again, up to [`MAX_CONFLICTS`] times.
///
/// # Errors
/// Authorization refusals ([`HostError::InvalidInput`]), a refused revival,
/// or store failures.
pub async fn send(
    host: &dyn HostRuntime,
    from_session: SessionId,
    request: SendRequest,
) -> Result<Value, HostError> {
    let root = AgentChannelsService::team_root(host, from_session).await?;
    if request.harness {
        return notice(host, root, &request.to, request.body).await;
    }
    let mut revived = false;
    let mut conflicts = 0;
    loop {
        match attempt(host, root, from_session, &request, revived).await {
            Ok(Attempt::Sent(reply)) => return Ok(reply),
            Ok(Attempt::Revived) => revived = true,
            Ok(Attempt::Refused(error)) => return Err(error),
            // The team's own writes (registrations, activity) move the root
            // log while members start; decide again on the new log.
            Err(HostError::Conflict(_)) if conflicts < MAX_CONFLICTS => conflicts += 1,
            Err(error) => return Err(error),
        }
    }
}

enum Attempt {
    Sent(Value),
    /// The peer was live again before its revival; decide again on the new log.
    Revived,
    /// `hya/multi-agent` refused the revival; not a moved log to retry.
    Refused(HostError),
}

async fn attempt(
    host: &dyn HostRuntime,
    root: SessionId,
    from_session: SessionId,
    request: &SendRequest,
    revived: bool,
) -> Result<Attempt, HostError> {
    let projection = host.session_store().read_projection(root).await?;
    let seq = EventSeq(projection.last_seq);
    let mut team = team_projection(&projection)?;
    // The commit would copy a projection still held here.
    drop(projection);
    let Some(from) = team
        .roster
        .values()
        .find(|entry| entry.session == from_session)
        .map(|entry| entry.handle.clone())
    else {
        // Registers the lead on first use (its mail is then decided on the
        // log that has it) or refuses a session without a handle.
        AgentChannelsService::resolve_handle(host, root, from_session).await?;
        return Err(HostError::Conflict("the team lead was registered".into()));
    };
    let (events, reply) = match decide(host, root, from_session, &from, &mut team, request, &[])
        .await?
    {
        Decision::Mail { events, reply } => (events, reply),
        // The revival commits this mail in its own batch.
        Decision::Revive { target, channel } if !revived => {
            return Ok(
                match team_contract::revive(host, from_session, &target, &channel, request).await {
                    Ok(Some(sent)) => Attempt::Sent(sent),
                    Ok(None) => Attempt::Revived,
                    Err(error) => Attempt::Refused(error),
                },
            );
        }
        Decision::Revive { target, .. } => {
            return Err(HostError::Internal(format!(
                "`{target}` is still archived after its revival"
            )));
        }
    };
    host.session_store()
        .append_batch(AppendBatch {
            expect: vec![(root, seq)],
            events: events
                .into_iter()
                .map(|event| (root, event.into_event()))
                .collect(),
            ..AppendBatch::default()
        })
        .await?;
    Ok(Attempt::Sent(reply))
}

/// What one mail decision produced.
enum Decision {
    /// The events that send it (channels created on first use, then the
    /// mail) and the receipt.
    Mail {
        events: Vec<ExtensionEvent>,
        reply: Value,
    },
    /// The DM peer `target` is an archived direct child to revive first.
    Revive { target: String, channel: String },
}

/// Decide `request` from `from` on `team`, folding the channels it creates
/// into `team` so a later decision on the same state sees them. Sessions in
/// `fenced` take their fences in the caller's batch.
async fn decide(
    host: &dyn HostRuntime,
    root: SessionId,
    from_session: SessionId,
    from: &str,
    team: &mut TeamProjection,
    request: &SendRequest,
    fenced: &[SessionId],
) -> Result<Decision, HostError> {
    let mut events = Vec::new();
    let channel = match MailEndpoint::parse(&request.to) {
        MailEndpoint::Channel(channel) => channel.trim().to_owned(),
        MailEndpoint::Handle(handle) => {
            let peer = match handle.trim() {
                "" | "^" | "^parent" => scope::parent_path(from)
                    .unwrap_or(scope::ROOT_HANDLE)
                    .to_owned(),
                other => other.to_owned(),
            };
            events = missing_channels(team, root, from, &peer);
            apply_created(team, &events);
            team.resolve_dm(from, &handle).ok_or_else(|| {
                mail_rejected(
                    from,
                    &format!("direct:{handle}"),
                    "no DM channel with that target; run `list_channel` to see your channels",
                )
            })?
        }
    };
    if !request.user_steer
        && let Some(peer) = team
            .channels
            .get(&channel)
            .filter(|state| state.kind == ChannelKind::Dm && state.members.contains(from))
            .and_then(|state| state.members.iter().find(|member| *member != from))
        && peer
            .strip_prefix(from)
            .is_some_and(|rest| rest.starts_with(scope::PATH_SEPARATOR))
        && team_contract::stopped_by_user(host, root, peer)?
    {
        return Err(HostError::InvalidInput(format!(
            "the user stopped `{peer}`; it stays stopped until the user prompts or steers it. Do not try to restart it: tell the user what you need from it instead"
        )));
    }
    let policy = team_contract::policy(host, from_session)?;
    let (kind, recipients) = match authorize_channel_mail(
        host,
        root,
        team,
        from,
        &channel,
        request.kind,
        policy,
        fenced,
    )
    .await?
    {
        MailAuthOutcome::Allowed { kind, recipients } => (kind, recipients),
        MailAuthOutcome::ReviveDirectChild { target } => {
            return Ok(Decision::Revive { target, channel });
        }
    };
    let to = MailEndpoint::Channel(channel);
    events.push(ExtensionEvent::MailSent {
        session: root,
        from: from.to_owned(),
        to: to.clone(),
        kind,
        body: request.body.clone(),
    });
    Ok(Decision::Mail {
        events,
        reply: json!({ "from": from, "to": to, "recipients": recipients }),
    })
}

/// One `/send/prepare` request: `mails` decided in order as the scoped
/// session, on the state the `pending` members the caller registers (and
/// fences) in the same batch fold to, with them counted fenced.
#[derive(Clone, Debug, Deserialize)]
pub struct PrepareRequest {
    /// Members the caller's batch registers.
    #[serde(default)]
    pub pending: Vec<PendingMember>,
    /// The mails, decided in order on one state.
    pub mails: Vec<SendRequest>,
}

/// A member the caller's batch registers (or revives).
#[derive(Clone, Debug, Deserialize)]
pub struct PendingMember {
    /// Canonical handle path.
    pub handle: String,
    /// Member session.
    pub session: SessionId,
    /// Agent it runs.
    #[serde(default)]
    pub agent_type: AgentName,
    /// How it is scheduled.
    #[serde(default)]
    pub mode: SubagentMode,
}

impl PendingMember {
    /// The `agent_registered` its batch commits on `root`'s log.
    fn registration(&self, root: SessionId) -> hya_proto::Event {
        ExtensionEvent::AgentRegistered {
            session: root,
            agent_session: self.session,
            handle: scope::leaf(&self.handle).to_owned(),
            parent: scope::parent_path(&self.handle).map(str::to_owned),
            agent_type: self.agent_type.clone(),
            mode: self.mode,
        }
        .into_event()
    }
}

/// Decide `request` as `from_session` without committing: the reply is
/// `{events, expect, replies}`, the root-log events that send every mail,
/// the root sequence they were decided on, and each mail's `/send` reply.
/// The caller commits them in its own `append_batch` with that
/// expectation, so its facts and the mail land together or not at all.
///
/// # Errors
/// As [`send`]; a mail to an archived member is refused (no revival).
pub async fn prepare(
    host: &dyn HostRuntime,
    from_session: SessionId,
    request: PrepareRequest,
) -> Result<Value, HostError> {
    let root = AgentChannelsService::team_root(host, from_session).await?;
    let projection = host.session_store().read_projection(root).await?;
    // Decide on the state the caller's registrations fold to: a revived
    // member is back on the roster and in its unit group.
    let mut team = if request.pending.is_empty() {
        team_projection(&projection)?
    } else {
        let mut state = projection.extensions.get(BUNDLE_CHANNELS).cloned();
        let state = state.get_or_insert_with(|| ChannelsTeamReducer.initial_state());
        for member in &request.pending {
            let hya_proto::Event::Extension {
                session,
                bundle,
                kind,
                payload,
            } = member.registration(root)
            else {
                unreachable!("a registration is an extension event")
            };
            ChannelsTeamReducer.apply(
                state,
                &ExtensionEventContext {
                    session,
                    seq: EventSeq(projection.last_seq),
                    ts_millis: 0,
                    bundle,
                    kind,
                    payload,
                },
            )?;
        }
        TeamProjection::from_state(Some(state))?
    };
    let fenced: Vec<SessionId> = request.pending.iter().map(|entry| entry.session).collect();
    // The lead's own registration may be in the caller's batch: nothing is
    // written here.
    let from = match team
        .roster
        .values()
        .find(|entry| entry.session == from_session)
    {
        Some(entry) => entry.handle.clone(),
        None if from_session == root => scope::ROOT_HANDLE.to_owned(),
        None => {
            return Err(HostError::InvalidInput(
                "the sender has no team handle".into(),
            ));
        }
    };
    let mut events = Vec::new();
    let mut replies = Vec::with_capacity(request.mails.len());
    for mail in &request.mails {
        if mail.harness {
            return Err(HostError::InvalidInput(
                "a harness notice cannot be prepared".into(),
            ));
        }
        match decide(host, root, from_session, &from, &mut team, mail, &fenced).await? {
            Decision::Mail {
                events: decided,
                reply,
            } => {
                events.extend(decided);
                replies.push(reply);
            }
            Decision::Revive { target, .. } => {
                return Err(mail_rejected(
                    &from,
                    &format!("direct:{target}"),
                    "a prepared mail cannot revive an archived member",
                ));
            }
        }
    }
    let events = events
        .into_iter()
        .map(|event| serde_json::to_value(event.into_event()))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| HostError::Internal(error.to_string()))?;
    Ok(json!({
        "events": events,
        "expect": [[root, projection.last_seq]],
        "replies": replies,
    }))
}

/// A harness notice to the live resident member `handle` of `root`'s team.
async fn notice(
    host: &dyn HostRuntime,
    root: SessionId,
    handle: &str,
    body: String,
) -> Result<Value, HostError> {
    let team = team_projection(&*host.session_store().read_projection(root).await?)?;
    let reject =
        |reason: String| mail_rejected(scope::HARNESS_HANDLE, &format!("direct:{handle}"), &reason);
    let entry = team
        .roster
        .get(handle)
        .ok_or_else(|| reject(format!("unknown mail target `{handle}`")))?;
    let claimed = host
        .bundle_storage()
        .read_claim(SESSION_FENCE_CLAIMS, &entry.session.to_string())
        .await?
        .is_some();
    if entry.session == root
        || entry.mode != SubagentMode::Resident
        || !entry.accepts_mail()
        || !claimed
    {
        return Err(reject(format!(
            "mail target `{handle}` is not a live resident member"
        )));
    }
    let to = MailEndpoint::Handle(handle.to_owned());
    append_extension(
        host,
        root,
        ExtensionEvent::MailSent {
            session: root,
            from: scope::HARNESS_HANDLE.to_owned(),
            to: to.clone(),
            kind: MailKind::Message,
            body,
        },
        None,
    )
    .await?;
    Ok(json!({ "from": scope::HARNESS_HANDLE, "to": to, "recipients": 1 }))
}

/// `POST /send` over [`send`].
pub struct SendApiHandler {
    service: Arc<AgentChannelsService>,
    endpoints: Vec<NativeApiEndpoint>,
}

impl SendApiHandler {
    /// The handler over `service`'s host.
    #[must_use]
    pub fn new(service: Arc<AgentChannelsService>) -> Self {
        Self {
            service,
            endpoints: vec![
                NativeApiEndpoint {
                    id: "channels.send".to_owned(),
                    method: ApiMethod::Post,
                    scope: ApiScope::Session,
                    path: "/send".to_owned(),
                    description: "Send mail as the session (`{to, kind, body, user_steer}`) or a harness notice (`{to, body, harness: true}`).".to_owned(),
                },
                NativeApiEndpoint {
                    id: "channels.send.prepare".to_owned(),
                    method: ApiMethod::Post,
                    scope: ApiScope::Session,
                    path: crate::contract::SEND_PREPARE_PATH.to_owned(),
                    description: "Decide mail as the session without sending it (`{pending, mails}`); reply `{events, expect}` for the caller's own batch.".to_owned(),
                },
            ],
        }
    }
}

fn reply(status: u16, code: &str, message: String) -> NativeBundleApiReply {
    NativeBundleApiReply {
        status,
        body: json!({ "error": { "code": code, "message": message } }),
    }
}

#[async_trait]
impl NativeBundleApiHandler for SendApiHandler {
    fn id(&self) -> &str {
        "agent-channels-send"
    }

    fn endpoints(&self) -> &[NativeApiEndpoint] {
        &self.endpoints
    }

    async fn handle(
        &self,
        request: NativeBundleApiRequest,
    ) -> Result<NativeBundleApiReply, HostError> {
        let Some(session) = request.session else {
            return Ok(reply(
                400,
                "invalid_argument",
                "a session scope is required".into(),
            ));
        };
        let host = self.service.runtime()?;
        let result = if request.path == crate::contract::SEND_PREPARE_PATH {
            match serde_json::from_value::<PrepareRequest>(request.body) {
                Ok(body) => prepare(host.as_ref(), session, body).await,
                Err(error) => return Ok(reply(400, "invalid_argument", error.to_string())),
            }
        } else {
            match serde_json::from_value::<SendRequest>(request.body) {
                Ok(body) => send(host.as_ref(), session, body).await,
                Err(error) => return Ok(reply(400, "invalid_argument", error.to_string())),
            }
        };
        Ok(match result {
            Ok(body) => NativeBundleApiReply { status: 200, body },
            Err(HostError::InvalidInput(message) | HostError::PermissionDenied(message)) => {
                reply(400, "invalid_argument", message)
            }
            Err(HostError::NotFound(message)) => reply(404, "not_found", message),
            Err(HostError::Conflict(message) | HostError::StaleClaim(message)) => {
                reply(409, "failed_precondition", message)
            }
            Err(HostError::Unavailable(message)) => reply(503, "unavailable", message),
            Err(error) => reply(500, "internal", error.to_string()),
        })
    }
}
