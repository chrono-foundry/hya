//! An embedder can test its own policies without starting an engine.
use hya_domain::domain::context::ReasoningReplayPolicy;
use hya_domain::domain::{
    AgentName, Message, MessageId, ModelRef, Part, PartId, PartProjection, Role, ToolCallId,
    ToolName, ToolPartState,
};
use hya_engine::modules::*;
use serde_json::json;

fn done(output: &str) -> ToolPartState {
    ToolPartState::Completed {
        input: json!({}),
        output: json!(output),
        time_ms: 1,
    }
}

#[tokio::test]
async fn a_compaction_planner_reads_a_constructed_fold() {
    let model = ModelRef::new("local");
    let parts = [
        PartProjection::Text {
            id: PartId::new(),
            text: "first".into(),
        },
        PartProjection::Tool {
            id: PartId::new(),
            call: ToolCallId::new(),
            name: ToolName::new("read"),
            state: done("body"),
            eviction_notice: None,
            provider_data: None,
        },
    ];
    let history = [FoldMessage::new(1, Role::Assistant, &parts, 10, &[0, 1])];
    let seen = history[0]
        .parts()
        .map(|p| (p.part_ref, p.step))
        .collect::<Vec<_>>();
    assert_eq!(seen, [(10, 0), (11, 1)]);
    let cuts = [FoldCut {
        cut_ref: 20,
        kept_head: 2,
        through_part: None,
        retained_tokens: 1,
    }];
    let mut input = FoldInput::new(FoldTrigger::Model, &model);
    input.history = &history;
    input.cuts = &cuts;
    assert!(matches!(
        BuiltinCompaction.plan(&input).await,
        Ok(FoldDecision::Fold { cut_ref: 20, .. })
    ));
}

#[test]
fn a_context_builder_reads_a_constructed_message() {
    let raw = Message::Assistant {
        id: MessageId::new(),
        agent: AgentName::new("main"),
        model: ModelRef::new("local"),
        parts: vec![
            Part::Reasoning {
                id: PartId::new(),
                text: "thought".into(),
                provider_data: Some(json!({"type": "thinking", "signature": "s"})),
            },
            Part::Tool {
                id: PartId::new(),
                call_id: ToolCallId::new(),
                name: ToolName::new("read"),
                state: done("body"),
                provider_data: None,
            },
        ],
        last_step_start: None,
        last_round: None,
        finish: None,
        tokens: None,
    };
    let view = |replay| {
        let message = ContextMessage::new(ContextOrigin::Assistant, &raw, 7, replay);
        assert_eq!(message.role, Role::Assistant);
        message
            .parts()
            .map(|p| match p {
                ContextPart::Reasoning(text) => text.to_owned(),
                ContextPart::Tool { result_ref, .. } => format!("{result_ref:?}"),
                _ => unreachable!(),
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(view(ReasoningReplayPolicy::None), ["Some(8)"]);
    assert_eq!(
        view(ReasoningReplayPolicy::SignedCurrentTurn),
        ["thought", "Some(8)"]
    );
}
