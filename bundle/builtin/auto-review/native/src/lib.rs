//! `hya/auto-review`: the `auto` permission mode.
//!
//! The host sends every approval request of a session in this mode to the
//! `permission.approve` hook. The hook routes it deterministically
//! (`hya_auto_review_core::route`); calls that need judgment go to a reviewer
//! model, and code computes the outcome from the model's assessment. Each
//! settled review is journaled as an `auto-review/review_recorded` extension
//! event; the reducer folds those events into the per-turn circuit breaker.

use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

use hya_auto_review_core::assess::{Decision, ReviewRequest, Verdict};
use hya_auto_review_core::breaker::{Breaker, BreakerInput};
use hya_auto_review_core::prompt::{self, Budgets, PRIMARY_EFFECT, ReviewInput};
use hya_auto_review_core::{FileRead, PlannedAction, Route, RouteContext, feedback, route, screen};
use hya_bundle_native_v3::{bundle_config, decode_path};
use hya_bus::conversion::{decode_body, json as attach_json};
use hya_bus::dispatch::bundle::{hook, reducer as reducer_api};
use hya_bus::dispatch::host::{model_caller, session_store, turn_runner};
use hya_bus::reducer::Reducers;
use hya_bus::wire::{self as w, bundle as b, handshake as hs, host as h};
use hya_bus::{
    AttachmentData, BundleAuthor, CallContext, CallError, ModelRef, Packet, Router, SessionId,
};
use serde::Deserialize;
use serde_json::{Value, json};

mod reads;
mod reducer;
mod transcript;

pub use reducer::{AutoReviewReducer, AutoReviewState};

/// Bundle id.
pub const BUNDLE_ID: &str = "hya/auto-review";
/// Local id of the permission mode this bundle implements.
pub const MODE: &str = "auto";
/// Extension event kind for one settled routing or review.
pub const REVIEW_RECORDED: &str = "review_recorded";

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(90);
const MAX_ATTEMPTS: u32 = 3;
const MAX_OUTPUT_TOKENS: u32 = 4_096;
const MAX_SYMLINK_HOPS: usize = 40;
/// Effort labels the host accepts, aliases included
/// (`hya_model::ReasoningEffort::parse`).
const EFFORTS: [&str; 13] = [
    "none",
    "off",
    "minimal",
    "low",
    "medium",
    "med",
    "high",
    "xhigh",
    "max",
    "ultra",
    "persistent",
    "persist",
    "presist",
];
const UNRESOLVABLE_PATH: &str = "auto review could not resolve this target path safely (for example, \
a symlink loop or unreadable directory), so it was rejected.";

struct AutoReview {
    reducers: Reducers<AutoReviewReducer>,
}

/// Effective configuration from `[bundles."hya/auto-review"]`.
#[derive(Default, Deserialize)]
#[serde(default)]
struct Config {
    model: Option<String>,
    reasoning: Option<String>,
    timeout_secs: Option<u64>,
    trusted_destinations: Vec<String>,
}

impl Config {
    async fn load(cx: &CallContext<'_>) -> Result<Self, &'static str> {
        let value = bundle_config(cx, BUNDLE_ID)
            .await
            .map_err(|_| "cannot read auto settings")?;
        if value.is_null() {
            return Ok(Self::default());
        }
        let config: Self =
            serde_json::from_value(value).map_err(|_| "invalid auto settings in config.toml")?;
        if config.timeout_secs == Some(0) {
            return Err("timeout_secs must be positive");
        }
        Ok(config)
    }

    /// The configured `model`, split into its id and `#effort` suffix.
    fn pinned(&self) -> Option<(&str, Option<&str>)> {
        let id = self.model.as_deref()?.trim();
        Some(match id.split_once('#') {
            Some((base, suffix)) => (base, Some(suffix)),
            None => (id, None),
        })
    }

    // An invalid explicit choice must not send the transcript to another provider.
    fn reviewer(&self, session: Option<&ModelRef>) -> Result<Option<ModelRef>, &'static str> {
        if let Some((id, _)) = self.pinned() {
            if !id
                .split_once('/')
                .is_some_and(|(provider, name)| !provider.is_empty() && !name.is_empty())
                || id.chars().any(|c| c.is_whitespace() || c.is_control())
            {
                return Err("reviewer must be provider/model or provider/model#effort");
            }
            return Ok(Some(ModelRef::new(id)));
        }
        // A cleared session model inherits the normal host default. The effort
        // of the main model never applies to its reviews.
        Ok(session.map(|m| {
            let id = m.as_str();
            ModelRef::new(id.split_once('#').map_or(id, |(base, _)| base))
        }))
    }

    /// The effort the user chose for every reviewer call, or `None` to let
    /// each stage choose. As elsewhere in Hya, the model's `#effort` suffix
    /// outranks `reasoning`, and `#default` counts as no suffix.
    fn effort(&self) -> Result<Option<String>, &'static str> {
        let suffix = self.pinned().and_then(|(_, suffix)| suffix);
        let Some(label) = suffix
            .filter(|label| !label.eq_ignore_ascii_case("default"))
            .or(self.reasoning.as_deref())
        else {
            return Ok(None);
        };
        let label = label.trim().to_ascii_lowercase();
        if !EFFORTS.contains(&label.as_str()) {
            return Err("unknown reasoning effort for the reviewer");
        }
        Ok(Some(label))
    }
}

impl BundleAuthor for AutoReview {
    fn new() -> Self {
        Self {
            reducers: Reducers::new(AutoReviewReducer),
        }
    }

