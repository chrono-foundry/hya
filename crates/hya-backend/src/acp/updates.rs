//! Message parts as editor session updates. Tracks only what the editor has
//! seen; the SDK mirror or the transcript owns part contents.
use agent_client_protocol::v1::schema as acp;
use hya_api::v2 as pb;
use serde_json::Value;
use std::{
    collections::HashMap,
    path::{Component, Path, PathBuf},
};

pub(super) struct Updates {
    workdir: PathBuf,
    sent_text: HashMap<String, usize>,
    tool_states: HashMap<String, i32>,
}

impl Updates {
    pub(super) fn new(workdir: PathBuf) -> Self {
        Self {
            workdir,
            sent_text: HashMap::new(),
            tool_states: HashMap::new(),
        }
    }

    /// The updates the current state of `message` owes the editor.
    pub(super) fn message(&mut self, message: &pb::MessageInfo) -> Vec<acp::SessionUpdate> {
        let user = message.role == pb::Role::User as i32;
        if !user && message.role != pb::Role::Assistant as i32 {
            return Vec::new();
        }
        message
            .parts
            .iter()
            .filter_map(|part| self.part(&message.id, user, part))
            .collect()
    }

    fn part(
        &mut self,
        message: &str,
        user: bool,
        part: &pb::PartInfo,
    ) -> Option<acp::SessionUpdate> {
        let text = |chunk: &str| {
            acp::ContentChunk::new(chunk.to_owned().into()).message_id(acp::MessageId::new(message))
        };
        Some(match part.kind.as_ref()? {
            pb::part_info::Kind::Text(t) => {
                let delta = self.delta(&part.id, &t.text)?;
                if user {
                    acp::SessionUpdate::UserMessageChunk(text(delta))
                } else {
                    acp::SessionUpdate::AgentMessageChunk(text(delta))
                }
            }
            pb::part_info::Kind::Reasoning(r) if !user => {
                acp::SessionUpdate::AgentThoughtChunk(text(self.delta(&part.id, &r.text)?))
            }
            pb::part_info::Kind::Attachment(a) if user => {
                if self.sent_text.insert(part.id.clone(), 0).is_some() {
                    return None;
                }
                if a.path.is_empty() {
                    let label = if a.mime.is_empty() {
                        format!("[Image: {}]", a.name)
                    } else {
                        format!("[Image: {} ({})]", a.name, a.mime)
                    };
                    return Some(acp::SessionUpdate::UserMessageChunk(text(&label)));
                }
                let link = acp::ResourceLink::new(a.name.clone(), format!("file://{}", a.path))
                    .mime_type((!a.mime.is_empty()).then(|| a.mime.clone()));
                acp::SessionUpdate::UserMessageChunk(
                    acp::ContentChunk::new(acp::ContentBlock::ResourceLink(link))
                        .message_id(acp::MessageId::new(message)),
                )
            }
            pb::part_info::Kind::ToolCall(t) if !user && !t.call_id.is_empty() => self.tool(t)?,
            _ => return None,
        })
    }

