//! Adapt bundle tool exports to the host tool registry.

use futures::future::BoxFuture;
use std::os::unix::ffi::OsStrExt;
use std::sync::Arc;

use hya_bundle::{Bundle, PreparedNativeCapability};
use hya_domain::{ActorClaim, ToolSchema};
use hya_native_v3_wire::{
    dispatch::bundle::tool,
    ffi::*,
    rpc::{CallError, Encoded, Packet},
    wire::{self as w, bundle as b},
};
use hya_tool::{Notices, Tool, ToolCtx, ToolError, ToolRegistry, ToolResultPolicy};
use serde_json::Value;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use super::control::{self, Scope};
use super::host_services::{HOST_MESSAGE_BYTES, body};
use super::rpc::next_call_id;
pub(super) mod batch;
pub(crate) use batch::ToolBatchMetrics;

use super::{Attachment, CallOptions, EventStager, LoadedV3, V3Client};

pub(super) struct ToolScope {
    pub ctx: ToolCtx,
    pub name: String,
    pub metadata: b::ToolCallContext,
    pub expired: CancellationToken,
    pub reserve: Option<Arc<hya_tool::tool_host::Reserve>>,
    pub extend: Option<Arc<hya_tool::tool_host::Extend>>,
    pub effects: Mutex<Reservations>,
    pub reverse_calls: tokio_util::task::TaskTracker,
    pub permit: std::sync::Mutex<Option<tokio::sync::OwnedSemaphorePermit>>,
}

#[derive(Default)]
pub(super) struct Reservations {
    pub next: u64,
    pub held: std::collections::HashMap<u64, Reservation>,
}

pub(super) struct Reservation {
    pub paths: Vec<std::path::PathBuf>,
    pub guards: Vec<Arc<dyn Send + Sync>>,
}

enum ToolTarget {
    Eager {
        client: V3Client,
        encoding: u32,
    },
    Lazy {
        loader: Arc<dyn super::LazyV3Loader>,
        resolved: std::sync::OnceLock<(V3Client, u32)>,
    },
}

impl ToolTarget {
    async fn resolve(&self) -> Result<(V3Client, u32), ToolError> {
        match self {
            Self::Eager { client, encoding } => Ok((client.clone(), *encoding)),
            Self::Lazy { loader, resolved } => {
                if let Some((client, encoding)) = resolved.get() {
                    return Ok((client.clone(), *encoding));
                }
                let loader = Arc::clone(loader);
                let loaded = tokio::task::spawn_blocking(move || loader.load_v3())
                    .await
                    .map_err(|error| ToolError::Other(error.to_string()))?
                    .map_err(ToolError::Other)?;
                let pair = (loaded.client(), loaded.encoding as u32);
                let (client, encoding) = resolved.get_or_init(|| pair);
                Ok((client.clone(), *encoding))
            }
        }
    }
}

struct NativeTool {
    handle: u64,
    schema: ToolSchema,
    target: ToolTarget,
    bundle: String,
    policy: ToolResultPolicy,
    notices: Notices,
    ends_turn: bool,
    conduit: bool,
    permits: Option<Arc<tokio::sync::Semaphore>>,
}

/// Encode the existing actor claim for a call scoped to this bundle.
pub fn wire_actor_claim(claim: ActorClaim, bundle: &str) -> w::SessionFence {
    let actor = claim.actor_id.to_string();
    w::SessionFence {
        session: actor.clone(),
        holder_bundle: bundle.into(),
        actor,
        epoch: claim.epoch.get(),
        owner_run_id: claim.owner_run_id.as_uuid().to_string(),
        expires_at_millis: None,
    }
}

/// Native tool exports validated and retained by a loaded source generation.
pub struct NativeTools {
    bundle: String,
    declared: Vec<crate::tool_descriptors::DeclaredTool>,
    tools: Vec<Arc<NativeTool>>,
    exports: hya_tool::ToolRegistrySnapshot,
}

impl NativeTools {
    /// The tools and invocation metadata exported by this instance.
    #[must_use]
    pub fn exports(&self) -> &hya_tool::ToolRegistrySnapshot {
        &self.exports
    }