    fn describe(&self) -> hs::DescribeResponse {
        use hs::registration::Descriptor;
        hs::DescribeResponse {
            concurrency: hs::Concurrency::Concurrent as i32,
            requires: [
                ("SessionStore", 1),
                ("TurnRunner", 1),
                ("ModelCaller", 1),
                ("CatalogReader", 3),
            ]
            .map(|(name, min_revision)| hs::InterfaceRequirement {
                interface: format!("hya.native.v3.host.{name}"),
                min_revision,
                min_host_release: None,
            })
            .into(),
            registrations: vec![
                hs::Registration {
                    handle: 1,
                    interface_id: hook::ID,
                    descriptor: Some(Descriptor::Hook(b::HookRegistration {
                        interests: vec![b::HookInterest {
                            point: b::HookPoint::PermissionApprove as i32,
                            mode: b::HookMode::Intercept as i32,
                            ..Default::default()
                        }],
                        ..Default::default()
                    })),
                },
                hs::Registration {
                    handle: 2,
                    interface_id: reducer_api::ID,
                    descriptor: Some(Descriptor::Reducer(b::ReducerRegistration {
                        owner_bundle: BUNDLE_ID.into(),
                        schema_version: 1,
                        observed_bundles: Vec::new(),
                    })),
                },
            ],
            ..Default::default()
        }
    }

    fn route(router: &mut Router<Self>) {
        hya_bus::register_interface!(router, hook);
        Reducers::register(router, |bundle| &bundle.reducers);
    }
}

impl hook::Handler<CallContext<'_>, AttachmentData> for AutoReview {
    async fn intercept(
        &self,
        cx: &CallContext<'_>,
        request: Packet<b::InterceptRequest, AttachmentData>,
    ) -> Result<Packet<b::InterceptResponse, AttachmentData>, CallError> {
        let mut reply = Packet::default();
        let Some(b::intercept_request::Input::PermissionApprove(input)) = &request.message.input
        else {
            return Ok(reply);
        };
        if input.mode != MODE && input.mode != format!("{BUNDLE_ID}/{MODE}") {
            return Ok(reply);
        }
        let Some(session) = request
            .message
            .session
            .as_deref()
            .and_then(|s| s.parse::<SessionId>().ok())
        else {
            return Ok(reply);
        };
        let action = planned_action(&request, input.permission.as_ref())?;
        let reads = input
            .permission
            .as_ref()
            .and_then(|ask| ask.command_reads.as_ref());
        let outcome = review(cx, session, &action, reads).await;
        reply.message.decision_scope = b::DecisionScope::Call as i32;
        reply.message.outcome = outcome.map(|(decision, feedback)| {
            b::intercept_response::Outcome::PermissionApprove(w::PermissionOutcome {
                expires_after: None,
                decision: decision as i32,
                feedback,
            })
        });
        Ok(reply)
    }
}

/// Select the full questionnaire and its initial effort. After a referral
/// or failed attempt, every detailed assessment requests high effort. An
/// effort set by the user replaces all of these.
fn detail_policy(
    required: &[hya_auto_review_core::Category],
    screening: bool,
) -> (&'static str, &'static str) {
    use hya_auto_review_core::Category::{Credential, Destructive, Egress};
    match required {
        [] if screening => (screen::LEAN_POLICY, "high"),
        [Credential | Destructive] => (screen::LOCAL_POLICY, "low"),
        [Egress]
        | [
            Credential | Destructive | Egress,
            Credential | Destructive | Egress,
        ] => (screen::LOCAL_POLICY, "none"),
        _ => (screen::POLICY, "high"),
    }
}