    /// The suffix of `text` the editor has not seen yet.
    fn delta<'a>(&mut self, part: &str, text: &'a str) -> Option<&'a str> {
        let prior = self.sent_text.entry(part.to_owned()).or_default();
        let delta = text.get(*prior..).filter(|delta| !delta.is_empty())?;
        *prior = text.len();
        Some(delta)
    }

    fn tool(&mut self, t: &pb::ToolCallPart) -> Option<acp::SessionUpdate> {
        let previous = self.tool_states.insert(t.call_id.clone(), t.state);
        if previous == Some(t.state) {
            return None;
        }
        let state = pb::ToolExecutionState::try_from(t.state).unwrap_or_default();
        let status = match state {
            pb::ToolExecutionState::Running => acp::ToolCallStatus::InProgress,
            pb::ToolExecutionState::Ok => acp::ToolCallStatus::Completed,
            pb::ToolExecutionState::Error | pb::ToolExecutionState::Denied => {
                acp::ToolCallStatus::Failed
            }
            _ => acp::ToolCallStatus::Pending,
        };
        let input = serde_json::from_str::<Value>(&t.input_json).ok();
        let output = serde_json::from_str::<Value>(&t.output_json).ok();
        let call = ToolView::new(&t.tool, input.as_ref(), &self.workdir);
        let title = output
            .as_ref()
            .and_then(|o| o["title"].as_str())
            .filter(|title| !title.is_empty())
            .map_or(call.title, str::to_owned);
        let mut content = call.diff.into_iter().collect::<Vec<_>>();
        if content.is_empty() {
            let text = match state {
                pb::ToolExecutionState::Ok => output.as_ref().and_then(|o| o["output"].as_str()),
                pb::ToolExecutionState::Error | pb::ToolExecutionState::Denied => {
                    Some(t.error_message.as_str())
                }
                _ => None,
            };
            content.extend(
                text.filter(|text| !text.is_empty())
                    .map(|text| acp::ToolCallContent::from(text.to_owned())),
            );
        }
        let fields = acp::ToolCallUpdateFields::new()
            .status(status)
            .title(title)
            .kind(call.kind)
            .content(content)
            .locations(call.locations)
            .raw_input(input)
            .raw_output(output);
        Some(if previous.is_none() {
            acp::SessionUpdate::ToolCall(
                acp::ToolCall::try_from(acp::ToolCallUpdate::new(t.call_id.clone(), fields))
                    .ok()?
                    .name(t.tool.clone()),
            )
        } else {
            acp::SessionUpdate::ToolCallUpdate(acp::ToolCallUpdate::new(t.call_id.clone(), fields))
        })
    }
}

/// What a permission ask shows of the call it gates: its kind, the files it
/// touches, and an edit's diff, so a client's policy can judge it alone.
pub(super) fn ask_fields(
    action: Option<&str>,
    resource: Option<&str>,
    tool: &str,
    input: Option<&Value>,
) -> acp::ToolCallUpdateFields {
    let file_action = action.filter(|name| matches!(*name, "read" | "edit" | "write" | "grep"));
    let name = file_action.unwrap_or(if tool.is_empty() {
        action.unwrap_or_default()
    } else {
        tool
    });
    let (kind, locations, diff) = if action == Some("external_directory") {
        let locations = resource
            .map(|path| match path.strip_suffix("/*") {
                Some("") => "/",
                Some(dir) => dir,
                None => path,
            })
            .map(Path::new)
            .filter(|path| path.is_absolute())
            .map(|path| acp::ToolCallLocation::new(resolve_existing_ancestors(path)))
            .into_iter()
            .collect();
        (acp::ToolKind::Other, locations, None)
    } else {
        let kind = match name {
            "bash" => acp::ToolKind::Execute,
            "webfetch" | "websearch" => acp::ToolKind::Fetch,
            "read" => acp::ToolKind::Read,
            "write" | "edit" => acp::ToolKind::Edit,
            "grep" => acp::ToolKind::Search,
            _ => acp::ToolKind::Other,
        };
        let path = resource
            .filter(|res| file_action.is_some() && !res.contains("://"))
            .filter(|_| {
                input
                    .and_then(|i| i["path"].as_str())
                    .is_none_or(|p| !p.contains("://"))
            })
            .map(Path::new)
            .filter(|path| path.is_absolute())
            .map(resolve_existing_ancestors);
        let (locations, diff) = file_details(name, input, path);
        (kind, locations, diff)
    };
    acp::ToolCallUpdateFields::new()
        .kind(kind)
        .locations(locations)
        .content(diff.into_iter().collect::<Vec<_>>())
        .raw_input(input.cloned())
}

