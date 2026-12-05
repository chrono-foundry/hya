use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

use crate::tool_loader::{Conduit, Slab};
use hya_native_v3_wire::domain::{Event, SessionId};
use hya_native_v3_wire::{ffi::*, rpc::Packet, wire::stream::HookObservation};
use serde::Serialize;

use crate::app::native_v3::LazyLoaded;

struct ResolvedConduit {
    conduit: Conduit,
    encoding: u32,
    max_record_bytes: usize,
}

enum SinkTarget {
    Eager(ResolvedConduit),
    Lazy {
        loaded: Arc<LazyLoaded>,
        conduit_name: String,
        resolved: OnceLock<Result<ResolvedConduit, String>>,
    },
}

pub(in crate::app::native_v3) struct ObservationSink {
    target: SinkTarget,
    dropped: AtomicU64,
    key: AtomicU64,
}

impl ObservationSink {
    pub(in crate::app::native_v3) fn new(conduit: Conduit, encoding: u32) -> Self {
        let max_record_bytes =
            conduit.config().session_byte_cap as usize - size_of::<ConduitRecordHeader>();
        Self {
            target: SinkTarget::Eager(ResolvedConduit {
                conduit,
                encoding,
                max_record_bytes,
            }),
            key: AtomicU64::new(1),
            dropped: AtomicU64::new(0),
        }
    }

    pub(in crate::app::native_v3) fn lazy(loaded: Arc<LazyLoaded>, conduit_name: String) -> Self {
        Self {
            target: SinkTarget::Lazy {
                loaded,
                conduit_name,
                resolved: OnceLock::new(),
            },
            key: AtomicU64::new(1),
            dropped: AtomicU64::new(0),
        }
    }

    fn resolve(&self) -> Result<&ResolvedConduit, &str> {
        match &self.target {
            SinkTarget::Eager(resolved) => Ok(resolved),
            SinkTarget::Lazy {
                loaded,
                conduit_name,
                resolved,
            } => resolved
                .get_or_init(|| {
                    let raw = loaded.get_or_load_sync()?;
                    let id = raw
                        .conduits
                        .iter()
                        .find(|grant| grant.name == *conduit_name)
                        .and_then(|grant| grant.conduit.as_ref())
                        .ok_or_else(|| format!("missing observe conduit {conduit_name:?}"))?
                        .id;
                    let conduit = raw.client().take_conduit(id).map_err(|code| {
                        format!("take observe conduit {conduit_name:?}: status {code}")
                    })?;
                    let max_record_bytes = conduit.config().session_byte_cap as usize
                        - size_of::<ConduitRecordHeader>();
                    Ok(ResolvedConduit {
                        conduit,
                        encoding: raw.encoding as u32,
                        max_record_bytes,
                    })
                })
                .as_ref()
                .map_err(String::as_str),
        }
    }

    #[cfg(test)]
    pub(in crate::app::native_v3) fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    pub(super) fn next_key(&self) -> u64 {
        self.key.fetch_add(1, Ordering::Relaxed)
    }

    pub(in crate::app::native_v3) fn send(
        &self,
        key: u64,
        handle: u64,
        point: &str,
        session: Option<SessionId>,
        value: &impl Serialize,
    ) {
        let resolved = match self.resolve() {
            Ok(resolved) => resolved,
            Err(error) => {
                tracing::warn!(%error, point, "cannot load observe conduit for hook observation");
                return;
            }
        };
        fn encode(
            handle: u64,
            point: &str,
            session: Option<SessionId>,
            value: &impl Serialize,
        ) -> serde_json::Result<HookObservation> {
            Ok(HookObservation {
                handle,
                hook_point_id: point.into(),
                session: session.map(|id| id.to_string()),
                payload_json: serde_json::to_vec(value)?,
            })
        }
        let data = encode(handle, point, session, value)
            .map_err(|error| error.to_string())
            .and_then(|observation| {
                Packet::<_, ()>::new(observation)
                    .encode(resolved.encoding)
                    .map(|packet| packet.message)
                    .map_err(|error| error.to_string())
            });
        match data {
            Ok(data) if data.len() <= resolved.max_record_bytes => {
                let media = if resolved.encoding == ENCODING_PROTOJSON {
                    MEDIA_JSON
                } else {
                    MEDIA_OPAQUE
                };
                let status = resolved.conduit.push_observation(
                    session,
                    key,
                    Slab::new(media, data.into_boxed_slice()),
                );
                if status != STATUS_OK {
                    let total = self.dropped.fetch_add(1, Ordering::Relaxed) + 1;
                    if total.is_power_of_two() {
                        tracing::warn!(%status, total, point, "hook observation dropped");
                    }
                }
            }
            Ok(_) => tracing::warn!(point, "hook observation exceeds the conduit record limit"),
            Err(error) => tracing::warn!(%error, point, "cannot encode hook observation"),
        }
    }
}

