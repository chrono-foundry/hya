//! User-selected Engine Bus implementations. Only the host sees a session ID
//! or an operation handle. The implementation receives its typed decision input.
mod compaction;
mod context;
mod continuation;
mod reasoning;
mod routing;
mod tools;
#[rustfmt::skip]
pub(super) mod wire;

use super::config::{ContentGrants, ContentScope, FileConfig, ModulePolicy, ModuleSlot, OnFailure};
use crate::engine::{
    hya_bus::Error,
    runtime_registry::{BoundOperation, BoundStream, RuntimeSnapshot},
};
use crate::plugin::monotonic_ns;
use futures::future::BoxFuture;
use hya_bus_host::load::engine_stream::items::Items;
use hya_bus_host::load::process_bus::{
    STATUS_ABORTED, STATUS_CANCELLED, STATUS_DEADLINE_EXCEEDED, STATUS_INTERNAL, STATUS_UNKNOWN,
};
use hya_domain::domain::SessionId;
use hya_engine::modules::{
    Continuation, EngineModules, ModuleBinding, ModuleError, RetryDecision, RetryFailureClass,
    RetryInput, RetryPhase, RetryPolicy,
};
use prost::Message;
use serde_json::Value;
use std::{collections::BTreeMap, sync::Arc, time::Duration};
use tokio_util::sync::CancellationToken;
use wire::retry::{
    FailureClass, FailurePhase, RetryRequest, RetryResponse, retry_response::Decision,
};

#[derive(Default)]
pub(super) struct Grants {
    // Selection changes do not revoke existing leases. Disabling a bundle or
    // changing its verified source does, even if its ID later reappears.
    active: BTreeMap<(String, bool, Option<ContentScope>), CancellationToken>,
}

impl Grants {
    pub(super) fn tracks_content(&self) -> bool {
        self.active.keys().any(|(_, _, scope)| scope.is_some())
    }

    pub(super) fn apply_permissions(&mut self, config: &ContentGrants) {
        self.active.retain(|(id, official, scope), token| {
            let allowed = scope.is_none_or(|scope| config.allows(id, *official, scope));
            if !allowed {
                token.cancel();
            }
            allowed
        });
    }

    fn acquire(
        &mut self,
        config: &ContentGrants,
        id: &str,
        official: bool,
        scope: Option<ContentScope>,
    ) -> Result<CancellationToken, Error> {
        if scope.is_some_and(|scope| !config.allows(id, official, scope)) {
            return Err(Error::Denied);
        }
        Ok(self
            .active
            .entry((id.to_owned(), official, scope))
            .or_default()
            .clone())
    }

    pub(super) fn refresh(&mut self, publication: &RuntimeSnapshot) {
        let catalog = publication.bundle_catalog();
        self.active.retain(|(id, official, _), token| {
            let enabled = catalog.is_official(id) == *official
                && catalog.bundles().iter().any(|b| b.identity().id == *id);
            if !enabled {
                token.cancel();
            }
            enabled
        });
    }