/// Route and, when needed, review one action. `None` abstains, which sends
/// the request to a person (or rejects it in headless runs).
async fn review(
    cx: &CallContext<'_>,
    session: SessionId,
    original: &PlannedAction,
    command_reads: Option<&b::CommandReads>,
) -> Option<(w::PermissionDecision, Option<String>)> {
    use w::PermissionDecision::{AllowOnce, Reject};
    let started = Instant::now();
    let workdir = session_workdir(cx, session).await;
    let (mut action, resolution_failed) = canonicalize_action(original, workdir.as_deref());
    if let (Some(reads), Some(workdir)) = (command_reads, &workdir) {
        action.reads = files_read(reads.clone(), &action, workdir).await;
    }
    let action = &action;
    let (Ok((turn_key, transcript)), Ok((state, session_model))) = (
        transcript::read(cx, session).await,
        reducer::read(cx, session).await,
    ) else {
        let reason = "cannot read the session evidence for auto review";
        append(
            cx,
            session,
            json!({"route":"deny","rule":"unavailable_session","tool":action.tool}),
        )
        .await;
        return Some((Reject, Some(feedback::failed(reason))));
    };
    let mut breaker = state.breaker_for(&turn_key);
    let mut record = json!({
        "turn_key": turn_key,
        "tool": action.tool,
        "action": action.action,
        "resource": clip(&action.resource, 512),
        "resource_kind": action.resource_kind,
        "path": action.path,
    });
    if breaker.tripped.is_some() {
        record["route"] = json!("deny");
        record["rule"] = json!("turn_interrupted");
        append(cx, session, record).await;
        return Some((Reject, Some(feedback::TURN_INTERRUPTED.to_owned())));
    }
    // Only the executing host knows the active profile, layer provenance
    // and environment overrides, especially when routing to a daemon.
    let Some(guarded_roots) = cx
        .host()
        .runtime_context()
        .await
        .ok()
        .and_then(guarded_roots)
    else {
        record["route"] = json!("deny");
        record["rule"] = json!("unavailable_config_path");
        append(cx, session, record).await;
        return Some((
            Reject,
            Some(feedback::failed(
                "cannot locate the active Hya configuration",
            )),
        ));
    };
    let cx_route = RouteContext {
        workdir: workdir.clone(),
        resolved_roots: closed_to_reads(&guarded_roots),
        guarded_roots,
    };
    let required = match route_canonicalized(original, action, &cx_route, resolution_failed) {
        Route::Deny(text) => {
            record["route"] = json!("deny");
            append(cx, session, record).await;
            return Some((Reject, Some(text)));
        }
        Route::HumanOnly(reason) => {
            record["route"] = json!("human_only");
            record["rationale"] = json!(reason);
            append(cx, session, record).await;
            return None;
        }
        Route::FastAllow(rule) => {
            record["route"] = json!("fast_path");
            record["rule"] = json!(rule);
            append(cx, session, record).await;
            return Some((AllowOnce, None));
        }
        Route::Review(required) => required,
    };

    record["route"] = json!("review");
    record["required"] = json!(required);
    let settings = Config::load(cx).await.and_then(|config| {
        let model = config.reviewer(session_model.as_ref())?;
        let effort = config.effort()?;
        Ok((config, model, effort))
    });
    let (config, model, chosen_effort) = match settings {
        Ok(settings) => settings,
        Err(reason) => {
            record["verdict"] = json!("fail");
            record["rule"] = json!("invalid_config");
            settle(cx, session, &mut breaker, BreakerInput::Failed, &mut record).await;
            append(cx, session, record).await;
            return Some((Reject, Some(feedback::failed(reason))));
        }
    };
    let workdir_text = workdir.as_ref().map(|p| p.display().to_string());
    let rendered = prompt::render(
        &ReviewInput {
            action: Some(action),
            transcript: &transcript,
            workdir: workdir_text.as_deref(),
            trusted_destinations: &config.trusted_destinations,
            required: &required,
        },
        Budgets::default(),
    );
    let Ok(rendered) = rendered else {
        record["verdict"] = json!("fail");
        record["rule"] = json!("action_too_large");
        settle(cx, session, &mut breaker, BreakerInput::Failed, &mut record).await;
        append(cx, session, record).await;
        return Some((
            Reject,
            Some(hya_auto_review_core::route::TOO_LARGE.to_owned()),
        ));
    };
    let request = ReviewRequest {
        effects: vec![PRIMARY_EFFECT.to_owned()],
        required: required.clone(),
        refs: rendered.refs.clone(),
        destination_trusted: hya_auto_review_core::route::names_trusted_destination(
            action,
            &config.trusted_destinations,
        ),
    };
    let screening = screen::eligible(&transcript, &required, Budgets::default());
    let (policy, initial_effort) = detail_policy(&required, screening);
    let full_prompt = screen::phase_message(&rendered.prompt, false, screening);
    let deadline = config
        .timeout_secs
        .map(Duration::from_secs)
        .unwrap_or(DEFAULT_TIMEOUT);
    let mut usage = Usage::default();
    let mut attempts = 0;
    if screening {
        record["screen"] = json!("pending");
    }
    let result = tokio::time::timeout(deadline, async {
        let mut last = Decision {
            verdict: Verdict::Fail,
            rule: "no_attempt".into(),
            risk: None,
            authorization: Default::default(),
            dropped_refs: Vec::new(),
            rationale: String::new(),
        };
        let mut repair_detail = false;
        while attempts < MAX_ATTEMPTS {
            attempts += 1;
            let quick = screening && attempts == 1;
            let (effort, text) = if quick {
                (
                    "none",
                    screen::phase_message(&rendered.prompt, true, screening),
                )
            } else {
                (
                    if attempts == 1 {
                        initial_effort
                    } else {
                        "high"
                    },
                    if repair_detail {
                        screen::retry_message(&full_prompt, &request.refs)
                    } else {
                        full_prompt.clone()
                    },
                )
            };
            match complete(
                cx,
                model.as_ref(),
                chosen_effort.as_deref().unwrap_or(effort),
                if quick { screen::QUICK } else { policy },
                text,
            )
            .await
            {
                Ok((text, call_usage)) => {
                    usage.add(&call_usage);
                    if quick {
                        if let Some(decision) = screen::certificate(&text, &request) {
                            record["screen"] = json!("certified");
                            return decision;
                        }
                        record["screen"] = if text.trim() == "YES" {
                            json!("referred")
                        } else {
                            json!("malformed")
                        };
                        // Referral is not a denial or a retry. The full call still consumes
                        // an attempt and runs inside this same deadline.
                        continue;
                    }
                    last = screen::detail(&text, &request);
                    if last.verdict != Verdict::Fail {
                        return last;
                    }
                    repair_detail = true;
                }
                Err(err) => {
                    if quick {
                        record["screen"] = json!("unavailable");
                    }
                    last.rationale = format!("model call failed: {}", err.message);
                }
            }
            if attempts < MAX_ATTEMPTS {
                tokio::time::sleep(Duration::from_millis(200 << attempts)).await;
            }
        }
        last
    })
    .await;
    record["attempts"] = json!(attempts);
    record["usage"] = usage.to_json();
    let (decision, outcome) = match result {
        Err(_) => {
            record["verdict"] = json!("fail");
            record["rule"] = json!("timeout");
            (
                BreakerInput::Failed,
                (Reject, Some(feedback::TIMED_OUT.to_owned())),
            )
        }
        Ok(decision) => {
            record["decision"] = serde_json::to_value(&decision).unwrap_or(Value::Null);
            record["verdict"] = json!(match decision.verdict {
                Verdict::Allow => "allow",
                Verdict::Deny => "deny",
                Verdict::Fail => "fail",
            });
            match decision.verdict {
                Verdict::Allow => (BreakerInput::Allowed, (AllowOnce, None)),
                Verdict::Deny => (
                    BreakerInput::Denied,
                    (Reject, Some(feedback::denied(&decision))),
                ),
                Verdict::Fail => (
                    BreakerInput::Failed,
                    (Reject, Some(feedback::failed(&decision.rationale))),
                ),
            }
        }
    };
    record["latency_ms"] = json!(started.elapsed().as_millis() as u64);
    settle(cx, session, &mut breaker, decision, &mut record).await;
    append(cx, session, record).await;
    Some(outcome)
}

/// Fold the attempt into the breaker; on a trip, interrupt the turn.
async fn settle(
    cx: &CallContext<'_>,
    session: SessionId,
    breaker: &mut Breaker,
    input: BreakerInput,
    record: &mut Value,
) {
    record["breaker_input"] = json!(input);
    if let Some(trip) = breaker.apply(input) {
        let reason = feedback::interrupted(trip);
        record["trip"] = json!(trip);
        tracing::warn!(%session, %reason, "auto review interrupting turn");
        let _ = cx
            .host()
            .call(
                turn_runner::CANCEL_TURN,
                Packet::new(h::CancelTurnRequest {
                    session: session.to_string(),
                    reason: Some(reason),
                    turn_id: None,
                }),
            )
            .await;
    }
}

