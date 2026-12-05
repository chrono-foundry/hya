//! Answer the session tree's permission asks and questions through the editor.
use agent_client_protocol::{Result, v1::schema as acp};
use hya_api::v2 as pb;

use super::{Editor, Session, api, updates};

const ALLOW_ONCE: &str = "allow";
const ALLOW_ALWAYS: &str = "always";
const REJECT_ONCE: &str = "deny";
const ANSWER: &str = "answer";

const GROUP_ALLOW: [(&str, &str, pb::ApprovalScope); 4] = [
    ("allow_step", "Allow for this step", pb::ApprovalScope::Step),
    ("allow_turn", "Allow for this turn", pb::ApprovalScope::Turn),
    (
        "allow_session",
        "Allow for this session",
        pb::ApprovalScope::Session,
    ),
    ("allow_always", "Always allow", pb::ApprovalScope::Always),
];

fn group_options(group: &pb::PermissionGroupInfo) -> Vec<acp::PermissionOption> {
    GROUP_ALLOW
        .iter()
        .filter(|&&(_, _, scope)| group.available_scopes.contains(&(scope as i32)))
        .map(|&(id, label, scope)| {
            let kind = if scope == pb::ApprovalScope::Always {
                acp::PermissionOptionKind::AllowAlways
            } else {
                acp::PermissionOptionKind::AllowOnce
            };
            acp::PermissionOption::new(id, label, kind)
        })
        .chain(std::iter::once(acp::PermissionOption::new(
            "deny_group",
            "Deny group",
            acp::PermissionOptionKind::RejectOnce,
        )))
        .collect()
}

fn group_response(group: &pb::PermissionGroupInfo, selected: &str) -> pb::PermissionGroupResponse {
    let scope = GROUP_ALLOW.iter().find_map(|&(id, _, scope)| {
        (selected == id && group.available_scopes.contains(&(scope as i32))).then_some(scope)
    });
    pb::PermissionGroupResponse {
        decision: if scope.is_some() {
            pb::PermissionGroupDecision::Allow
        } else {
            pb::PermissionGroupDecision::DenyGroup
        } as i32,
        scope: scope.map_or(0, |scope| scope as i32),
        budget: None,
    }
}

fn group_title(title: &str, group: &pb::PermissionGroupInfo) -> String {
    let mut subjects = Vec::new();
    for member in &group.sample_members {
        let path = (member.action == "external_directory")
            .then(|| serde_json::to_value(&member.input).ok())
            .flatten()
            .and_then(|input| {
                input["path"]
                    .as_str()
                    .filter(|path| !path.is_empty())
                    .map(str::to_owned)
            });
        let subject = path.unwrap_or_else(|| member.resource.clone());
        if !subject.is_empty() && !subjects.contains(&subject) {
            subjects.push(subject);
        }
    }
    let pattern = format!(
        "{title} · {} calls · {}",
        group.member_count, group.group_pattern
    );
    if subjects.is_empty() {
        pattern
    } else {
        format!("{pattern} · Subjects: {}", subjects.join(", "))
    }
}