pub(super) fn event_kind(event: &Event) -> &'static str {
    match event {
        Event::SessionCreated { .. } => "session_created",
        Event::InitialContextRecorded { .. } => "initial_context_recorded",
        Event::InitialContextInvalidated { .. } => "initial_context_invalidated",
        Event::SessionAgentModelOverrideSet { .. } => "session_agent_model_override_set",
        Event::SessionPermissionModeSet { .. } => "session_permission_mode_set",
        Event::SessionTitled { .. } => "session_titled",
        Event::SessionMetadataSet { .. } => "session_metadata_set",
        Event::SessionArchived { .. } => "session_archived",
        Event::SessionUnarchived { .. } => "session_unarchived",
        Event::SessionEphemeralSet { .. } => "session_ephemeral_set",
        Event::AgentSwitched { .. } => "agent_switched",
        Event::ModelSwitched { .. } => "model_switched",
        Event::CommandExecuted { .. } => "command_executed",
        Event::MessageStarted { .. } => "message_started",
        Event::TurnBindingRecorded { .. } => "turn_binding_recorded",
        Event::UserPromptContextRecorded { .. } => "user_prompt_context_recorded",
        Event::MessageFinished { .. } => "message_finished",
        Event::PartDeleted { .. } => "part_deleted",
        Event::StepStarted { .. } => "step_started",
        Event::StepFinished { .. } => "step_finished",
        Event::PermissionBatchDecided { .. } => "permission_batch_decided",
        Event::PermissionGrantIssued { .. } => "permission_grant_issued",
        Event::PermissionGrantBudgetChanged { .. } => "permission_grant_budget_changed",
        Event::PermissionGrantRevoked { .. } => "permission_grant_revoked",
        Event::TextStart { .. } => "text_start",
        Event::TextDelta { .. } => "text_delta",
        Event::TextReplace { .. } => "text_replace",
        Event::TextEnd { .. } => "text_end",
        Event::ReasoningStart { .. } => "reasoning_start",
        Event::ReasoningDelta { .. } => "reasoning_delta",
        Event::ReasoningEnd { .. } => "reasoning_end",
        Event::ReasoningReplace { .. } => "reasoning_replace",
        Event::ToolInputStart { .. } => "tool_input_start",
        Event::ToolInputDelta { .. } => "tool_input_delta",
        Event::ToolCallRequested { .. } => "tool_call_requested",
        Event::ToolResult { .. } => "tool_result",
        Event::ToolError { .. } => "tool_error",
        Event::ToolPartUpdated { .. } => "tool_part_updated",
        Event::ContextCompacted { .. } => "context_compacted",
        Event::SessionForked { .. } => "session_forked",
        Event::UsageRecorded { .. } => "usage_recorded",
        Event::TodosUpdated { .. } => "todos_updated",
        Event::FilesChanged { .. } => "files_changed",
        Event::FilesObserved { .. } => "files_observed",
        Event::SessionReverted { .. } => "session_reverted",
        Event::SessionUnreverted { .. } => "session_unreverted",
        Event::Error { .. } => "error",
        Event::Extension { .. } => "extension",
    }
}
