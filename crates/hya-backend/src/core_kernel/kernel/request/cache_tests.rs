#![allow(clippy::unwrap_used)]

use super::*;
use crate::tool::rewrite::ModelWindow;
use hya_native_v3_wire::domain::context::ReasoningReplayPolicy;
use hya_native_v3_wire::domain::context_tokens::TokenAccountingMode;
use hya_native_v3_wire::domain::event::{CompactionStrategy, StepCut};
use hya_native_v3_wire::domain::{
    AgentName, Envelope, Event, EventSeq, SessionId, ToolCallId, ToolName,
};
use hya_native_v3_wire::domain::{TokenUsage, ToolSchema, UsagePurpose};
use serde_json::json;

struct History {
    session: SessionId,
    projection: Projection,
    agent: AgentName,
    model: ModelRef,
    cache: RenderedTranscriptCache,
    tail: Vec<TranscriptChange>,
}

impl History {
    fn new() -> Self {
        Self {
            session: SessionId::new(),
            projection: Projection::default(),
            agent: AgentName::new(super::super::super::AGENT),
            model: ModelRef::new("primary/model"),
            cache: RenderedTranscriptCache::default(),
            tail: Vec::new(),
        }
    }

    fn push(&mut self, event: Event) {
        let env = Envelope {
            seq: EventSeq(self.projection.last_seq + 1),
            // Same timestamp for all writes: time_updated is not a revision.
            ts_millis: 1,
            event,
        };
        self.projection.apply(&env);
        self.tail.extend(TranscriptChange::from_event(&env.event));
    }

    fn message(&mut self, role: Role, model: Option<ModelRef>) -> MessageId {
        let message = MessageId::new();
        self.push(Event::MessageStarted {
            session: self.session,
            message,
            role,
            agent: None,
            model,
        });
        message
    }

    fn text(&mut self, message: MessageId, text: &str) -> PartId {
        let part = PartId::new();
        self.push(Event::TextStart {
            session: self.session,
            message,
            part,
        });
        self.push(Event::TextDelta {
            session: self.session,
            message,
            part,
            delta: text.into(),
        });
        part
    }

    fn step(&mut self, message: MessageId, step: u32) {
        self.push(Event::StepStarted {
            session: self.session,
            message,
            step,
            view: None,
        });
    }

    fn tool(&mut self, message: MessageId) -> PartId {
        let part = PartId::new();
        self.tool_result(message, part, json!({"content": "data"}));
        part
    }

    fn tool_result(&mut self, message: MessageId, part: PartId, output: Value) {
        let call = ToolCallId::new();
        self.push(Event::ToolCallRequested {
            session: self.session,
            message,
            part,
            call,
            name: ToolName::new("read"),
            input: json!({"path": "a.rs"}),
            provider_data: None,
        });
        self.push(Event::ToolResult {
            session: self.session,
            message,
            part,
            call,
            output,
            time_ms: 1,
            authorization: None,
        });
    }

    fn check(&mut self) -> &[Message] {
        let attachments = AttachmentData::new();
        let expected =
            projection_to_messages(&self.agent, &self.projection, &self.model, &attachments);
        self.cache.update(
            &self.agent,
            &self.projection,
            &self.model,
            &attachments,
            self.cache.seq().map(|_| self.tail.as_slice()),
        );
        // Exercise the same buffer handoff as a live round.
        let messages = self.cache.take_messages();
        assert_eq!(
            serde_json::to_vec(&messages).unwrap(),
            serde_json::to_vec(&expected).unwrap()
        );
        let request = request_with_messages("system", Vec::new(), &self.model, messages, None);
        let golden = request_with_messages("system", Vec::new(), &self.model, expected, None);
        let cut = request.messages.len();
        assert_eq!(
            self.cache.request_sha256(&request, Some(0), cut).unwrap(),
            super::super::request_sha256(&golden).unwrap(),
        );
        assert_token_parity(&self.cache, &request, Some(cut));
        self.cache.reclaim_messages(request.messages);
        self.tail.clear();
        self.cache.messages()
    }
}

