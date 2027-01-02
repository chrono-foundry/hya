use hya_bus::engine::tools::{ToolSelection, ToolSelectionInput, tool_selection as ts};
use hya_bus::{CallError, status::*};

pub(super) fn select(i: ToolSelectionInput, stream: bool) -> Result<ToolSelection, CallError> {
    let candidates = &i.candidates;
    let first = candidates.first().ok_or(STATUS_INVALID_ARGUMENT)?.tool_ref;
    let tool_refs = match i.model.as_str() {
        "edge" => {
            let c = &candidates[0];
            if candidates.len() != 1
                || c.description.len() as u64 != c.estimated_tokens
                || !c.description.ends_with('尾')
                || !c.description.starts_with("edge")
            {
                return Err(STATUS_INVALID_ARGUMENT.into());
            }
            if stream { vec![first] } else { vec![] }
        }
        "small" | "bulk" | "huge" => {
            let size = match i.model.as_str() {
                "small" => 0,
                "bulk" => 1_600,
                _ => 33_000,
            };
            if stream != (i.model == "huge")
                || i.provider != "p"
                || i.agent != "a"
                || i.depth != 2
                || !i.interactive
                || !i.actions
                || i.code_mode != 1
                || i.window_tokens != Some(u64::MAX)
                || candidates.len() != 512
                || candidates.iter().enumerate().any(|(j, c)| {
                    c.tool_ref != 123 + j as u32
                        || c.name != format!("tool_{j}")
                        || c.estimated_tokens != j as u64 + 10
                        || c.description.len() != size
                        || (size != 0 && !c.description.ends_with("尾"))
                })
            {
                return Err(STATUS_INVALID_ARGUMENT.into());
            }
            candidates.iter().rev().map(|c| c.tool_ref).collect()
        }
        "b" => candidates
            .iter()
            .filter(|c| matches!(c.name.as_str(), "read" | "grep"))
            .map(|c| c.tool_ref)
            .collect(),
        "empty" => vec![],
        "bad" => vec![first, first],
        "zero" => vec![0],
        "unknown" => vec![u32::MAX],
        "fail" => return Err(STATUS_INTERNAL.into()),
        "missing" => return Ok(ToolSelection::default()),
        "preserve" => {
            return Ok(ToolSelection {
                decision: Some(ts::Decision::Preserve(ts::Preserve {})),
            });
        }
        _ => candidates
            .iter()
            .filter(|c| c.name == "read")
            .map(|c| c.tool_ref)
            .collect(),
    };
    Ok(ToolSelection {
        decision: Some(ts::Decision::Select(ts::Select { tool_refs })),
    })
}