fn resolve_existing_ancestors(path: &Path) -> PathBuf {
    for ancestor in path.ancestors() {
        if let Ok(mut resolved) = std::fs::canonicalize(ancestor)
            && let Ok(tail) = path.strip_prefix(ancestor)
        {
            append_normalized(&mut resolved, tail);
            return resolved;
        }
    }
    let mut resolved = PathBuf::new();
    append_normalized(&mut resolved, path);
    resolved
}

fn append_normalized(path: &mut PathBuf, tail: &Path) {
    for component in tail.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                path.pop();
            }
            other => path.push(other.as_os_str()),
        }
    }
}

fn file_details(
    tool: &str,
    input: Option<&Value>,
    path: Option<PathBuf>,
) -> (Vec<acp::ToolCallLocation>, Option<acp::ToolCallContent>) {
    let Some(path) = path else {
        return (Vec::new(), None);
    };
    let field = |name: &str| input.and_then(|i| i[name].as_str());
    let line = input
        .and_then(|i| i["offset"].as_u64())
        .and_then(|line| u32::try_from(line).ok());
    let diff = match tool {
        "write" => field("content").map(|new| acp::Diff::new(path.clone(), new)),
        "edit" => field("new")
            .map(|new| acp::Diff::new(path.clone(), new).old_text(field("old").map(str::to_owned))),
        _ => None,
    };
    (
        vec![acp::ToolCallLocation::new(path).line(line)],
        diff.map(acp::ToolCallContent::Diff),
    )
}

/// How the editor shows one call of a hya tool, from its name and input.
struct ToolView {
    title: String,
    kind: acp::ToolKind,
    locations: Vec<acp::ToolCallLocation>,
    diff: Option<acp::ToolCallContent>,
}

impl ToolView {
    fn new(tool: &str, input: Option<&Value>, workdir: &Path) -> Self {
        let field = |name: &str| input.and_then(|i| i[name].as_str());
        let raw_path = field("path");
        let path = raw_path.filter(|raw| !raw.contains("://")).map(|raw| {
            let mut normalized = PathBuf::new();
            append_normalized(&mut normalized, &workdir.join(raw));
            normalized
        });
        let shown = match &path {
            Some(path) => Some(
                path.strip_prefix(workdir)
                    .unwrap_or(path)
                    .display()
                    .to_string(),
            ),
            None => raw_path.map(str::to_owned),
        };
        let (kind, title) = match (tool, field("command"), field("pattern")) {
            ("read", ..) => (
                acp::ToolKind::Read,
                format!("Read {}", shown.unwrap_or_default()),
            ),
            ("write" | "edit", ..) => (
                acp::ToolKind::Edit,
                format!("{} {}", capitalized(tool), shown.unwrap_or_default()),
            ),
            ("bash", Some(command), _) => (acp::ToolKind::Execute, command.to_owned()),
            ("grep", _, Some(pattern)) => (acp::ToolKind::Search, format!("grep {pattern}")),
            ("todo", ..) => (acp::ToolKind::Think, "Update plan".to_owned()),
            ("webfetch" | "websearch", ..) => (acp::ToolKind::Fetch, tool.to_owned()),
            _ => (acp::ToolKind::Other, tool.to_owned()),
        };
        let (locations, diff) = file_details(tool, input, path);
        Self {
            title,
            kind,
            locations,
            diff,
        }
    }
}

fn capitalized(word: &str) -> String {
    let mut chars = word.chars();
    chars
        .next()
        .map(|first| first.to_uppercase().chain(chars).collect())
        .unwrap_or_default()
}