    /// Apply this generation's exports to a candidate Harness registry.
    ///
    /// # Errors
    /// Returns a diagnostic for unsupported overrides or conflicting names.
    pub fn register(&self, registry: &ToolRegistry) -> Result<(), String> {
        let bundle_slots = self.tools.first().and_then(|tool| tool.permits.clone());
        let queries = self
            .tools
            .iter()
            .filter(|tool| tool.conduit)
            .map(|tool| {
                (
                    tool.name().to_owned(),
                    tool.clone() as Arc<dyn hya_tool::effects::EffectQuery>,
                )
            })
            .collect();
        crate::tool_descriptors::register_native_tools(
            registry,
            &self.bundle,
            self.declared.clone(),
            self.tools
                .iter()
                .cloned()
                .map(|tool| tool as Arc<dyn Tool>)
                .collect(),
            queries,
            bundle_slots,
        )
    }
}

/// Prepare all the declared tool exports from a negotiated native bundle.
///
/// # Errors
/// Returns a diagnostic for invalid descriptors or missing implementations.
pub fn prepare_v3_tools(bundle: &Bundle, loaded: &LoadedV3) -> Result<NativeTools, String> {
    prepare_v3_tools_from_target(bundle, &loaded.description, || ToolTarget::Eager {
        client: loaded.client(),
        encoding: loaded.encoding as u32,
    })
}

/// Prepare all declared tool exports lazily from a cached [`DescribeResponse`],
/// deferring `dlopen` + handshake until the first tool invocation or effect query.
///
/// # Errors
/// Returns a diagnostic for invalid descriptors or missing implementations.
pub fn prepare_v3_tools_lazy(
    bundle: &Bundle,
    description: &hya_native_v3_wire::wire::handshake::DescribeResponse,
    loader: Arc<dyn super::LazyV3Loader>,
) -> Result<NativeTools, String> {
    prepare_v3_tools_from_target(bundle, description, || ToolTarget::Lazy {
        loader: Arc::clone(&loader),
        resolved: std::sync::OnceLock::new(),
    })
}

fn prepare_v3_tools_from_target(
    bundle: &Bundle,
    description: &hya_native_v3_wire::wire::handshake::DescribeResponse,
    make_target: impl Fn() -> ToolTarget,
) -> Result<NativeTools, String> {
    let registry = ToolRegistry::default();
    let mut tools = NativeTools {
        bundle: bundle.identity().id.clone(),
        declared: crate::tool_descriptors::declared_tools(bundle)?,
        tools: v3_tools(bundle, description, make_target)?,
        exports: registry.snapshot(),
    };
    tools.register(&registry)?;
    tools.exports = registry.snapshot();
    Ok(tools)
}

/// Construct adapters for the tool registrations in one negotiated generation.
fn v3_tools(
    bundle: &Bundle,
    description: &hya_native_v3_wire::wire::handshake::DescribeResponse,
    make_target: impl Fn() -> ToolTarget,
) -> Result<Vec<Arc<NativeTool>>, String> {
    use w::handshake::registration::Descriptor;
    let id = &bundle.identity().id;
    let mut tools = Vec::new();
    let limit = description
        .registrations
        .iter()
        .filter_map(|entry| match &entry.descriptor {
            Some(Descriptor::Tool(tool)) if tool.bundle_parallelism != 0 => {
                Some(tool.bundle_parallelism)
            }
            _ => None,
        })
        .min();
    let permits = limit.map(|limit| Arc::new(tokio::sync::Semaphore::new(limit as usize)));
    for registration in &description.registrations {
        let Some(Descriptor::Tool(tool)) = &registration.descriptor else {
            continue;
        };
        if !bundle.runtime().is_some_and(|runtime| {
            runtime
                .capabilities
                .contains(&PreparedNativeCapability::Tools)
        }) {
            return Err(format!(
                "{id}: v3 tool registration requires the tools capability"
            ));
        }
        let schema = tool
            .schema
            .as_ref()
            .ok_or_else(|| format!("{id}: missing v3 tool schema"))?;
        // Describe has no attachment table. The prepared manifest owns the
        // argument schema and the declared access class.
        let resource = bundle
            .tools()
            .iter()
            .find(|tool| tool.local_id == schema.name)
            .ok_or_else(|| format!("{id}: undeclared tool {}", schema.name))?;
        let descriptor = crate::tool_descriptors::descriptor_value(resource)?;
        let schema = ToolSchema {
            name: schema.name.clone().into(),
            description: schema.description.clone(),
            input_schema: descriptor
                .get("parameters")
                .cloned()
                .unwrap_or_else(|| serde_json::json!({"type": "object"})),
            output_schema: None,
        };
        let policy = match b::ToolResultPolicy::try_from(tool.result_policy) {
            Ok(b::ToolResultPolicy::Unspecified | b::ToolResultPolicy::Default) => {
                ToolResultPolicy::Default
            }
            Ok(b::ToolResultPolicy::SelfBudgeted) => ToolResultPolicy::SelfBudgeted,
            Ok(b::ToolResultPolicy::Coding) => ToolResultPolicy::Coding,
            Ok(b::ToolResultPolicy::CodingWithDiff) => ToolResultPolicy::CodingWithDiff,
            Err(_) => return Err(format!("{id}: invalid policy for {}", schema.name)),
        };
        let notices = notices_policy(tool.notices)
            .map_err(|_| format!("{id}: invalid notices for {}", schema.name))?
            .unwrap_or(Notices::Allowed);
        tools.push(Arc::new(NativeTool {
            handle: registration.handle,
            schema,
            policy,
            notices,
            ends_turn: tool.ends_turn,
            conduit: tool.conduit_completions,
            permits: permits.clone(),
            target: make_target(),
            bundle: id.clone(),
        }));
    }
    Ok(tools)
}