pub(super) async fn answer(
    session: &Session,
    client: Editor,
    elicitation: bool,
    ask: pb::Interaction,
) -> Result<()> {
    use pb::respond_interaction_request::Response;
    let response = if ask.r#type == pb::InteractionType::Permission as i32 {
        let payload = serde_json::to_value(&ask.payload).unwrap_or_default();
        let title = if let Some(group) = &ask.group {
            group_title(&ask.title, group)
        } else {
            ask.title.clone()
        };
        let call = acp::ToolCallUpdate::new(
            payload["callId"].as_str().unwrap_or(&ask.id).to_owned(),
            updates::ask_fields(
                payload["action"].as_str(),
                payload["resource"].as_str(),
                payload["tool"].as_str().unwrap_or_default(),
                payload.get("input"),
            )
            .title(title),
        );
        let options = if let Some(group) = &ask.group {
            group_options(group)
        } else {
            let mut options = vec![acp::PermissionOption::new(
                ALLOW_ONCE,
                "Allow once",
                acp::PermissionOptionKind::AllowOnce,
            )];
            // Only asks that name patterns to remember can be allowed for good.
            if payload["always"].as_array().is_some_and(|a| !a.is_empty()) {
                options.push(acp::PermissionOption::new(
                    ALLOW_ALWAYS,
                    "Always allow",
                    acp::PermissionOptionKind::AllowAlways,
                ));
            }
            options.push(acp::PermissionOption::new(
                REJECT_ONCE,
                "Reject once",
                acp::PermissionOptionKind::RejectOnce,
            ));
            options
        };
        let request = acp::RequestPermissionRequest::new(session.id.clone(), call, options);
        let selected = match client
            .send_request(request)
            .block_task()
            .await
            .map(|r| r.outcome)
        {
            Ok(acp::RequestPermissionOutcome::Selected(selected)) => selected.option_id.0,
            _ => REJECT_ONCE.into(),
        };
        if let Some(group) = &ask.group {
            Response::PermissionGroup(group_response(group, &selected))
        } else {
            Response::Permission(pb::PermissionResponse {
                allowed: matches!(selected.as_ref(), ALLOW_ONCE | ALLOW_ALWAYS),
                persist: selected.as_ref() == ALLOW_ALWAYS,
            })
        }
    } else if elicitation {
        let answer = client
            .send_request(question(&session.id, &ask))
            .block_task()
            .await
            .ok()
            .and_then(|response| match response.action {
                acp::ElicitationAction::Accept(accept) => match accept.content?.remove(ANSWER)? {
                    acp::ElicitationContentValue::String(answer) => Some(answer),
                    _ => None,
                },
                _ => None,
            });
        Response::Question(pb::QuestionResponse {
            rejected: answer.is_none(),
            answer: answer.unwrap_or_default(),
        })
    } else {
        Response::Question(pb::QuestionResponse {
            rejected: true,
            answer: String::new(),
        })
    };
    let result = match response {
        Response::PermissionGroup(response) => {
            session.sdk.respond_permission_group(&ask, response).await
        }
        response => session.sdk.respond_interaction(&ask.id, response).await,
    };
    match result {
        Ok(_) => Ok(()),
        Err(hya_api::sdk::SdkError::Api { code, .. }) if code == "not_found" => Ok(()),
        Err(e) => Err(api(e)),
    }
}

/// A form with one `answer` field: a choice among the question's options,
/// or free text when it has none.
fn question(session: &str, ask: &pb::Interaction) -> acp::CreateElicitationRequest {
    let mut field = acp::StringPropertySchema::new().title(ask.title.clone());
    if !ask.detail.is_empty() {
        field = field.description(ask.detail.clone());
    }
    if !ask.options.is_empty() {
        field = field.enum_values(ask.options.clone());
    }
    let schema = acp::ElicitationSchema::new().property(ANSWER, field, true);
    let message = if ask.detail.is_empty() {
        ask.title.clone()
    } else {
        format!("{}\n\n{}", ask.title, ask.detail)
    };
    acp::CreateElicitationRequest::new(
        acp::ElicitationFormMode::new(
            acp::ElicitationSessionScope::new(session.to_owned()),
            schema,
        ),
        message,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn external_directory_group_title_shows_concrete_paths_and_falls_back_to_glob()
    -> anyhow::Result<()> {
        let group = serde_json::from_value(serde_json::json!({
            "groupPattern": "/outside/*",
            "memberCount": 3,
            "sampleMembers": [
                {"action": "external_directory", "resource": "/outside/*", "input": {"path": "/outside/first"}},
                {"action": "external_directory", "resource": "/outside/*", "input": {"path": "/outside/second"}},
                {"action": "external_directory", "resource": "/outside/*"}
            ]
        }))?;
        assert_eq!(
            group_title("read", &group),
            "read · 3 calls · /outside/* · Subjects: /outside/first, /outside/second, /outside/*"
        );
        Ok(())
    }

    #[test]
    fn a_multiple_choice_question_is_an_enum_form() {
        let ask = pb::Interaction {
            title: "Which branch?".into(),
            options: vec!["main".into(), "dev".into()],
            ..Default::default()
        };
        let request = serde_json::to_value(question("s", &ask)).unwrap_or_default();
        assert_eq!(request["mode"], "form");
        assert_eq!(request["sessionId"], "s");
        assert_eq!(
            request["requestedSchema"]["required"],
            serde_json::json!([ANSWER])
        );
        assert_eq!(
            request["requestedSchema"]["properties"][ANSWER]["enum"],
            serde_json::json!(["main", "dev"])
        );
    }
}