/// The editor's plan view of the session's todo list.
pub(super) fn plan(items: &[pb::TodoItem]) -> acp::SessionUpdate {
    acp::SessionUpdate::Plan(acp::Plan::new(
        items
            .iter()
            .map(|item| {
                let status = match pb::TodoStatus::try_from(item.status) {
                    Ok(pb::TodoStatus::InProgress) => acp::PlanEntryStatus::InProgress,
                    Ok(pb::TodoStatus::Completed) => acp::PlanEntryStatus::Completed,
                    _ => acp::PlanEntryStatus::Pending,
                };
                acp::PlanEntry::new(item.content.clone(), acp::PlanEntryPriority::Medium, status)
            })
            .collect(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(parts: Vec<pb::PartInfo>) -> pb::MessageInfo {
        pb::MessageInfo {
            id: "m".into(),
            role: pb::Role::Assistant as i32,
            parts,
            ..Default::default()
        }
    }

    #[test]
    fn live_text_and_replayed_replacements_emit_one_ordered_suffix() {
        let mut updates = Updates::new(PathBuf::from("/w"));
        let mut chunks = Vec::new();
        for text in ["", "你", "你好", "你好", "你好！"] {
            let part = pb::PartInfo {
                id: "part".into(),
                kind: Some(pb::part_info::Kind::Text(pb::TextPart {
                    text: text.into(),
                })),
            };
            for update in updates.message(&message(vec![part])) {
                if let acp::SessionUpdate::AgentMessageChunk(chunk) = update
                    && let acp::ContentBlock::Text(text) = chunk.content
                {
                    chunks.push(text.text);
                }
            }
        }
        assert_eq!(chunks, ["你", "好", "！"]);
    }

    /// An edit is announced once with its diff and absolute location; the
    /// same state again sends nothing.
    #[test]
    fn an_edit_call_carries_its_diff_and_location() {
        let mut updates = Updates::new(PathBuf::from("/w"));
        let part = pb::PartInfo {
            id: "p".into(),
            kind: Some(pb::part_info::Kind::ToolCall(pb::ToolCallPart {
                call_id: "c".into(),
                tool: "edit".into(),
                input_json: r#"{"path":"src/a.rs","old":"x","new":"y"}"#.into(),
                state: pb::ToolExecutionState::Running as i32,
                ..Default::default()
            })),
        };
        let sent = updates.message(&message(vec![part.clone()]));
        let [acp::SessionUpdate::ToolCall(call)] = sent.as_slice() else {
            panic!("expected one tool call, got {sent:?}");
        };
        assert_eq!(call.title, "Edit src/a.rs");
        assert_eq!(call.kind, acp::ToolKind::Edit);
        assert_eq!(call.locations[0].path, PathBuf::from("/w/src/a.rs"));
        let [acp::ToolCallContent::Diff(diff)] = call.content.as_slice() else {
            panic!("expected a diff");
        };
        assert_eq!(
            (diff.old_text.as_deref(), diff.new_text.as_str()),
            (Some("x"), "y")
        );
        assert!(updates.message(&message(vec![part])).is_empty());
    }

    #[test]
    fn edits_on_handles_have_no_file_location_or_diff() {
        let input = serde_json::json!({"path": "local://handle-1", "old": "x", "new": "y"});
        let view = ToolView::new("edit", Some(&input), Path::new("/repo/sub"));
        assert_eq!(view.title, "Edit local://handle-1");
        assert!(view.locations.is_empty());
        assert!(view.diff.is_none());
    }

    #[test]
    fn edit_locations_fold_parent_components() {
        let input = serde_json::json!({"path": "../outside.rs", "new": "y"});
        let view = ToolView::new("edit", Some(&input), Path::new("/repo/sub"));
        assert_eq!(view.locations[0].path, Path::new("/repo/outside.rs"));
        let Some(acp::ToolCallContent::Diff(diff)) = view.diff else {
            panic!("expected a diff");
        };
        assert_eq!(diff.path, Path::new("/repo/outside.rs"));
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn external_directory_ask_from_read_shows_the_directory_grant() {
        let outside = tempfile::tempdir().unwrap();
        let resource = format!("{}/*", outside.path().display());
        let input = serde_json::json!({"path": "link_in_ws", "offset": 4});
        let fields = ask_fields(
            Some("external_directory"),
            Some(&resource),
            "read",
            Some(&input),
        );
        assert_eq!(fields.kind, Some(acp::ToolKind::Other));
        assert_eq!(
            fields.locations.unwrap(),
            [acp::ToolCallLocation::new(
                outside.path().canonicalize().unwrap()
            )]
        );
        assert!(fields.content.unwrap().is_empty());

        let root = ask_fields(Some("external_directory"), Some("/*"), "grep", None);
        assert_eq!(root.locations.unwrap(), [acp::ToolCallLocation::new("/")]);
    }

    #[cfg(unix)]
    #[test]
    #[allow(clippy::unwrap_used)]
    fn file_ask_uses_the_same_resolved_target_for_location_and_diff() {
        let workspace = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let target = outside.path().canonicalize().unwrap().join("file.rs");
        std::fs::write(&target, "x").unwrap();
        let link = workspace.path().join("escape_link");
        std::os::unix::fs::symlink(&target, &link).unwrap();

        let input = serde_json::json!({"path": "escape_link", "old": "x", "new": "y"});
        let fields = ask_fields(Some("edit"), link.to_str(), "edit", Some(&input));
        assert_eq!(fields.kind, Some(acp::ToolKind::Edit));
        assert_eq!(fields.locations.unwrap()[0].path, target);
        let content = fields.content.unwrap();
        let [acp::ToolCallContent::Diff(diff)] = content.as_slice() else {
            panic!("expected one edit diff");
        };
        assert_eq!(diff.path, target);

        let dir_link = workspace.path().join("outside");
        std::os::unix::fs::symlink(outside.path(), &dir_link).unwrap();
        let missing = dir_link.join("new/dir/file.rs");
        let input = serde_json::json!({"path": "outside/new/dir/file.rs", "content": "new"});
        let fields = ask_fields(Some("write"), missing.to_str(), "write", Some(&input));
        assert_eq!(
            fields.locations.unwrap()[0].path,
            outside
                .path()
                .canonicalize()
                .unwrap()
                .join("new/dir/file.rs")
        );
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn file_ask_uses_the_childs_resource_and_omits_handle_details() {
        let input = serde_json::json!({"path": "file.rs", "offset": 7});
        let resource = "/child/dir/file.rs";
        let fields = ask_fields(Some("read"), Some(resource), "read", Some(&input));
        assert_eq!(
            fields.locations.unwrap(),
            [acp::ToolCallLocation::new(resource).line(Some(7))]
        );

        let input = serde_json::json!({"path": "local://file", "new": "y"});
        let fields = ask_fields(Some("edit"), Some(resource), "edit", Some(&input));
        assert_eq!(fields.kind, Some(acp::ToolKind::Edit));
        assert!(fields.locations.unwrap().is_empty());
        assert!(fields.content.unwrap().is_empty());
    }

    #[test]
    fn replay_includes_a_pathless_user_image_once() {
        let mut updates = Updates::new(PathBuf::from("/w"));
        let message = pb::MessageInfo {
            role: pb::Role::User as i32,
            ..message(vec![pb::PartInfo {
                id: "image".into(),
                kind: Some(pb::part_info::Kind::Attachment(pb::AttachmentPart {
                    name: "image-1".into(),
                    mime: "image/png".into(),
                    ..Default::default()
                })),
            }])
        };
        let sent = updates.message(&message);
        let [acp::SessionUpdate::UserMessageChunk(chunk)] = sent.as_slice() else {
            panic!("expected an image placeholder, got {sent:?}");
        };
        assert_eq!(chunk.message_id, Some(acp::MessageId::new("m")));
        let acp::ContentBlock::Text(text) = &chunk.content else {
            panic!("expected a text placeholder");
        };
        assert_eq!(text.text, "[Image: image-1 (image/png)]");
        assert!(updates.message(&message).is_empty());
    }
}