fn notices_policy(value: i32) -> Result<Option<Notices>, CallError> {
    Ok(
        match w::NoticesPolicy::try_from(value).map_err(|_| STATUS_INVALID_ARGUMENT)? {
            w::NoticesPolicy::Unspecified => None,
            w::NoticesPolicy::Allowed => Some(Notices::Allowed),
            w::NoticesPolicy::NotInResult => Some(Notices::NotInResult),
            w::NoticesPolicy::NotInRound => Some(Notices::NotInRound),
        },
    )
}

fn apply_notices(
    value: i32,
    minimum: Notices,
    cell: Option<&std::sync::OnceLock<Notices>>,
) -> Result<(), CallError> {
    let Some(policy) = notices_policy(value)? else {
        return Ok(());
    };
    let policy = match (policy, minimum) {
        (Notices::NotInRound, _) | (_, Notices::NotInRound) => Notices::NotInRound,
        (Notices::NotInResult, _) | (_, Notices::NotInResult) => Notices::NotInResult,
        _ => Notices::Allowed,
    };
    if let Some(cell) = cell {
        let _ = cell.set(policy);
    }
    Ok(())
}

fn raw_arguments(
    metrics: &batch::Metrics,
    raw: Option<&str>,
    input: &Value,
) -> Result<Attachment, ToolError> {
    let data = match raw {
        Some(raw) => raw.as_bytes().to_vec(),
        None => {
            metrics
                .argument_encodes
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            serde_json::to_vec(input).map_err(|err| ToolError::Input(err.to_string()))?
        }
    };
    Ok(Attachment::Bytes {
        media: MEDIA_JSON,
        data,
    })
}

impl hya_tool::effects::EffectQuery for NativeTool {
    fn query<'a>(
        &'a self,
        workdir: &'a std::path::Path,
        candidates: &'a [hya_tool::effects::Candidate<'a>],
    ) -> BoxFuture<'a, Result<Vec<hya_tool::effects::ReportedEffects>, ToolError>> {
        Box::pin(async move {
            use hya_tool::effects::{EffectClass, Exclusivity, ReportedEffects};
            let (client, encoding) = self.target.resolve().await?;
            let mut effects = Vec::with_capacity(candidates.len());
            for candidates in candidates.chunks(batch::MAX_CALLS) {
                let mut packet = Packet::new(b::EffectsRequest {
                    handle: self.handle,
                    workdir: workdir.as_os_str().as_bytes().to_vec(),
                    arguments: Vec::with_capacity(candidates.len()),
                });
                for candidate in candidates {
                    let reference = packet
                        .attach(raw_arguments(
                            &client.outbound.tool_metrics,
                            candidate.raw,
                            candidate.input,
                        )?)
                        .map_err(call_error)?;
                    packet.message.arguments.push(reference);
                }
                client
                    .outbound
                    .tool_metrics
                    .effects
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let response = client
                    .call(tool::EFFECTS, batch::options(encoding), packet)
                    .await
                    .map_err(call_error)?;
                if response.message.footprints.len() != candidates.len() {
                    return Err(ToolError::Other(
                        "v3 effects reply does not match candidate count".into(),
                    ));
                }
                for footprint in response.message.footprints {
                    let class = match footprint.effect_class() {
                        b::EffectClass::ReadOnly => EffectClass::ReadOnly,
                        b::EffectClass::WorkspaceWrite => EffectClass::WorkspaceWrite,
                        b::EffectClass::ProcessExec => EffectClass::ProcessExec,
                        b::EffectClass::NetworkExternal => EffectClass::NetworkExternal,
                        b::EffectClass::SessionControl => EffectClass::SessionControl,
                        b::EffectClass::Irreversible => EffectClass::Irreversible,
                        b::EffectClass::Unspecified => {
                            return Err(call_error(STATUS_INVALID_ARGUMENT.into()));
                        }
                    };
                    effects.push(ReportedEffects {
                        class,
                        exclusivity: if footprint.exclusive {
                            Exclusivity::Exclusive
                        } else {
                            Exclusivity::Concurrent
                        },
                        reads: footprint.read_set,
                        writes: footprint.write_set,
                    });
                }
            }
            Ok(effects)
        })
    }
}

