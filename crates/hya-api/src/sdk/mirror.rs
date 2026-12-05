use std::collections::{BTreeMap, HashSet};

use crate::v2::{self as pb, part_info::Kind as PK, stream_event::Payload as P};
use serde_json::Value;

#[derive(Default)]
pub struct SessionMirror {
    msgs: BTreeMap<String, pb::MessageInfo>,
    durable: HashSet<String>,
    lost: HashSet<String>,
    exts: BTreeMap<String, Value>,
    ext_evs: Vec<pb::ExtensionEvent>,
    pub last_seq: u64,
}

macro_rules! cp {
    ($d:expr, $s:expr; $($f:ident),+ $(,)?) => { $(if !$s.$f.is_empty() { $d.$f.clone_from(&$s.$f); })+ };
}

impl SessionMirror {
    #[must_use]
    pub fn from_messages(messages: Vec<pb::MessageInfo>, last_seq: u64) -> Self {
        let mut m = Self {
            last_seq,
            ..Self::default()
        };
        for msg in messages {
            for p in &msg.parts {
                let pend = matches!(&p.kind, Some(PK::ToolCall(t)) if t.state == pb::ToolExecutionState::Pending as i32 && t.input_json.is_empty());
                (if pend { &mut m.lost } else { &mut m.durable }).insert(p.id.clone());
            }
            m.msgs.insert(msg.id.clone(), msg);
        }
        m
    }

    #[must_use]
    pub fn from_session(s: &pb::SessionInfo, messages: Vec<pb::MessageInfo>) -> Self {
        let mut m = Self::from_messages(messages, s.last_seq);
        m.seed_extensions(s.extensions.as_ref());
        m
    }

    pub fn seed_extensions(&mut self, ext: Option<&crate::protobuf::Struct>) {
        self.exts.clear();
        if let Some(Ok(Value::Object(map))) = ext.map(serde_json::to_value) {
            self.exts.extend(map);
        }
    }

    #[must_use]
    pub fn extensions(&self) -> &BTreeMap<String, Value> {
        &self.exts
    }
    #[must_use]
    pub fn extension(&self, b: &str) -> Option<&Value> {
        self.exts.get(b)
    }
    #[must_use]
    pub fn extension_events(&self) -> &[pb::ExtensionEvent] {
        &self.ext_evs
    }
    #[must_use]
    pub fn message(&self, id: &str) -> Option<&pb::MessageInfo> {
        self.msgs.get(id)
    }
    #[must_use]
    pub fn messages(&self) -> Vec<&pb::MessageInfo> {
        self.msgs.values().collect()
    }

    fn part_mut(&mut self, msg: &str, id: &str) -> Option<&mut PK> {
        let parts = &mut self.msgs.get_mut(msg)?.parts;
        parts.iter_mut().find(|p| p.id == id)?.kind.as_mut()
    }

    fn text_mut(&mut self, msg: &str, id: &str) -> Option<&mut String> {
        match self.part_mut(msg, id)? {
            PK::Text(t) => Some(&mut t.text),
            PK::Reasoning(r) => Some(&mut r.text),
            PK::ToolCall(t) => Some(&mut t.input_json),
            _ => None,
        }
    }

    fn mark_dur(&mut self, id: &str) {
        self.durable.insert(id.into());
        self.lost.remove(id);
    }

    pub fn apply(&mut self, frame: &pb::StreamFrame) -> bool {
        match &frame.frame {
            Some(pb::stream_frame::Frame::Resync(r)) => {
                for p in self.msgs.values_mut().flat_map(|m| &mut m.parts) {
                    if !self.durable.contains(&p.id) {
                        self.lost.insert(p.id.clone());
                        if let Some(PK::ToolCall(t)) = &mut p.kind {
                            t.input_json.clear();
                        }
                    }
                }
                self.last_seq = r.last_seq;
                true
            }
            Some(pb::stream_frame::Frame::Event(ev)) => {
                if ev.seq != 0 {
                    if ev.seq <= self.last_seq {
                        return false;
                    }
                    self.last_seq = ev.seq;
                }
                if matches!(ev.payload, Some(P::SessionReverted(_))) {
                    return true;
                }
                self.apply_event(ev);
                false
            }
            None => false,
        }
    }