    /// Passing no session checks the whole selection and drops all leases.
    pub(super) fn resolve(
        &mut self,
        publication: &RuntimeSnapshot,
        config_file: &std::path::Path,
        user: &FileConfig,
        root: Option<SessionId>,
        defaults: &Arc<EngineModules>,
    ) -> Result<Arc<EngineModules>, String> {
        let config = &user.engine;
        self.apply_permissions(&config.grants);
        let mut table = defaults.clone();
        for (&slot, id) in &config.modules {
            if id == "builtin" {
                continue;
            }
            let injected = match slot {
                ModuleSlot::Compaction => defaults.compaction.is_some(),
                ModuleSlot::Context => defaults.context.is_some(),
                ModuleSlot::Continuation => defaults.continuation.is_some(),
                ModuleSlot::Retry => defaults.retry.is_some(),
                ModuleSlot::Model => defaults.model.is_some(),
                ModuleSlot::Fallback => defaults.fallback.is_some(),
                ModuleSlot::Reasoning => defaults.reasoning.is_some(),
                ModuleSlot::Tools => defaults.tools.is_some(),
            };
            if injected {
                return Err(format!(
                    "engine.modules.{} ({id}) conflicts with a directly supplied implementation",
                    slot.name()
                ));
            }
            let policy = config.module_policy.get(&slot).copied().unwrap_or_default();
            let problem = |e: Error| format!("engine.modules.{} ({id}): {e}", slot.name());
            let catalog = publication.bundle_catalog();
            if !catalog.bundles().iter().any(|b| b.identity().id == *id) {
                return Err(problem(Error::Missing));
            }
            let official = catalog.is_official(id);
            let mut unary = |spec: &crate::engine::hya_bus::Spec| -> Result<_, String> {
                let operation = publication.bind_pure(id, spec).map_err(problem)?;
                let Some(root) = root else { return Ok(None) };
                let revoked = self
                    .acquire(&config.grants, id, official, None)
                    .map_err(problem)?;
                Ok(Some(Arc::new(Unary {
                    operation,
                    root,
                    binding: policy.binding(id, revoked, Duration::from_millis(1500), 1024),
                })))
            };
            match slot {
                ModuleSlot::Compaction => {
                    if !config.grants.allows(id, official, ContentScope::History) {
                        return Err(problem(Error::Denied));
                    }
                    let decide = publication
                        .bind_pure(id, &wire::compaction_decide())
                        .map_err(|e| format!("{} (decide)", problem(e)))?;
                    let plan = publication
                        .bind_pure_stream(id, &wire::compaction_plan())
                        .map_err(|e| format!("{} (plan)", problem(e)))?;
                    if !decide.same_instance(&plan) {
                        return Err(problem(Error::Incompatible));
                    }
                    let options = super::bundle_config::BundleConfigResolver::new(
                        config_file.into(),
                        BTreeMap::new(),
                    )
                    .with_inline(&user.bundles.inline)
                    .location(id)
                    .and_then(|loc| loc.compaction_options())
                    .map_err(|e| format!("engine.modules.compaction ({id}): {e}"))?;
                    if let Some(root) = root {
                        let revoked = self
                            .acquire(&config.grants, id, official, Some(ContentScope::History))
                            .map_err(problem)?;
                        let rpc = ExternalCompaction {
                            policy: Unary {
                                operation: decide,
                                root,
                                binding: policy.binding(
                                    id,
                                    revoked,
                                    Duration::from_secs(120),
                                    8 << 20,
                                ),
                            },
                            plan,
                            options,
                        };
                        Arc::make_mut(&mut table).compaction = Some(Arc::new(rpc));
                    }
                }
                ModuleSlot::Context => {
                    if !config.grants.allows(id, official, ContentScope::Context) {
                        return Err(problem(Error::Denied));
                    }
                    let operation = publication
                        .bind_pure_stream(id, &wire::context_build())
                        .map_err(problem)?;
                    if let Some(root) = root {
                        let revoked = self
                            .acquire(&config.grants, id, official, Some(ContentScope::Context))
                            .map_err(problem)?;
                        let rpc = Streaming {
                            cache_bytes: policy.cache_bytes.unwrap_or(64 << 20),
                            operation,
                            root,
                            binding: policy.binding(id, revoked, Duration::from_secs(30), 8 << 20),
                        };
                        Arc::make_mut(&mut table).context = Some(Arc::new(rpc));
                    }
                }
                ModuleSlot::Continuation => {
                    let round = publication
                        .bind_pure(id, &wire::continuation_after_round())
                        .map_err(|e| format!("{} (after_round)", problem(e)))?;
                    let turn = publication
                        .bind_pure(id, &wire::continuation_after_turn())
                        .map_err(|e| format!("{} (after_turn)", problem(e)))?;
                    if !round.same_instance(&turn) {
                        return Err(problem(Error::Incompatible));
                    }
                    if let Some(root) = root {
                        let answer_tail =
                            config.grants.allows(id, official, ContentScope::AnswerTail);
                        let revoked = self
                            .acquire(
                                &config.grants,
                                id,
                                official,
                                answer_tail.then_some(ContentScope::AnswerTail),
                            )
                            .map_err(problem)?;
                        let rpc = ContinuationRpc {
                            round: Unary {
                                operation: round,
                                root,
                                binding: policy.binding(
                                    id,
                                    revoked,
                                    Duration::from_millis(1500),
                                    1024,
                                ),
                            },
                            turn,
                        };
                        Arc::make_mut(&mut table).continuation = Some(Continuation {
                            policy: Arc::new(rpc),
                            answer_tail,
                        });
                    }
                }
                ModuleSlot::Tools => {
                    let spec = wire::tools_select();
                    let operation = publication.bind_pure(id, &spec).map_err(problem)?;
                    let stream = match publication.bind_pure_stream(id, &spec) {
                        Ok(stream) if operation.same_instance(&stream) => Some(stream),
                        Ok(_) => return Err(problem(Error::Incompatible)),
                        Err(Error::Unsupported) => None,
                        Err(e) => return Err(problem(e)),
                    };
                    if let Some(root) = root {
                        let revoked = self
                            .acquire(&config.grants, id, official, None)
                            .map_err(problem)?;
                        let policy = Unary {
                            operation,
                            root,
                            binding: policy.binding(id, revoked, Duration::from_secs(5), 1 << 20),
                        };
                        Arc::make_mut(&mut table).tools =
                            Some(Arc::new(Selector { policy, stream }));
                    }
                }
                ModuleSlot::Reasoning => {
                    if let Some(rpc) = unary(&wire::reasoning_resolve())? {
                        Arc::make_mut(&mut table).reasoning = Some(rpc);
                    }
                }
                ModuleSlot::Retry => {
                    if let Some(rpc) = unary(&wire::retry_decide())? {
                        Arc::make_mut(&mut table).retry = Some(rpc);
                    }
                }
                ModuleSlot::Model => {
                    if let Some(rpc) = unary(&wire::model_select())? {
                        Arc::make_mut(&mut table).model = Some(rpc);
                    }
                }
                ModuleSlot::Fallback => {
                    if let Some(rpc) = unary(&wire::fallback_select())? {
                        Arc::make_mut(&mut table).fallback = Some(rpc);
                    }
                }
            }
        }
        Ok(table)
    }
}

