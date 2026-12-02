#![allow(clippy::unwrap_used)]

use super::*;
use hya_proto::event::{CompactionStrategy, StepCut};
use hya_proto::{AgentName, Envelope, Event, EventSeq, SessionId, ToolCallId, ToolName};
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
            output: json!({"content": "data"}),
            time_ms: 1,
            authorization: None,
        });
        part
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
        let request = self.cache.take_messages();
        assert_eq!(
            serde_json::to_vec(&request).unwrap(),
            serde_json::to_vec(&expected).unwrap()
        );
        self.cache.reclaim_messages(request);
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
