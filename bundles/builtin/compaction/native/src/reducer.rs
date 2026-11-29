//! ABI v2 [`ProjectionReducer`] for `hya/compaction` `Event::Extension` records.

use std::collections::BTreeMap;

use hya_runtime_abi::{
    ExtensionEventContext, HostError, ProjectionReducer, StateEdit, ToolOutputOverride,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::events::{
    BUNDLE_COMPACTION, CompactionEvent, ContextEvicted, ContextStatusProjection, EvictedPart,
};

const STATE_FIELDS: &[&str] = &["context_status", "evicted_parts", "last_eviction"];

/// Compact, deterministic state folded under `Projection::extensions["hya/compaction"]`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompactionReducerState {
    /// Latest window-occupancy report from `context_status`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_status: Option<ContextStatusProjection>,
    /// Evicted tool part notices keyed by `PartId` string.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub evicted_parts: BTreeMap<String, String>,
    /// Latest `context_evicted` pass summary, when any eviction occurred.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_eviction: Option<LastEvictionSummary>,
}

/// Summary metrics of the most recent `context_evicted` event.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LastEvictionSummary {
    /// Number of tool outputs evicted in this pass.
    pub evicted_parts: u32,
    /// Estimated token occupancy before eviction.
    pub tokens_before: u64,
    /// Estimated token occupancy after eviction.
    pub tokens_after: u64,
    /// Compaction threshold active during eviction.
    pub threshold: u64,
}

/// ABI v2 [`ProjectionReducer`] folding `hya/compaction` `Event::Extension` records.
#[derive(Clone, Copy, Debug, Default)]
pub struct CompactionProjectionReducer;

impl ProjectionReducer for CompactionProjectionReducer {
    fn bundle_id(&self) -> &str {
        BUNDLE_COMPACTION
    }

    fn initial_state(&self) -> Value {
        json!({})
    }

    fn apply(&self, state: &mut Value, event: &ExtensionEventContext) -> Result<(), HostError> {
        let Some(ext) = CompactionEvent::from_parts(&event.bundle, &event.kind, &event.payload)
        else {
            return Ok(());
        };

        let mut edit = StateEdit::new(state)?;
        match ext {
            CompactionEvent::ContextStatus(status) => {
                edit.set_field("context_status", &status)?;
            }
            CompactionEvent::ContextEvicted(ContextEvicted {
                evicted_parts,
                parts,
                tokens_before,
                tokens_after,
                threshold,
            }) => {
                for EvictedPart { part, notice } in parts {
                    edit.put("evicted_parts", &part.to_string(), &notice)?;
                }
                edit.set_field(
                    "last_eviction",
                    &LastEvictionSummary {
                        evicted_parts,
                        tokens_before,
                        tokens_after,
                        threshold,
                    },
                )?;
            }
        }
        edit.finish(STATE_FIELDS);
        Ok(())
    }

    /// Every `context_evicted` notice replaces its tool part's output in later
    /// requests.
    fn tool_output_overrides(&self, event: &ExtensionEventContext) -> Vec<ToolOutputOverride> {
        match CompactionEvent::from_parts(&event.bundle, &event.kind, &event.payload) {
            Some(CompactionEvent::ContextEvicted(evicted)) => evicted
                .parts
                .into_iter()
                .map(|EvictedPart { part, notice }| ToolOutputOverride {
                    part,
                    output: notice,
                })
                .collect(),
            _ => Vec::new(),
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use hya_proto::context_tokens::{TokenAccountingMode, TokenSource};
    use hya_proto::{EventSeq, PartId, SessionId};

    use super::*;

    fn ext_ctx(session: SessionId, seq: u64, event: CompactionEvent) -> ExtensionEventContext {
        let hya_proto::Event::Extension {
            bundle,
            kind,
            payload,
            ..
        } = event.into_event(session)
        else {
            unreachable!("CompactionEvent always produces Event::Extension");
        };
        ExtensionEventContext {
            session,
            seq: EventSeq(seq),
            ts_millis: 0,
            bundle,
            kind,
            payload,
        }
    }

    #[test]
    fn in_place_reducer_matches_typed_state_across_evictions_and_status_updates() {
        let reducer = CompactionProjectionReducer;
        let session = SessionId::new();
        let mut state = reducer.initial_state();
        let mut typed = CompactionReducerState::default();

        let p1 = PartId::new();
        let p2 = PartId::new();
        let p3 = PartId::new();

        // 1. Initial status update on empty state.
        let s1 = ContextStatusProjection {
            tokens: 1_200,
            source: TokenSource::Estimate,
            mode: TokenAccountingMode::Auto,
            threshold: 8_000,
        };
        reducer
            .apply(
                &mut state,
                &ext_ctx(session, 1, CompactionEvent::ContextStatus(s1)),
            )
            .unwrap();
        typed.context_status = Some(s1);
        assert_eq!(
            serde_json::to_string(&state).unwrap(),
            serde_json::to_string(&typed).unwrap()
        );

        // 2. Eviction adds multiple parts + last_eviction.
        let ev1 = ContextEvicted {
            evicted_parts: 2,
            parts: vec![
                EvictedPart {
                    part: p2,
                    notice: "notice-2".into(),
                },
                EvictedPart {
                    part: p1,
                    notice: "notice-1".into(),
                },
            ],
            tokens_before: 9_000,
            tokens_after: 5_000,
            threshold: 8_000,
        };
        reducer
            .apply(
                &mut state,
                &ext_ctx(session, 2, CompactionEvent::ContextEvicted(ev1)),
            )
            .unwrap();
        typed
            .evicted_parts
            .insert(p2.to_string(), "notice-2".into());
        typed
            .evicted_parts
            .insert(p1.to_string(), "notice-1".into());
        typed.last_eviction = Some(LastEvictionSummary {
            evicted_parts: 2,
            tokens_before: 9_000,
            tokens_after: 5_000,
            threshold: 8_000,
        });
        assert_eq!(
            serde_json::to_string(&state).unwrap(),
            serde_json::to_string(&typed).unwrap()
        );

        // 3. Subsequent status updates mutate `context_status` in place while preserving sorted `evicted_parts`.
        for round in 3..=10u64 {
            let status = ContextStatusProjection {
                tokens: 5_000 + round * 100,
                source: TokenSource::Provider,
                mode: TokenAccountingMode::Provider,
                threshold: 8_000,
            };
            reducer
                .apply(
                    &mut state,
                    &ext_ctx(session, round, CompactionEvent::ContextStatus(status)),
                )
                .unwrap();
            typed.context_status = Some(status);
            assert_eq!(
                serde_json::to_string(&state).unwrap(),
                serde_json::to_string(&typed).unwrap()
            );
        }

        // 4. Second eviction merges another part in sorted order.
        let ev2 = ContextEvicted {
            evicted_parts: 1,
            parts: vec![EvictedPart {
                part: p3,
                notice: "notice-3".into(),
            }],
            tokens_before: 8_500,
            tokens_after: 6_200,
            threshold: 8_000,
        };
        reducer
            .apply(
                &mut state,
                &ext_ctx(session, 11, CompactionEvent::ContextEvicted(ev2)),
            )
            .unwrap();
        typed
            .evicted_parts
            .insert(p3.to_string(), "notice-3".into());
        typed.last_eviction = Some(LastEvictionSummary {
            evicted_parts: 1,
            tokens_before: 8_500,
            tokens_after: 6_200,
            threshold: 8_000,
        });
        assert_eq!(
            serde_json::to_string(&state).unwrap(),
            serde_json::to_string(&typed).unwrap()
        );
    }
}