fn json(value: &Value) -> Result<Vec<u8>, Error> {
    serde_json::to_vec(value).map_err(|_| Error::BadReply)
}

async fn send(io: &mut Items<'_>, tag: u8, message: impl Message) -> Result<(), Error> {
    io.encode(tag, message.encoded_len(), |buf| message.encode_raw(buf))
        .await
}

struct ContinuationRpc {
    round: Unary,
    turn: BoundOperation,
}

struct ExternalCompaction {
    policy: Unary,
    plan: BoundStream,
    options: Vec<u8>,
}

struct Streaming {
    cache_bytes: usize,
    operation: BoundStream,
    root: SessionId,
    binding: ModuleBinding,
}

struct Selector {
    policy: Unary,
    stream: Option<BoundStream>,
}

struct Unary {
    operation: BoundOperation,
    root: SessionId,
    binding: ModuleBinding,
}

fn failure(error: Error) -> ModuleError {
    // Never pass provider diagnostics to the engine. Only a definite runtime
    // failure permits local recomputation. Unknown grants and lost instances fail closed.
    match error {
        Error::Provider(STATUS_INTERNAL | STATUS_ABORTED | STATUS_UNKNOWN) => {
            ModuleError::ExecutionFailed
        }
        Error::Provider(STATUS_CANCELLED) | Error::Cancelled | Error::Denied => {
            ModuleError::Cancelled
        }
        Error::Provider(STATUS_DEADLINE_EXCEEDED) | Error::Deadline => ModuleError::Timeout,
        Error::Unavailable | Error::Missing => ModuleError::Unavailable,
        Error::Incompatible | Error::Unsupported => ModuleError::Incompatible,
        _ => ModuleError::InvalidDecision,
    }
}

impl ModulePolicy {
    pub(in crate::app) fn binding(
        self,
        id: &str,
        revoked: CancellationToken,
        timeout: Duration,
        max_output_bytes: usize,
    ) -> ModuleBinding {
        ModuleBinding {
            provider: id.to_owned(),
            timeout: self
                .timeout_ms
                .map_or(timeout, |ms| Duration::from_millis(ms.get().into())),
            max_output_bytes: self.max_output_bytes.map_or(max_output_bytes, |v| v.get()),
            fallback: self.on_failure == OnFailure::Builtin,
            revoked,
        }
    }
}

impl Unary {
    fn check(&self, deadline: tokio::time::Instant) -> Result<(), ModuleError> {
        if self.binding.revoked.is_cancelled() {
            return Err(ModuleError::Cancelled);
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(ModuleError::Timeout);
        }
        Ok(())
    }

    async fn call<T: Message + Default>(
        &self,
        request: impl Message,
        remaining: Option<Duration>,
    ) -> Result<T, ModuleError> {
        self.call_on(&self.operation, request, remaining).await
    }