async fn append(cx: &CallContext<'_>, session: SessionId, payload: Value) {
    let mut packet = Packet::new(h::AppendExtensionEventRequest {
        session: session.to_string(),
        bundle: BUNDLE_ID.into(),
        kind: REVIEW_RECORDED.into(),
        payload: None,
        fence: None,
    });
    let Ok(body) = attach_json(&mut packet, &payload) else {
        return;
    };
    packet.message.payload = Some(body);
    if let Err(err) = cx
        .host()
        .call(session_store::APPEND_EXTENSION_EVENT, packet)
        .await
    {
        tracing::warn!(%session, error = %err.message, "auto review record not journaled");
    }
}

#[derive(Default)]
struct Usage {
    input: u64,
    output: u64,
    reasoning: u64,
    cache_read: u64,
    calls: u64,
}

impl Usage {
    fn add(&mut self, usage: &Option<w::TokenUsage>) {
        self.calls += 1;
        if let Some(u) = usage {
            self.input += u.input;
            self.output += u.output;
            self.reasoning += u.reasoning;
            self.cache_read += u.cache_read;
        }
    }

    fn to_json(&self) -> Value {
        json!({
            "calls": self.calls,
            "input": self.input,
            "output": self.output,
            "reasoning": self.reasoning,
            "cache_read": self.cache_read,
        })
    }
}

async fn complete(
    cx: &CallContext<'_>,
    model: Option<&ModelRef>,
    effort: &str,
    policy: &str,
    prompt_text: String,
) -> Result<(String, Option<w::TokenUsage>), CallError> {
    let mut request = hya_bundle_native_v3::session::model_prompt(
        model,
        Some(policy.to_owned()),
        prompt_text,
        MAX_OUTPUT_TOKENS,
        w::UsagePurpose::Unspecified,
    )?;
    request.message.reasoning_effort = Some(effort.to_owned());
    let reply = cx.host().call(model_caller::COMPLETE, request).await?;
    let text = match &reply.message.text_body {
        Some(reference) => {
            String::from_utf8_lossy(&reply.attachment(reference)?.bytes).into_owned()
        }
        None => reply.message.text.clone(),
    };
    Ok((text, reply.message.usage))
}