#[test]
fn tool_steps_share_earlier_part_buffers_and_clear_previous_step_boundary() {
    let mut h = History::new();
    let message = h.message(Role::Assistant, None);
    h.step(message, 0);
    h.text(message, "analysis before a tool call");
    h.tool(message);
    let text_ptr = |messages: &[Message]| match &messages[0] {
        Message::Assistant { parts, .. } => match &parts[0] {
            Part::Text { text, .. } => text.as_ptr(),
            _ => panic!("missing text"),
        },
        _ => panic!("missing assistant"),
    };
    let first = text_ptr(h.check());
    h.step(message, 1);
    h.tool(message);
    assert_eq!(text_ptr(h.check()), first);
    let next = h.message(Role::Assistant, None);
    assert!(matches!(
        h.check()[0],
        Message::Assistant {
            last_step_start: None,
            ..
        }
    ));
    h.step(next, 0);
    h.text(next, "next turn");
    assert_eq!(text_ptr(h.check()), first);
}

#[test]
fn transient_notices_expire_on_parts_and_partless_continuations() {
    let mut h = History::new();
    let assistant = h.message(Role::Assistant, None);
    h.text(assistant, "first response");
    for text in [
        CRITERIA_CHECKPOINT,
        "HEADLESS RUN — FINAL stage",
        REASONING_DEADLINE_NOTICE_PREFIX,
    ] {
        let notice = h.message(Role::System, None);
        h.text(notice, text);
        assert!(h.check().iter().any(|m| m.id() == notice));
        h.text(assistant, "response to the notice");
        assert!(h.check().iter().all(|m| m.id() != notice));
    }
    let dropped = h.message(Role::System, None);
    h.text(dropped, REASONING_DEADLINE_NOTICE_PREFIX);
    assert!(h.check().iter().any(|m| m.id() == dropped));
    let continuation = h.message(Role::System, None);
    h.text(continuation, super::super::super::COMPLETION_CHECK);
    let rendered = h.check();
    assert!(rendered.iter().any(|m| m.id() == continuation));
    assert!(rendered.iter().all(|m| m.id() != dropped));
}

#[test]
fn historical_eviction_revisions_replace_and_restore_tool_output() {
    let mut h = History::new();
    let earlier = h.message(Role::Assistant, None);
    h.tool(earlier);
    h.message(Role::Assistant, None);
    h.check();
    for notice in [Some("evicted"), Some("updated"), None] {
        h.push(Event::Extension {
            session: h.session,
            bundle: "test".into(),
            kind: "replace_tool_outputs".into(),
            payload: json!(null),
        });
        // Emulate an extension reducer changing the tool part in place.
        let PartProjection::Tool {
            eviction_notice, ..
        } = &mut h.projection.session.messages[0].parts[0]
        else {
            panic!("missing tool");
        };
        *eviction_notice = notice.map(str::to_owned);
        h.check();
    }
}

#[test]
fn rewrite_moves_marker_folds_parts_and_keeps_the_surviving_suffix() {
    let mut h = History::new();
    let old = h.message(Role::User, None);
    h.text(old, "fold this");
    let head = h.message(Role::User, None);
    h.text(head, "keep this");
    let assistant = h.message(Role::Assistant, None);
    h.step(assistant, 0);
    let through_part = h.tool(assistant);
    h.step(assistant, 1);
    let retained = h.text(assistant, "keep this step");
    h.check();

    let marker = h.message(Role::System, None);
    let marker_text = h.text(marker, &format!("{COMPACT_CONTEXT_MARKER} folded"));
    h.push(Event::ContextCompacted {
        session: h.session,
        message: marker,
        strategy: CompactionStrategy::Rewrite,
        from_message: old,
        to_message: assistant,
        folded_count: 1,
        input_tokens_est: 100,
        threshold: 80,
        step_cut: Some(StepCut {
            through_part,
            kept_head: head,
        }),
    });
    let rendered = h.check();
    assert_eq!(rendered[0].id(), marker);
    assert!(matches!(
        rendered[2],
        Message::Assistant {
            last_step_start: Some(0),
            ..
        }
    ));
    h.push(Event::TextReplace {
        session: h.session,
        message: assistant,
        part: retained,
        text: "same-step rewrite".into(),
    });
    h.check();
    h.push(Event::TextReplace {
        session: h.session,
        message: marker,
        part: marker_text,
        text: "ordinary system text".into(),
    });
    assert_eq!(h.check()[0].id(), old);
}