fn call_error(error: CallError) -> ToolError {
    match error.code {
        STATUS_CANCELLED => ToolError::Cancelled,
        STATUS_INVALID_ARGUMENT => ToolError::Input(error.message),
        STATUS_RESOURCE_EXHAUSTED => ToolError::Overloaded(error.to_string()),
        _ => ToolError::Other(error.to_string()),
    }
}

impl Tool for NativeTool {
    fn name(&self) -> &str {
        self.schema.name.as_str()
    }
    fn schema(&self) -> ToolSchema {
        self.schema.clone()
    }
    fn result_policy(&self) -> ToolResultPolicy {
        self.policy
    }
    fn ends_turn(&self) -> bool {
        self.ends_turn
    }
    fn notices(&self, _: &Value) -> Notices {
        self.notices
    }

    fn execute<'a>(
        &'a self,
        ctx: &'a ToolCtx,
        input: Value,
    ) -> BoxFuture<'a, Result<Value, ToolError>> {
        Box::pin(async move {
            let (client, encoding) = self.target.resolve().await?;
            let token =
                next_call_id().ok_or_else(|| call_error(STATUS_RESOURCE_EXHAUSTED.into()))?;
            let (message, depth, reserve, tasks, stage, raw, notices, extend, host_slot) =
                hya_tool::tool_host::CONTEXT
                    .try_with(|metadata| {
                        (
                            Some(metadata.message.to_string()),
                            metadata.depth,
                            Some(metadata.reserve.clone()),
                            Some(metadata.tasks.clone()),
                            metadata.stager.clone().map(|stager| {
                                Arc::new(move |event, receipt| {
                                    stager(event, receipt)
                                        .map_err(hya_tool::host_runtime::HostError::InvalidInput)
                                }) as Arc<EventStager>
                            }),
                            metadata.raw_input.clone(),
                            Some(metadata.notices.clone()),
                            self.conduit.then(|| metadata.extend.clone()),
                            Some(super::rpc::lock(&metadata.bundle_slot).take()),
                        )
                    })
                    .unwrap_or_default();
            let metadata = b::ToolCallContext {
                session: ctx.session.map(|id| id.to_string()).unwrap_or_default(),
                parent_session: ctx.parent_session.map(|p| p.to_string()),
                roster: ctx
                    .agents
                    .iter()
                    .flat_map(|roster| roster.iter())
                    .map(|a| b::RosterEntry {
                        name: a.name.clone(),
                        description: a.description.clone(),
                        category: a.category.clone(),
                        mode: a.mode.clone(),
                        effort: a.effort.clone(),
                        effort_source: a.effort_source.clone(),
                    })
                    .collect(),
                workspace_roots: ctx
                    .roots
                    .iter()
                    .map(|p| p.as_os_str().as_bytes().to_vec())
                    .collect(),
                workdir: ctx.workdir.as_os_str().as_bytes().to_vec(),
                fence: ctx
                    .operation
                    .actor_claim()
                    .map(|claim| wire_actor_claim(claim, &self.bundle)),
                message_id: message,
                workspace_revision: None,
                depth,
                guidance: ctx.guidance.as_deref().map(str::to_owned),
            };
            let mut options = CallOptions {
                interface_id: tool::ID,
                method_id: tool::SUBMIT_BATCH.id.method,
                encoding,
                deadline_mono_ns: 0,
                budget_ns: 0,
                context_token: token,
            };
            control::apply_run(&mut options, control::current_run());
            let operation = ctx.operation.operation_id().to_string();
            let item = b::ToolBatchItem {
                operation_id: operation.clone(),
                context_token: token,
                staging_token: if stage.is_some() { token } else { 0 },
                deadline_mono_ns: options.deadline_mono_ns,
                budget_ns: options.budget_ns,
                call: Some(w::ToolInvocation {
                    call_id: ctx.operation.source_tool_call_id().to_string(),
                    tool: self.name().into(),
                    arguments: None,
                }),
                context: Some(metadata.clone()),
            };
            let permit = match host_slot {
                Some(slot) => slot,
                None => {
                    hya_tool::tool_host::acquire_bundle_slot(self.permits.as_ref(), &ctx.cancel)
                        .await?
                }
            };
            let scope = Arc::new(ToolScope {
                ctx: ctx.clone(),
                name: self.name().into(),
                metadata,
                reserve,
                extend,
                expired: CancellationToken::new(),
                effects: Mutex::default(),
                reverse_calls: Default::default(),
                permit: std::sync::Mutex::new(permit),
            });
            let run = control::current_run();
            let context = Scope {
                session: ctx.session,
                run,
                deadline_mono_ns: options.deadline_mono_ns,
                stage,
                tool: Some(scope.clone()),
            };
            let attachment = raw_arguments(&client.outbound.tool_metrics, raw.as_deref(), &input)?;
            if self.conduit {
                let (send, receive) = tokio::sync::oneshot::channel();
                let pending = batch::Pending {
                    client: client.clone(),
                    handle: self.handle,
                    encoding,
                    item,
                    attachment,
                    context,
                    scope,
                    notices,
                    static_notices: self.notices,
                    send,
                    _task: tasks.as_ref().map(tokio_util::task::TaskTracker::token),
                };
                if let Ok(queue) = hya_tool::tool_host::BATCH.try_with(Arc::clone) {
                    queue.push(self as *const Self as usize, pending, batch::dispatch);
                } else {
                    batch::dispatch(vec![pending]);
                }
                return receive
                    .await
                    .map_err(|_| call_error(STATUS_UNAVAILABLE.into()))?;
            }
            let mut packet = Packet::new(b::SubmitBatchRequest {
                handle: self.handle,
                ..Default::default()
            });
            let mut item = item;
            let Some(invocation) = item.call.as_mut() else {
                unreachable!("submitted items carry their tool invocation");
            };
            invocation.arguments = Some(packet.attach(attachment).map_err(call_error)?);
            packet.message.calls.push(item);
            let payload = packet.encode(encoding).map_err(call_error)?;
            if payload.message.len() > HOST_MESSAGE_BYTES {
                return Err(call_error(STATUS_RESOURCE_EXHAUSTED.into()));
            }
            let call = client
                .outbound
                .invoke_scoped(token, options, payload, None, Some(context), false)
                .map_err(|code| call_error(code.into()))?;
            let cancel = ctx.cancel.clone();
            let wait = async move {
                let reply = call.wait_cancellable(&cancel).await;
                // Keep the originating reservation alive through any admitted reverse effect.
                scope.reverse_calls.close();
                scope.reverse_calls.wait().await;
                scope.effects.lock().await.held.clear();
                reply
            };
            let reply: Result<Encoded<Attachment>, CallError> = match tasks {
                Some(tasks) => tasks
                    .spawn(wait)
                    .await
                    .map_err(|err| ToolError::Other(err.to_string()))?,
                None => wait.await,
            }
            .into();
            let reply = reply.map_err(call_error)?;
            if reply.message.len() > HOST_MESSAGE_BYTES {
                return Err(call_error(STATUS_RESOURCE_EXHAUSTED.into()));
            }
            let mut reply = reply
                .decode::<b::SubmitBatchResponse>(encoding)
                .map_err(call_error)?;
            let [completion] = reply.message.completions.as_mut_slice() else {
                return Err(ToolError::Other("expected one v3 tool completion".into()));
            };
            if completion.operation_id != operation {
                return Err(ToolError::Other(
                    "v3 tool completion names a different operation".into(),
                ));
            }
            let outcome = if let Some(result) = completion.result.take() {
                apply_notices(result.notices, self.notices, notices.as_deref())
                    .map_err(call_error)?;
                result.outcome
            } else {
                None
            };
            match outcome {
                Some(w::tool_result::Outcome::Output(reference)) => {
                    body(&reply, &Some(reference)).map_err(call_error)
                }
                Some(w::tool_result::Outcome::Error(err)) => Err(call_error(CallError {
                    code: err.code,
                    message: err.message,
                    detail: Vec::new(),
                })),
                None => Err(ToolError::Other("missing v3 tool outcome".into())),
            }
        })
    }
}