    fn apply_event(&mut self, ev: &pb::StreamEvent) {
        let Some(payload) = &ev.payload else { return };
        let dur = ev.seq != 0;
        match payload {
            P::MessageStarted(s) => {
                let m = self.msgs.entry(s.message.clone()).or_default();
                (m.id, m.role) = (s.message.clone(), s.role);
                cp!(m, s; agent, model);
                if m.session.is_empty() {
                    m.session.clone_from(&ev.session);
                }
                if m.time_created.is_none() {
                    m.time_created.clone_from(&ev.time_recorded);
                }
                m.time_updated.clone_from(&ev.time_recorded);
            }
            P::MessageFinished(f) => {
                if let Some(m) = self.msgs.get_mut(&f.message) {
                    (m.finish, m.finish_cause) = (f.finish, f.cause);
                    m.time_updated.clone_from(&ev.time_recorded);
                }
            }
            P::PartStarted(s) => {
                if dur && s.kind != "tool_call" {
                    self.durable.insert(s.part.clone());
                }
                if let Some(m) = self.msgs.get_mut(&s.message)
                    && !m.parts.iter().any(|p| p.id == s.part)
                {
                    let kind = match s.kind.as_str() {
                        "text" => Some(PK::Text(Default::default())),
                        "reasoning" => Some(PK::Reasoning(Default::default())),
                        "tool_call" => Some(PK::ToolCall(pb::ToolCallPart {
                            tool: s.tool.clone(),
                            call_id: s.call_id.clone(),
                            state: pb::ToolExecutionState::Pending as i32,
                            ..Default::default()
                        })),
                        _ => None,
                    };
                    m.parts.push(pb::PartInfo {
                        id: s.part.clone(),
                        kind,
                    });
                }
            }
            P::PartAppended(a)
                if dur || (!self.durable.contains(&a.part) && !self.lost.contains(&a.part)) =>
            {
                if let Some(t) = self.text_mut(&a.message, &a.part) {
                    t.push_str(&a.text_delta);
                }
            }
            P::PartReplaced(r) => {
                if dur {
                    self.mark_dur(&r.part);
                }
                if let Some(t) = self.text_mut(&r.message, &r.part) {
                    t.clone_from(&r.text);
                }
            }
            P::PartsAdded(a) => {
                if let Some(m) = self.msgs.get_mut(&a.message) {
                    for p in &a.parts {
                        if !m.parts.iter().any(|x| x.id == p.id) {
                            m.parts.push(p.clone());
                        }
                    }
                }
            }
            P::PartDeleted(d) => {
                if let Some(m) = self.msgs.get_mut(&d.message) {
                    m.parts.retain(|p| p.id != d.part);
                }
                self.durable.remove(&d.part);
                self.lost.remove(&d.part);
            }
            P::ToolStateChanged(c) => {
                if dur && !c.input_json.is_empty() {
                    self.mark_dur(&c.part);
                }
                if let Some(PK::ToolCall(t)) = self.part_mut(&c.message, &c.part) {
                    t.state = c.state;
                    cp!(t, c; call_id, tool, input_json, output_json, error_code, error_message);
                    if c.duration_ms != 0 {
                        t.duration_ms = c.duration_ms;
                    }
                }
            }
            P::ExtensionEvent(ext) => self.ext_evs.push(ext.clone()),
            P::ErrorReported(e) => {
                if let Some(m) = self.msgs.get_mut(&e.message) {
                    m.error = Some(pb::MessageError {
                        code: e.code.clone(),
                        message: e.error_message.clone(),
                    });
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;

    fn frame_at(seq: u64, secs: Option<i64>, p: P) -> pb::StreamFrame {
        let time_recorded = secs.map(|s| {
            let mut ts = pb::StreamEvent::default().time_recorded.unwrap_or_default();
            ts.seconds = s;
            ts
        });
        pb::StreamFrame {
            frame: Some(pb::stream_frame::Frame::Event(pb::StreamEvent {
                seq,
                session: "s".into(),
                time_recorded,
                payload: Some(p),
            })),
        }
    }
    fn frame(seq: u64, p: P) -> pb::StreamFrame {
        frame_at(seq, None, p)
    }
    fn started(part: &str) -> P {
        P::PartStarted(pb::PartStarted {
            message: "m".into(),
            part: part.into(),
            kind: "text".into(),
            ..Default::default()
        })
    }
    fn appended(part: &str, d: &str) -> P {
        P::PartAppended(pb::PartAppended {
            message: "m".into(),
            part: part.into(),
            text_delta: d.into(),
        })
    }
    fn text_of(m: &SessionMirror) -> Vec<(String, String)> {
        m.messages()[0]
            .parts
            .iter()
            .map(|p| {
                (
                    p.id.clone(),
                    match &p.kind {
                        Some(PK::Text(t)) => t.text.clone(),
                        _ => String::new(),
                    },
                )
            })
            .collect()
    }

    #[test]
    fn mirror_folds_lifecycle_parts_attachments_deletions_and_revert() {
        let mut m = SessionMirror::default();
        m.apply(&frame_at(
            1,
            Some(10),
            P::MessageStarted(pb::MessageStarted {
                message: "m".into(),
                role: pb::Role::Assistant as i32,
                agent: "hya-plan".into(),
                model: "fake/beta".into(),
            }),
        ));
        m.apply(&frame(0, started("p")));
        m.apply(&frame(0, appended("p", "Hel")));
        m.apply(&frame(0, appended("p", "lo")));
        m.apply(&frame(2, started("p")));
        assert_eq!(text_of(&m), vec![("p".into(), "Hello".into())]);
        m.apply(&frame(
            3,
            P::PartReplaced(pb::PartReplaced {
                message: "m".into(),
                part: "p".into(),
                text: "Hello, world".into(),
            }),
        ));
        m.apply(&frame(0, appended("p", " stale")));
        m.apply(&frame(3, appended("p", "!!")));
        assert_eq!(text_of(&m), vec![("p".into(), "Hello, world".into())]);
        let att = pb::PartInfo {
            id: "a".into(),
            kind: Some(PK::Attachment(pb::AttachmentPart {
                name: "pixel.png".into(),
                mime: "image/png".into(),
                size: 4,
                ..Default::default()
            })),
        };
        m.apply(&frame(
            4,
            P::PartsAdded(pb::PartsAdded {
                message: "m".into(),
                parts: vec![att.clone(), att],
            }),
        ));
        m.apply(&frame(5, started("cut")));
        m.apply(&frame(
            6,
            P::PartDeleted(pb::PartDeleted {
                message: "m".into(),
                part: "cut".into(),
            }),
        ));
        m.apply(&frame(0, appended("cut", "stale")));
        m.apply(&frame(
            7,
            P::ErrorReported(pb::ErrorReported {
                message: "m".into(),
                code: "provider_error".into(),
                error_message: "bad".into(),
            }),
        ));
        m.apply(&frame_at(
            8,
            Some(12),
            P::MessageFinished(pb::MessageFinished {
                message: "m".into(),
                finish: pb::FinishReason::Error as i32,
                usage: None,
                cause: pb::FinishCause::ProviderError as i32,
            }),
        ));
        let msg = m.message("m").unwrap();
        assert_eq!(
            (
                msg.agent.as_str(),
                msg.model.as_str(),
                msg.parts.len(),
                m.last_seq
            ),
            ("hya-plan", "fake/beta", 2, 8)
        );
        assert_eq!(
            (
                msg.time_created.as_ref().unwrap().seconds,
                msg.time_updated.as_ref().unwrap().seconds
            ),
            (10, 12)
        );
        assert_eq!(msg.error.as_ref().unwrap().message, "bad");
        assert!(m.apply(&frame(
            9,
            P::SessionReverted(pb::SessionReverted {
                message_id: "m".into(),
                undone: false,
                files: vec![]
            })
        )));
        assert!(!m.apply(&frame(
            9,
            P::SessionReverted(pb::SessionReverted {
                message_id: String::new(),
                undone: true,
                files: vec![]
            })
        )));
    }

    #[test]
    fn mirror_handles_tool_calls_resync_and_extensions() {
        for cancel in [false, true] {
            let mut m = SessionMirror::default();
            m.apply(&frame(
                1,
                P::MessageStarted(pb::MessageStarted {
                    message: "m".into(),
                    role: pb::Role::Assistant as i32,
                    ..Default::default()
                }),
            ));
            m.apply(&frame(
                2,
                P::PartStarted(pb::PartStarted {
                    message: "m".into(),
                    part: "t".into(),
                    kind: "tool_call".into(),
                    tool: "read".into(),
                    call_id: "c".into(),
                }),
            ));
            m.apply(&frame(0, appended("t", r#"{"path":"pre"#)));
            assert!(m.apply(&pb::StreamFrame {
                frame: Some(pb::stream_frame::Frame::Resync(pb::ResyncFrame {
                    last_seq: 2
                }))
            }));
            m.apply(&frame(0, appended("t", r#"fix"}"#)));
            let tool = |m: &SessionMirror| match &m.messages()[0].parts[0].kind {
                Some(PK::ToolCall(t)) => t.clone(),
                _ => panic!(),
            };
            assert_eq!(tool(&m).input_json, "");
            if cancel {
                m.apply(&frame(
                    3,
                    P::ToolStateChanged(pb::ToolStateChanged {
                        message: "m".into(),
                        part: "t".into(),
                        state: pb::ToolExecutionState::Error as i32,
                        error_code: "cancelled".into(),
                        ..Default::default()
                    }),
                ));
                assert_eq!(tool(&m).input_json, "");
            } else {
                m.apply(&frame(
                    3,
                    P::ToolStateChanged(pb::ToolStateChanged {
                        message: "m".into(),
                        part: "t".into(),
                        state: pb::ToolExecutionState::Running as i32,
                        input_json: r#"{"path":"ok"}"#.into(),
                        ..Default::default()
                    }),
                ));
                m.apply(&frame(0, appended("t", "stale")));
                m.apply(&frame(
                    4,
                    P::ToolStateChanged(pb::ToolStateChanged {
                        message: "m".into(),
                        part: "t".into(),
                        state: pb::ToolExecutionState::Ok as i32,
                        output_json: "\"done\"".into(),
                        duration_ms: 12,
                        ..Default::default()
                    }),
                ));
                let t = tool(&m);
                assert_eq!(
                    (t.input_json.as_str(), t.output_json.as_str(), t.duration_ms),
                    (r#"{"path":"ok"}"#, "\"done\"", 12)
                );
            }
        }
        let mut seeded = SessionMirror::from_session(
            &pb::SessionInfo {
                last_seq: 9,
                extensions: Some(
                    serde_json::from_value(serde_json::json!({"hya/wf": {"k": "v"}})).unwrap(),
                ),
                ..Default::default()
            },
            vec![pb::MessageInfo {
                id: "m".into(),
                parts: vec![pb::PartInfo {
                    id: "t".into(),
                    kind: Some(PK::ToolCall(pb::ToolCallPart {
                        tool: "read".into(),
                        call_id: "c".into(),
                        state: pb::ToolExecutionState::Pending as i32,
                        ..Default::default()
                    })),
                }],
                ..Default::default()
            }],
        );
        seeded.apply(&frame(0, appended("t", "suffix")));
        seeded.apply(&frame(
            10,
            P::ExtensionEvent(pb::ExtensionEvent {
                session_id: "s".into(),
                bundle: "hya/a".into(),
                kind: "ev".into(),
                payload: None,
            }),
        ));
        assert_eq!(
            seeded.extension("hya/wf").unwrap()["k"],
            serde_json::json!("v")
        );
        assert_eq!(seeded.extension_events().len(), 1);
        assert!(
            matches!(&seeded.messages()[0].parts[0].kind, Some(PK::ToolCall(t)) if t.input_json.is_empty())
        );
    }
}