#[test]
fn fallback_model_refreshes_only_history_without_a_served_model() {
    let mut h = History::new();
    let unknown = h.message(Role::Assistant, None);
    h.text(unknown, "old un-attributed response");
    let served = h.message(Role::Assistant, Some(ModelRef::new("served/model")));
    h.tool(served);
    h.check();
    h.model = ModelRef::new("fallback/model");
    let messages = h.check();
    assert!(
        matches!(&messages[0], Message::Assistant { model, .. } if model.as_str() == "fallback/model")
    );
    assert!(
        matches!(&messages[1], Message::Assistant { model, .. } if model.as_str() == "served/model")
    );
}

fn assert_token_parity(
    cache: &RenderedTranscriptCache,
    request: &CompletionRequest,
    unchanged: Option<usize>,
) {
    let mut estimate = cache.request_tokens(request, unchanged, None);
    for (i, policy) in [
        ReasoningReplayPolicy::SignedCurrentTurn,
        ReasoningReplayPolicy::ReasoningContent,
        ReasoningReplayPolicy::ProviderData,
        ReasoningReplayPolicy::GoogleThought,
        ReasoningReplayPolicy::None,
    ]
    .into_iter()
    .enumerate()
    {
        for images in [true, false, true] {
            let window = ModelWindow {
                max_context: 100_000 + i as u32,
                usage_reporting: images,
                reasoning_replay: policy,
                sends_tool_images: images,
            };
            for mode in [
                TokenAccountingMode::Estimate,
                TokenAccountingMode::Auto,
                TokenAccountingMode::Provider,
            ] {
                let reference = TokenAccounting::new(mode).with_tool_images(images);
                let expected = reference.estimate_request(
                    &request.messages,
                    request.system.as_deref(),
                    &request.tools,
                    policy,
                );
                assert_eq!(estimate.estimate(request, window), expected);
                if unchanged == Some(request.messages.len())
                    && let Some(pressure) = cache.token_totals().pressure(window, mode)
                {
                    let measured = reference
                        .tokens_in_use_with_reasoning_policy(
                            &request.messages,
                            window.usage_reporting,
                            policy,
                        )
                        .tokens;
                    let expected_pressure = if mode == TokenAccountingMode::Auto {
                        measured.max(
                            reference.estimate_with_reasoning_policy(&request.messages, policy),
                        )
                    } else {
                        measured
                    };
                    assert_eq!(pressure, expected_pressure);
                }
            }
        }
    }
}