    async fn call_on<T: Message + Default>(
        &self,
        operation: &BoundOperation,
        request: impl Message,
        remaining: Option<Duration>,
    ) -> Result<T, ModuleError> {
        let deadline = self.binding.deadline(remaining);
        let budget = deadline.saturating_duration_since(tokio::time::Instant::now());
        let mono =
            monotonic_ns().saturating_add(u64::try_from(budget.as_nanos()).unwrap_or(u64::MAX));
        self.check(deadline)?;
        let payload = request.encode_to_vec();
        let call = operation.invoke(self.root, self.binding.revoked.clone(), mono, payload);
        let reply = tokio::time::timeout_at(deadline, call)
            .await
            .map_err(|_| ModuleError::Timeout)?
            .map_err(failure)?;
        if reply.len() > self.binding.max_output_bytes {
            return Err(ModuleError::InvalidDecision);
        }
        let result = T::decode(reply.as_slice()).map_err(|_| ModuleError::InvalidDecision)?;
        self.check(deadline)?;
        Ok(result)
    }
}

fn millis(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

impl RetryPolicy for Unary {
    fn binding(&self) -> Option<&ModuleBinding> {
        Some(&self.binding)
    }

    fn decide<'a>(
        &'a self,
        input: &'a RetryInput,
    ) -> BoxFuture<'a, Result<RetryDecision, ModuleError>> {
        Box::pin(async move {
            let failure_class = match input.failure.class {
                RetryFailureClass::Transient => FailureClass::Transient,
                RetryFailureClass::InterruptedBody => FailureClass::InterruptedBody,
                RetryFailureClass::TruncatedBody => FailureClass::TruncatedBody,
            };
            let failure_phase = match input.failure.phase {
                RetryPhase::BeforeStream => FailurePhase::BeforeStream,
                RetryPhase::InStream => FailurePhase::InStream,
            };
            let request = RetryRequest {
                failure_class: failure_class as i32,
                failure_phase: failure_phase as i32,
                http_status: input.failure.http_status.map(u32::from),
                retry_after_ms: input.failure.retry_after.map(millis),
                retries_used: input.retries_used,
                max_retries: input.max_retries,
                suggested_delay_ms: millis(input.suggested_delay),
                max_delay_ms: millis(input.max_delay),
                remaining_budget_ms: input.remaining_budget.map(millis),
            };
            let reply: RetryResponse = self.call(request, input.remaining_budget).await?;
            match reply.decision.ok_or(ModuleError::InvalidDecision)? {
                Decision::Stop(_) => Ok(RetryDecision::Stop),
                Decision::RetryAfter(after) => {
                    let delay =
                        Duration::from_millis(after.delay_ms.ok_or(ModuleError::InvalidDecision)?);
                    if delay > input.max_delay {
                        return Err(ModuleError::InvalidDecision);
                    }
                    Ok(RetryDecision::RetryAfter { delay })
                }
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_access_is_scoped_and_revocation_is_permanent_for_existing_leases()
    -> anyhow::Result<()> {
        let id = "acme/example";
        let mut grants = Grants::default();
        let mut config: ContentGrants = toml::from_str(
            r#"
            [official]
            "acme/example" = ["context", "history"]
            [by_id]
            "acme/example" = ["answer_tail"]
        "#,
        )?;
        let context = grants.acquire(&config, id, true, Some(ContentScope::Context))?;
        let history = grants.acquire(&config, id, true, Some(ContentScope::History))?;
        let tail = grants.acquire(&config, id, false, Some(ContentScope::AnswerTail))?;
        assert!(
            grants
                .acquire(&config, id, false, Some(ContentScope::Context))
                .is_err()
        );
        assert!(
            grants
                .acquire(&config, id, true, Some(ContentScope::AnswerTail))
                .is_err()
        );
        assert!(
            grants
                .acquire(&config, "acme/other", false, Some(ContentScope::AnswerTail))
                .is_err()
        );
        grants.apply_permissions(&config);
        assert!(!context.is_cancelled() && !tail.is_cancelled());
        config.by_id.clear();
        config
            .official
            .insert(id.into(), [ContentScope::History].into());
        grants.apply_permissions(&config);
        assert!(context.is_cancelled() && tail.is_cancelled());
        assert!(!history.is_cancelled());
        config
            .by_id
            .insert(id.into(), [ContentScope::AnswerTail].into());
        let fresh = grants.acquire(&config, id, false, Some(ContentScope::AnswerTail))?;
        assert!(!fresh.is_cancelled() && tail.is_cancelled());
        Ok(())
    }
}