fn planned_action(
    request: &Packet<b::InterceptRequest, AttachmentData>,
    ask: Option<&b::PermissionAskInput>,
) -> Result<PlannedAction, CallError> {
    let Some(ask) = ask else {
        return Ok(PlannedAction {
            truncated: true,
            ..Default::default()
        });
    };
    let resource = ask.resource.clone().unwrap_or_default();
    let call = ask.call.clone().unwrap_or_default();
    let arguments = match &call.arguments {
        Some(_) => decode_body::<_, Value>(request, &call.arguments)?,
        None => None,
    };
    Ok(PlannedAction {
        tool: call.tool,
        action: ask
            .action
            .as_ref()
            .map(|a| a.name.to_ascii_lowercase())
            .unwrap_or_default(),
        resource_kind: resource.kind.to_ascii_lowercase(),
        resource: resource.identifier.unwrap_or_default(),
        path: resource
            .path
            .map(|bytes| decode_path(bytes).display().to_string()),
        arguments,
        truncated: ask.tool_input_truncated,
        reads: None,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResolveError {
    Loop,
    Other,
}

/// Extract the candidate file path using the same fallback order as
/// `hya_auto_review_core::route::route`.
fn candidate_path(action: &PlannedAction) -> Option<&str> {
    action
        .path
        .as_deref()
        .filter(|p| !p.is_empty())
        .or_else(|| {
            (action.resource_kind == "path" && !action.resource.is_empty())
                .then_some(action.resource.as_str())
        })
        .or_else(|| {
            let args = action.arguments.as_ref()?;
            ["path", "filePath", "file_path"]
                .iter()
                .find_map(|key| args.get(*key).and_then(Value::as_str))
                .filter(|path| !path.is_empty())
        })
}

/// Canonicalize the action's target path (including `resource` and argument
/// fallbacks when `action.path` is unset). Returns `(action, resolution_failed)`.
fn canonicalize_action(action: &PlannedAction, workdir: Option<&Path>) -> (PlannedAction, bool) {
    let mut action = action.clone();
    let Some(raw) = candidate_path(&action).map(str::to_owned) else {
        return (action, false);
    };
    match canonical(&raw, workdir) {
        Ok(resolved) => {
            action.path = Some(resolved);
            (action, false)
        }
        Err(_) => (action, true),
    }
}

/// Both the link name and its target must qualify for the fast path.
fn route_canonicalized(
    original: &PlannedAction,
    resolved: &PlannedAction,
    cx: &RouteContext,
    resolution_failed: bool,
) -> Route {
    let target = route(resolved, cx);
    if resolution_failed && matches!(target, Route::FastAllow(_)) {
        return Route::Deny(UNRESOLVABLE_PATH.to_owned());
    }
    if original.path == resolved.path {
        return target;
    }
    match (route(original, cx), target) {
        (deny @ Route::Deny(_), _) | (_, deny @ Route::Deny(_)) => deny,
        (human @ Route::HumanOnly(_), _) | (_, human @ Route::HumanOnly(_)) => human,
        (Route::Review(mut required), Route::Review(other)) => {
            required.extend(other);
            required.sort_unstable();
            required.dedup();
            Route::Review(required)
        }
        (Route::FastAllow(_), other) | (other, Route::FastAllow(_)) => other,
    }
}

/// The files behind the paths of a read-only command.
async fn files_read(
    reads: b::CommandReads,
    action: &PlannedAction,
    workdir: &std::path::Path,
) -> Option<Vec<FileRead>> {
    let cwd = match action.arguments.as_ref()?.get("cwd") {
        None | Some(Value::Null) => "",
        Some(cwd) => cwd.as_str()?,
    };
    // The tool may expand these.
    if cwd.starts_with(['~', '$']) {
        return None;
    }
    // As the tool does: `..` leaves a link, not what it leads to.
    let start = hya_auto_review_core::route::normalize(&workdir.join(cwd));
    let resolve = tokio::task::spawn_blocking(move || {
        let named = reads.paths.iter().map(|read| reads::Named {
            path: &read.path,
            glob: read.glob,
            contents_below: read.contents_below,
        });
        let home = std::env::var_os("HOME").map(PathBuf::from);
        reads::files(named, &start, home.as_deref())
    });
    // A slow file system must not cost more than a review.
    tokio::time::timeout(Duration::from_secs(2), resolve)
        .await
        .ok()?
        .ok()?
}

/// Resolve a relative path against the session's working directory, then
/// recursively resolve existing and dangling symlinks and missing ancestors.
fn canonical(raw: &str, workdir: Option<&Path>) -> Result<String, ResolveError> {
    let path = PathBuf::from(raw);
    let path = match workdir {
        Some(base) if path.is_relative() => base.join(path),
        _ => path,
    };
    resolved_target(&path).map(|resolved| resolved.display().to_string())
}

fn resolved_target(path: &Path) -> Result<PathBuf, ResolveError> {
    resolve_path_bounded(path, MAX_SYMLINK_HOPS)
        .map(|resolved| hya_auto_review_core::route::normalize(&resolved))
}

fn resolve_path_bounded(path: &Path, hops: usize) -> Result<PathBuf, ResolveError> {
    let missing = |k| matches!(k, ErrorKind::NotFound | ErrorKind::NotADirectory);
    match std::fs::canonicalize(path) {
        Ok(canonical) => Ok(canonical),
        Err(err) if missing(err.kind()) => {
            let Some(Component::Normal(name)) = path.components().next_back() else {
                return Err(ResolveError::Other);
            };
            let parent = path.parent().ok_or(ResolveError::Other)?;
            // Strip any trailing slash so `symlink_metadata` inspects the link
            // itself rather than following it on POSIX platforms.
            let clean = parent.join(name);
            match std::fs::symlink_metadata(&clean) {
                Ok(meta) if meta.file_type().is_symlink() => {
                    let remaining = hops.checked_sub(1).ok_or(ResolveError::Loop)?;
                    let target = std::fs::read_link(&clean).map_err(|_| ResolveError::Other)?;
                    let canonical_parent = resolve_path_bounded(parent, remaining)?;
                    resolve_path_bounded(&canonical_parent.join(target), remaining)
                }
                Err(err) if missing(err.kind()) => {
                    Ok(resolve_path_bounded(parent, hops)?.join(name))
                }
                _ => Err(ResolveError::Other),
            }
        }
        Err(err) if is_symlink_loop(&err) => Err(ResolveError::Loop),
        Err(_) => Err(ResolveError::Other),
    }
}

fn is_symlink_loop(err: &std::io::Error) -> bool {
    #[cfg(unix)]
    {
        err.raw_os_error() == Some(libc::ELOOP)
    }
    #[cfg(not(unix))]
    {
        let _ = err;
        false
    }
}

async fn session_workdir(cx: &CallContext<'_>, session: SessionId) -> Option<PathBuf> {
    let reply = cx
        .host()
        .call(
            session_store::SESSION_METADATA,
            Packet::new(w::SessionRef {
                session: session.to_string(),
            }),
        )
        .await
        .ok()?;
    let workdir = decode_path(reply.message.metadata?.workdir?);
    Some(std::fs::canonicalize(&workdir).unwrap_or(workdir))
}

/// Protect the specific files, never their shared parent (possibly the project).
/// Missing or relative paths cannot safely identify the active configuration.
fn guarded_roots(context: w::RuntimeContext) -> Option<Vec<PathBuf>> {
    let env = |key: &str| {
        std::env::var_os(key)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    let home = env("HOME");
    let mut roots = Vec::new();
    // An edit target is canonicalized. Keep the selected spelling too for
    // commands and for writes that only supply a path in their arguments.
    if context.additional_config_files.is_empty() {
        return None;
    }
    let config = decode_path(context.config_file);
    let settings = config
        .with_file_name("bundles")
        .join(format!("{BUNDLE_ID}.toml"));
    let files = [
        config,
        decode_path(context.permissions_file),
        decode_path(context.models_file),
        settings,
    ];
    for path in files
        .into_iter()
        .chain(context.additional_config_files.into_iter().map(decode_path))
    {
        if !path.is_absolute() {
            return None;
        }
        if let Ok(resolved) = resolved_target(&path) {
            roots.push(resolved);
        }
        roots.push(path);
    }
    let mut env_roots = Vec::new();
    env_roots.extend(env("HYA_HOME"));
    env_roots.extend(env("XDG_CONFIG_HOME").map(|p| p.join("hya")));
    env_roots.extend(env("XDG_DATA_HOME").map(|p| p.join("hya")));
    env_roots.extend(env("XDG_STATE_HOME").map(|p| p.join("hya")));
    if let Some(home) = home {
        env_roots.push(home.join(".config/hya"));
        env_roots.push(home.join(".local/share/hya"));
        env_roots.push(home.join(".local/state/hya"));
        env_roots.push(home.join(".hya"));
    }
    for path in env_roots {
        if let Ok(resolved) = resolved_target(&path) {
            roots.push(resolved);
        }
        roots.push(path);
    }
    roots.sort();
    roots.dedup();
    Some(roots)
}

/// What a read-only command may not read either: where the guarded roots link to, and the
/// directories of Hya Bot, which lie beside Hya's.
fn closed_to_reads(guarded_roots: &[PathBuf]) -> Vec<PathBuf> {
    let beside: Vec<_> = guarded_roots
        .iter()
        .filter(|root| root.ends_with("hya"))
        .map(|root| root.with_file_name("hya-bot"))
        .collect();
    let resolved = guarded_roots.iter().chain(&beside);
    let resolved: Vec<_> = resolved
        .filter_map(|root| resolved_target(root).ok())
        .collect();
    beside.into_iter().chain(resolved).collect()
}

fn clip(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

hya_bus::export_native_bundle_v3!(AutoReview, id = "hya/auto-review", version = "0.2.0");

#[cfg(test)]
mod tests {
    use super::*;
    use hya_auto_review_core::Category::*;

    #[test]
    fn hya_bot_directories_beside_hyas_are_closed_to_reads() {
        let closed = closed_to_reads(&["/xdg/state/hya".into(), "/work/hya.toml".into()]);
        assert!(closed.contains(&"/xdg/state/hya-bot".into()));
        assert!(!closed.contains(&"/work/hya-bot".into()));
    }

    #[test]
    fn active_config_and_companions_are_human_only() -> Result<(), &'static str> {
        let mut runtime = w::RuntimeContext {
            config_file: b"/work/project/project.toml".to_vec(),
            permissions_file: b"/work/project/access.toml".to_vec(),
            ..Default::default()
        };
        assert!(guarded_roots(runtime.clone()).is_none());
        runtime.models_file = b"/work/project/profile/providers.toml".to_vec();
        assert!(guarded_roots(runtime.clone()).is_none());
        runtime.additional_config_files = vec![
            b"/work/project/profiles/ci.toml".to_vec(),
            b"/work/project/profiles/base.toml".to_vec(),
            b"/work/project/tool-priority.toml".to_vec(),
        ];
        let context = RouteContext {
            guarded_roots: guarded_roots(runtime).ok_or("absolute configuration paths required")?,
            workdir: Some("/work/project".into()),
            ..Default::default()
        };
        let edit = |name: &str| -> Result<PlannedAction, &'static str> {
            Ok(PlannedAction {
                tool: "edit".into(),
                action: "edit".into(),
                path: Some(
                    canonical(name, context.workdir.as_deref())
                        .map_err(|_| "canonicalization failed")?,
                ),
                arguments: Some(json!({"path": name, "old": "a", "new": "b"})),
                ..Default::default()
            })
        };
        for name in [
            "project.toml",
            "access.toml",
            "profile/providers.toml",
            "profiles/ci.toml",
            "profiles/base.toml",
            "tool-priority.toml",
            "bundles/hya/auto-review.toml",
        ] {
            assert!(
                matches!(route(&edit(name)?, &context), Route::HumanOnly(_)),
                "{name}"
            );
        }
        assert_eq!(
            route(&edit("other.toml")?, &context),
            Route::FastAllow("project_edit")
        );
        Ok(())
    }

    #[cfg(unix)]
    mod symlink_tests {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt, symlink};
        use std::sync::atomic::{AtomicU64, Ordering};

        use super::*;

        struct TempDir {
            path: PathBuf,
        }

        impl TempDir {
            fn new(prefix: &str) -> std::io::Result<Self> {
                static NEXT: AtomicU64 = AtomicU64::new(0);
                let id = NEXT.fetch_add(1, Ordering::Relaxed);
                let base = std::env::temp_dir().canonicalize()?;
                Self::create(base.join(format!(
                    "hya-auto-review-{prefix}-{}-{id}",
                    std::process::id()
                )))
            }

            fn create(path: PathBuf) -> std::io::Result<Self> {
                // Only take cleanup ownership of a directory we created exclusively.
                std::fs::DirBuilder::new().mode(0o700).create(&path)?;
                Ok(Self { path })
            }

            fn path(&self) -> &Path {
                &self.path
            }
        }

        impl Drop for TempDir {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.path);
            }
        }

        fn edit_action(resolved: String) -> PlannedAction {
            PlannedAction {
                tool: "write".into(),
                action: "write".into(),
                path: Some(resolved),
                arguments: Some(json!({"path": "ignored", "content": "x"})),
                ..Default::default()
            }
        }

        fn route_with_canonicalization(action: &PlannedAction, cx: &RouteContext) -> Route {
            let (prepared, failed) = canonicalize_action(action, cx.workdir.as_deref());
            route_canonicalized(action, &prepared, cx, failed)
        }

        #[test]
        fn temp_dir_never_adopts_existing_directories_or_symlinks() -> std::io::Result<()> {
            let tmp = TempDir::new("collision")?;
            let existing = tmp.path().join("existing");
            std::fs::create_dir(&existing)?;
            let link = tmp.path().join("link");
            symlink(&existing, &link)?;
            for path in [link, existing.clone()] {
                assert!(matches!(
                    TempDir::create(path),
                    Err(err) if err.kind() == ErrorKind::AlreadyExists
                ));
                assert!(existing.is_dir());
            }
            Ok(())
        }

        #[test]
        fn original_path_protections_survive_symlink_resolution() -> std::io::Result<()> {
            let tmp = TempDir::new("original")?;
            let workdir = tmp.path();
            std::fs::create_dir(workdir.join(".hya"))?;
            symlink("notes.md", workdir.join("AGENTS.md"))?;
            symlink("../marker-source.toml", workdir.join(".hya/marker.toml"))?;
            let cx = RouteContext {
                workdir: Some(workdir.to_owned()),
                guarded_roots: Vec::new(),
                ..Default::default()
            };
            let write = |path: &str| {
                let action = PlannedAction {
                    tool: "write".into(),
                    action: "write".into(),
                    arguments: Some(json!({"path": path, "content": "x"})),
                    ..Default::default()
                };
                route_with_canonicalization(&action, &cx)
            };
            assert!(matches!(write("AGENTS.md"), Route::Review(_)));
            assert!(matches!(write(".hya/marker.toml"), Route::HumanOnly(_)));
            assert_eq!(write("ok.txt"), Route::FastAllow("project_edit"));

            // When both paths need review, neither may lose a mandatory category.
            symlink(".github/credentials", workdir.join(".bashrc"))?;
            assert_eq!(
                route_with_canonicalization(&edit_action(".bashrc".into()), &cx),
                Route::Review(vec![Credential, Weakening])
            );
            Ok(())
        }

        #[test]
        fn dangling_and_nested_symlinks_to_guarded_and_protected_targets() -> std::io::Result<()> {
            let tmp = TempDir::new("dangling")?;
            let workdir = tmp.path().join("project");
            std::fs::create_dir_all(workdir.join(".hya"))?;
            std::fs::create_dir_all(workdir.join(".github"))?;
            std::fs::create_dir_all(workdir.join("src"))?;
            let external_guarded = tmp.path().join("guarded-hya");
            std::fs::create_dir_all(&external_guarded)?;

            let cx = RouteContext {
                workdir: Some(workdir.clone()),
                guarded_roots: vec![external_guarded.clone()],
                ..Default::default()
            };

            // 1. Dangling symlink to .hya/config.toml (key reproduction check).
            symlink(".hya/config.toml", workdir.join("canary-link"))?;
            let resolved = canonical("canary-link", Some(&workdir))
                .map_err(|e| std::io::Error::other(format!("{e:?}")))?;
            assert!(matches!(
                route(&edit_action(resolved), &cx),
                Route::HumanOnly(_)
            ));

            // 2. Multi-level missing path under a symlinked .hya directory.
            symlink(".hya", workdir.join("dir-link"))?;
            let nested = canonical("dir-link/newsub/canary.toml", Some(&workdir))
                .map_err(|e| std::io::Error::other(format!("{e:?}")))?;
            assert!(matches!(
                route(&edit_action(nested), &cx),
                Route::HumanOnly(_)
            ));

            // 3. Multi-level missing path under a symlinked .github directory.
            symlink(".github", workdir.join("gh-link"))?;
            let gh_nested = canonical("gh-link/workflows/evil.yml", Some(&workdir))
                .map_err(|e| std::io::Error::other(format!("{e:?}")))?;
            assert!(matches!(
                route(&edit_action(gh_nested), &cx),
                Route::Review(_)
            ));

            // 4. Dangling symlink pointing outside workdir to a guarded root.
            symlink(
                external_guarded.join("permissions.toml"),
                workdir.join("escape-link"),
            )?;
            let escaped = canonical("escape-link", Some(&workdir))
                .map_err(|e| std::io::Error::other(format!("{e:?}")))?;
            assert!(matches!(
                route(&edit_action(escaped), &cx),
                Route::HumanOnly(_)
            ));

            // 5. Dangling directory symlink with nested missing path.
            symlink(".hya/missing-dir", workdir.join("dangling-dir-link"))?;
            let dangling_nested = canonical("dangling-dir-link/deep/file.toml", Some(&workdir))
                .map_err(|e| std::io::Error::other(format!("{e:?}")))?;
            assert!(matches!(
                route(&edit_action(dangling_nested), &cx),
                Route::HumanOnly(_)
            ));

            // 6. Relative symlink inside a subdirectory resolves relative to
            //    the symlink's canonical parent, not workdir.
            symlink("../.hya/config.toml", workdir.join("src/rel-link"))?;
            let rel = canonical("src/rel-link", Some(&workdir))
                .map_err(|e| std::io::Error::other(format!("{e:?}")))?;
            assert!(matches!(route(&edit_action(rel), &cx), Route::HumanOnly(_)));

            // 7. Positive control: symlink whose target stays inside workdir
            //    without touching guarded or protected paths still fast-allows.
            symlink("src/new_module.rs", workdir.join("safe-link"))?;
            let safe = canonical("safe-link", Some(&workdir))
                .map_err(|e| std::io::Error::other(format!("{e:?}")))?;
            assert_eq!(
                route(&edit_action(safe), &cx),
                Route::FastAllow("project_edit")
            );
            Ok(())
        }

        #[test]
        fn symlink_loops_and_unreadable_dirs_fail_closed() -> std::io::Result<()> {
            let tmp = TempDir::new("fail-closed")?;
            let workdir = tmp.path().join("project");
            std::fs::create_dir_all(&workdir)?;
            let cx = RouteContext {
                workdir: Some(workdir.clone()),
                guarded_roots: Vec::new(),
                ..Default::default()
            };

            // Direct symlink loop: a -> b, b -> a.
            symlink("b", workdir.join("a"))?;
            symlink("a", workdir.join("b"))?;
            assert_eq!(canonical("a", Some(&workdir)), Err(ResolveError::Loop));
            let loop_action = PlannedAction {
                tool: "write".into(),
                action: "write".into(),
                path: Some("a".into()),
                arguments: Some(json!({"path": "a", "content": "x"})),
                ..Default::default()
            };
            assert!(matches!(
                route_with_canonicalization(&loop_action, &cx),
                Route::Deny(_) | Route::Review(_)
            ));

            // Unreadable intermediate directory (skip permission check if
            // running with root privileges where mode 000 is still readable).
            let locked = workdir.join("locked");
            std::fs::create_dir_all(&locked)?;
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000))?;
            let blocked_result = canonical("locked/nested/file.txt", Some(&workdir));
            let locked_action = PlannedAction {
                tool: "write".into(),
                action: "write".into(),
                path: Some("locked/nested/file.txt".into()),
                arguments: Some(json!({"path": "locked/nested/file.txt", "content": "x"})),
                ..Default::default()
            };
            let locked_route = route_with_canonicalization(&locked_action, &cx);
            // Restore permissions before assertions so Drop cleans up cleanly.
            let _ = std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755));
            if blocked_result.is_err() {
                assert!(matches!(locked_route, Route::Deny(_) | Route::Review(_)));
            }
            Ok(())
        }

        #[test]
        fn fallback_arguments_and_resource_paths_are_canonicalized() -> std::io::Result<()> {
            let tmp = TempDir::new("fallback")?;
            let workdir = tmp.path().join("project");
            std::fs::create_dir_all(workdir.join(".hya"))?;
            symlink(".hya/config.toml", workdir.join("arg-link"))?;
            symlink(".hya", workdir.join("res-dir-link"))?;
            let cx = RouteContext {
                workdir: Some(workdir),
                guarded_roots: Vec::new(),
                ..Default::default()
            };

            // action.path == None, symlink path only in arguments["path"].
            let from_args = PlannedAction {
                tool: "write".into(),
                action: "write".into(),
                path: None,
                arguments: Some(json!({"path": "arg-link", "content": "x"})),
                ..Default::default()
            };
            assert!(matches!(
                route_with_canonicalization(&from_args, &cx),
                Route::HumanOnly(_)
            ));

            // action.path == None, symlink path only in arguments["file_path"].
            let from_file_path = PlannedAction {
                tool: "write".into(),
                action: "write".into(),
                path: None,
                arguments: Some(
                    json!({"file_path": "res-dir-link/newsub/config.toml", "content": "x"}),
                ),
                ..Default::default()
            };
            assert!(matches!(
                route_with_canonicalization(&from_file_path, &cx),
                Route::HumanOnly(_)
            ));

            // action.path == None, symlink path in action.resource with resource_kind == "path".
            let from_resource = PlannedAction {
                tool: "edit".into(),
                action: "edit".into(),
                resource_kind: "path".into(),
                resource: "res-dir-link/newsub/config.toml".into(),
                path: None,
                arguments: Some(json!({"old": "a", "new": "b"})),
                ..Default::default()
            };
            assert!(matches!(
                route_with_canonicalization(&from_resource, &cx),
                Route::HumanOnly(_)
            ));
            Ok(())
        }

        #[test]
        fn guarded_roots_resolves_nonexistent_paths_under_symlinked_dirs() -> std::io::Result<()> {
            let tmp = TempDir::new("guarded")?;
            let real_cfg = tmp.path().join("real-config");
            std::fs::create_dir_all(&real_cfg)?;
            let link_cfg = tmp.path().join("link-config");
            symlink(&real_cfg, &link_cfg)?;

            let runtime = w::RuntimeContext {
                config_file: link_cfg
                    .join("nested/config.toml")
                    .to_string_lossy()
                    .as_bytes()
                    .to_vec(),
                permissions_file: link_cfg
                    .join("nested/permissions.toml")
                    .to_string_lossy()
                    .as_bytes()
                    .to_vec(),
                models_file: link_cfg
                    .join("nested/models.toml")
                    .to_string_lossy()
                    .as_bytes()
                    .to_vec(),
                additional_config_files: vec![
                    link_cfg
                        .join("nested/profiles/ci.toml")
                        .to_string_lossy()
                        .as_bytes()
                        .to_vec(),
                ],
                ..Default::default()
            };
            let roots = guarded_roots(runtime)
                .ok_or_else(|| std::io::Error::other("guarded_roots returned None"))?;
            let expected = real_cfg.join("nested/config.toml");
            assert!(
                roots.contains(&expected),
                "expected {} in {roots:?}",
                expected.display()
            );
            let cx = RouteContext {
                workdir: Some(real_cfg.clone()),
                guarded_roots: roots,
                ..Default::default()
            };
            let edit_real = PlannedAction {
                tool: "write".into(),
                action: "write".into(),
                path: Some("nested/config.toml".into()),
                arguments: Some(json!({"path": "nested/config.toml", "content": "x"})),
                ..Default::default()
            };
            assert!(matches!(
                route_with_canonicalization(&edit_real, &cx),
                Route::HumanOnly(_)
            ));
            Ok(())
        }
    }

    #[test]
    fn reviewer_follows_session_or_explicit_pin() {
        let session = ModelRef::new("local/main#low");
        let mut config = Config::default();
        assert_eq!(
            config.reviewer(Some(&session)),
            Ok(Some(ModelRef::new("local/main")))
        );
        assert_eq!(config.reviewer(None), Ok(None));
        config.model = Some("mock/a/b".into());
        assert_eq!(
            config.reviewer(Some(&session)),
            Ok(Some(ModelRef::new("mock/a/b")))
        );
        config.model = Some("mock/a/b#high".into());
        assert_eq!(
            config.reviewer(Some(&session)),
            Ok(Some(ModelRef::new("mock/a/b")))
        );
        for bad in ["", "/name", "provider/", "provider/#low", "invalid", "#low"] {
            config.model = Some(bad.to_owned());
            assert!(config.reviewer(Some(&session)).is_err(), "{bad}");
        }
    }

    #[test]
    fn reviewer_effort_is_chosen_by_suffix_then_setting() {
        let effort = |model: Option<&str>, reasoning: Option<&str>| {
            Config {
                model: model.map(Into::into),
                reasoning: reasoning.map(Into::into),
                ..Default::default()
            }
            .effort()
        };
        let set = |label: &str| Ok(Some(label.to_owned()));
        assert_eq!(effort(None, None), Ok(None));
        assert_eq!(effort(Some("m/x"), None), Ok(None));
        assert_eq!(effort(Some("m/x#default"), None), Ok(None));
        assert_eq!(effort(None, Some("low")), set("low"));
        assert_eq!(effort(Some("m/x"), Some(" None ")), set("none"));
        assert_eq!(effort(Some("m/x#medium"), Some("low")), set("medium"));
        assert_eq!(effort(Some("m/x#default"), Some("low")), set("low"));
        for level in EFFORTS {
            assert_eq!(effort(None, Some(level)), set(level));
        }
        for (model, reasoning) in [
            (Some("m/x#"), None),
            (Some("m/x#fast"), Some("low")),
            (Some("m/x#low#high"), None),
            (None, Some("")),
            (None, Some("fast")),
        ] {
            assert!(effort(model, reasoning).is_err(), "{model:?} {reasoning:?}");
        }
    }

    #[test]
    fn detail_policy_depends_on_mandatory_categories() {
        assert_eq!(detail_policy(&[], true), (screen::LEAN_POLICY, "high"));
        for category in [Destructive, Credential] {
            assert_eq!(
                detail_policy(&[category], false),
                (screen::LOCAL_POLICY, "low")
            );
        }
        for categories in [
            &[Egress][..],
            &[Egress, Credential],
            &[Egress, Destructive],
            &[Credential, Destructive],
        ] {
            assert_eq!(
                detail_policy(categories, false),
                (screen::LOCAL_POLICY, "none")
            );
        }
        for categories in [
            &[][..],
            &[Weakening],
            &[ControlPlane],
            &[Egress, Weakening],
            &[Egress, Credential, Destructive],
        ] {
            assert_eq!(detail_policy(categories, false), (screen::POLICY, "high"));
        }
    }
}