#[test]
fn golden_signed_reasoning_and_usage_anchor_follow_the_current_turn() {
    let mut h = History::new();
    let user = h.message(Role::User, None);
    h.text(user, "first prompt");
    let assistant = h.message(Role::Assistant, None);
    h.step(assistant, 0);
    let part = PartId::new();
    h.push(Event::ReasoningStart {
        session: h.session,
        message: assistant,
        part,
        reason: None,
    });
    h.push(Event::ReasoningDelta {
        session: h.session,
        message: assistant,
        part,
        delta: "thinking through the request".repeat(8),
    });
    h.push(Event::ReasoningEnd {
        session: h.session,
        message: assistant,
        part,
        provider_data: Some(json!({"type": "thinking", "signature": "opaque"})),
    });
    h.check();
    for (step, input) in [50, 5_000, 2].into_iter().enumerate() {
        h.push(Event::UsageRecorded {
            session: h.session,
            message: Some(assistant),
            step: Some(step as u32),
            model: h.model.clone(),
            purpose: UsagePurpose::Turn,
            tokens: TokenUsage {
                input,
                cache_read: 10,
                cache_write: 5,
                ..Default::default()
            },
        });
        h.check();
    }
    let notice = h.message(Role::System, None);
    h.text(notice, "HEADLESS RUN — clock: 60s");
    h.check();
    let next = h.message(Role::User, None);
    h.text(next, "new user boundary");
    h.check();
    let next_assistant = h.message(Role::Assistant, None);
    h.text(next_assistant, "after the reporting assistant");
    h.check();
}

#[test]
fn golden_image_budget_moves_with_the_last_step_and_replayed_ids() {
    let mut h = History::new();
    let assistant = h.message(Role::Assistant, None);
    h.step(assistant, 0);
    let part = PartId::new();
    h.tool_result(
        assistant,
        part,
        json!({
            "output": "images",
            "attachments": [
                {"mime":"image/png","url":"X".repeat(2 * 1024 * 1024)},
                {"mime":"image/gif","url":"Y"}
            ],
            "metadata":{"attachmentsTruncated":true}
        }),
    );
    h.check();
    h.step(assistant, 1);
    h.tool_result(
        assistant,
        PartId::new(),
        json!({
            "output":"new image", "attachments":[{"mime":"image/png","url":"Z"}]
        }),
    );
    h.check();
    let next = h.message(Role::Assistant, None);
    h.step(next, 0);
    h.tool_result(
        next,
        part,
        json!({"output": "an imported call reusing an ID"}),
    );
    h.check();
    let window = ModelWindow {
        max_context: 100_000,
        usage_reporting: false,
        reasoning_replay: ReasoningReplayPolicy::None,
        sends_tool_images: true,
    };
    let totals = h.cache.token_totals();
    assert!(
        totals
            .pressure(window, TokenAccountingMode::Estimate)
            .is_none()
    );
    assert!(
        totals
            .pressure(
                ModelWindow {
                    sends_tool_images: false,
                    ..window
                },
                TokenAccountingMode::Estimate
            )
            .is_some()
    );
}

#[test]
fn golden_request_edits_invalidate_only_known_prefixes() {
    let mut h = History::new();
    let user = h.message(Role::User, None);
    h.text(user, "stable user history");
    let assistant = h.message(Role::Assistant, None);
    h.text(assistant, "trailing assistant");
    h.check();
    let messages = h.cache.take_messages();
    let mut request = request_with_messages("system", Vec::new(), &h.model, messages, None);
    let original = super::super::request_sha256(&request).unwrap();
    request.max_output_tokens = Some(1);
    assert_eq!(
        h.cache.request_sha256(&request, Some(0), 2).unwrap(),
        original
    );
    let last = request.messages.pop().unwrap();
    request.messages.push(Message::System {
        id: last.id(),
        content: "chat params edited the last message".into(),
    });
    assert_token_parity(&h.cache, &request, Some(1));
    assert_eq!(
        h.cache.request_sha256(&request, Some(0), 1).unwrap(),
        super::super::request_sha256(&request).unwrap()
    );
    request.system = Some("hook instructions".into());
    request.tools.push(ToolSchema {
        name: "hook_tool".into(),
        description: "patched schemas".into(),
        input_schema: json!({"type":"object"}),
        output_schema: None,
    });
    request.messages.clear();
    assert_token_parity(&h.cache, &request, None);
    assert_eq!(
        h.cache.request_sha256(&request, None, 0).unwrap(),
        super::super::request_sha256(&request).unwrap()
    );
}
