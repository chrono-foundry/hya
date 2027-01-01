//! How much of a tool's result the model sees, on top of the shared limits.
pub use crate::tool::output_cap::*;

use crate::tool::ToolResultPolicy;
use crate::tool::handle::{ArtifactId, ArtifactStore};
use crate::tool::preview::Preview;
use hya_domain::domain::{Message, Part, ToolPartState, context::current_turn_start};
use serde_json::{Value, json};

pub struct ModelResults {
    pub preview: Preview,
    pub recent: Vec<ArtifactId>,
}

pub(crate) struct PreviewSources {
    intent: String,
    recent: Vec<ArtifactId>,
}

impl PreviewSources {
    // Derive the working set from this request only. Don't enumerate files,
    // persist prompt text, or create another durable session history.
    pub(crate) fn capture(messages: &[Message]) -> Self {
        let intent = current_turn_start(messages)
            .and_then(|i| match &messages[i] {
                Message::User { parts, .. } => Some(
                    parts
                        .iter()
                        .filter_map(|p| match p {
                            Part::Text { text, .. } => Some(text.as_str()),
                            _ => None,
                        })
                        .flat_map(str::chars)
                        .take(1024)
                        .collect(),
                ),
                _ => None,
            })
            .unwrap_or_default();
        let recent = messages
            .iter()
            .rev()
            .flat_map(|m| {
                match m {
                    Message::Assistant { parts, .. } => parts.as_slice(),
                    _ => &[],
                }
                .iter()
                .rev()
            })
            .filter_map(|p| {
                let Part::Tool {
                    state: ToolPartState::Completed { output, .. },
                    ..
                } = p
                else {
                    return None;
                };
                let meta = output.get("metadata")?;
                if !matches!(
                    meta.get("compressionStrategy").and_then(Value::as_str),
                    Some("head_tail" | "ranked")
                ) {
                    return None;
                }
                ArtifactId::parse(
                    meta.get("artifact")?
                        .as_str()?
                        .strip_prefix("artifact://")?,
                )
                .ok()
            })
            .take(4)
            .collect();
        Self { intent, recent }
    }

    pub(crate) fn with_budget(self, remaining: usize) -> ModelResults {
        ModelResults {
            preview: Preview::new(remaining, self.intent),
            recent: self.recent,
        }
    }
}

/// Bound a text-only MCP result. The envelope holds the text twice, as `output`
/// and as `content`, so never cut or store its JSON: a short text stays whole
/// and a long one is previewed or cut from the raw text. `previews` says that
/// the model can read the artifact.
pub fn cap_mcp_text(mut o: Value, store: &ArtifactStore, name: &str, previews: bool) -> Value {
    let Some(text) = o.get("output").and_then(Value::as_str) else {
        return cap_text(o, Some((store, name)));
    };
    if slen(&o) <= MAX_TOOL_OUTPUT_CHARS {
        return o;
    }
    if head_tail_preview(text, "artifact://probe").is_none() {
        if let Some(fields) = o.as_object_mut() {
            fields.remove("content");
        }
        return o;
    }
    if previews
        && Preview::eligible(text.len() as u64)
        && let Ok(stored) = store.store(name, "text/plain", text.as_bytes())
        && let artifact = stored.handle()
        && let Some(output) = head_tail_preview(text, &artifact)
    {
        return json!({"title": name, "metadata": {
            "truncated": true, "artifact": artifact, "originalBytes": text.len(),
            "returnedBytes": output.len(), "compressionStrategy": "head_tail"
        }, "output": output});
    }
    cap_text(Value::String(text.to_owned()), Some((store, name)))
}

#[must_use]
pub fn cap_tool_output_spilling(
    output: Value,
    policy: ToolResultPolicy,
    store: &ArtifactStore,
    tool: &str,
) -> Value {
    if matches!(policy, ToolResultPolicy::Default) {
        cap_text(output, Some((store, tool)))
    } else {
        cap_tool_output_with_policy(output, policy)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn recent_results_are_bounded_to_ranked_sources_in_this_transcript() {
        use hya_domain::domain::{AgentName, MessageId, ModelRef, PartId, ToolCallId, ToolName};
        let parts = (0..7).map(|i| Part::Tool {
            id: PartId::new(), call_id: ToolCallId::new(), name: ToolName::new("bash"),
            state: ToolPartState::Completed {
                input: Value::Null,
                output: if i == 6 {
                    json!("evicted")
                } else {
                    let strat = if i % 2 == 0 { "head_tail" } else { "ranked" };
                    json!({"metadata":{"artifact":format!("artifact://{i}"),"compressionStrategy":strat}})
                },
                time_ms: 1,
            }, provider_data: None,
        }).collect();
        let message = Message::Assistant {
            id: MessageId::new(),
            agent: AgentName::new("test"),
            model: ModelRef::new("p/m"),
            parts,
            last_step_start: None,
            last_round: None,
            finish: None,
            tokens: None,
        };
        let model = PreviewSources::capture(&[message]).with_budget(16000);
        assert_eq!(
            model
                .recent
                .iter()
                .map(ArtifactId::as_str)
                .collect::<Vec<_>>(),
            ["5", "4", "3", "2"]
        );
        assert!(
            PreviewSources::capture(&[])
                .with_budget(16000)
                .recent
                .is_empty()
        );
    }

    #[test]
    fn mcp_preserves_original_json_for_follow_up() {
        let dir = tempfile::tempdir().unwrap();
        let store = ArtifactStore::new(dir.path().join("art"));
        let rows = (0..500)
            .map(|i| json!({"id":i,"status": if i == 271 {503} else {200}}))
            .collect::<Vec<_>>();
        let raw = Value::Array(rows).to_string();
        assert!(raw.len() > 8192);
        let output = json!({"title":"","output":raw,"content":[{"type":"text","text":raw}]});
        let summary = cap_mcp_text(output, &store, "mcp__api__get", true);
        assert_eq!(summary["metadata"]["compressionStrategy"], "head_tail");
        let uri = summary["metadata"]["artifact"].as_str().unwrap();
        let id = crate::tool::handle::ArtifactId::parse(uri.strip_prefix("artifact://").unwrap())
            .unwrap();
        assert_eq!(store.resolve(&id).unwrap(), raw);
        let text = summary["output"].as_str().unwrap();
        assert!(
            text.contains(r#"{"id":0,"status":200}"#)
                && text.contains(r#"{"id":499,"status":200}"#)
                && text.contains(uri),
            "{text}"
        );
        assert!(text.len() < 9000);
    }

    #[test]
    fn a_spilled_result_can_be_read_back() {
        let dir = tempfile::tempdir().unwrap();
        let store = ArtifactStore::new(dir.path().join("art"));
        let big = format!("HEAD\n{}\nTAIL", "x".repeat(MAX_TOOL_OUTPUT_CHARS * 2));
        let s = cap_tool_output_spilling(
            Value::String(big.clone()),
            ToolResultPolicy::Default,
            &store,
            "bash",
        )
        .as_str()
        .unwrap()
        .to_owned();
        let id = s
            .split("artifact://")
            .nth(1)
            .unwrap()
            .split(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'))
            .next()
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.path().join("art").join(id)).unwrap(),
            big
        );
    }
}
