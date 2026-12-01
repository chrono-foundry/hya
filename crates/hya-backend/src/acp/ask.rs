//! Answer the session tree's permission asks and questions through the editor.
use agent_client_protocol::{Result, v1::schema as acp};
use hya_api::v2 as pb;

use super::{Editor, Session, api, updates};

const ALLOW_ONCE: &str = "allow";
const ALLOW_ALWAYS: &str = "always";
const REJECT_ONCE: &str = "deny";
const ANSWER: &str = "answer";

pub(super) async fn answer(
    session: &Session,
    client: Editor,
    elicitation: bool,
    ask: pb::Interaction,
) -> Result<()> {
    use pb::respond_interaction_request::Response;
    let response = if ask.r#type == pb::InteractionType::Permission as i32 {
        let payload = serde_json::to_value(&ask.payload).unwrap_or_default();
        let call = acp::ToolCallUpdate::new(
            payload["callId"].as_str().unwrap_or(&ask.id).to_owned(),
            updates::ask_fields(
                payload["action"].as_str(),
                payload["resource"].as_str(),
                payload["tool"].as_str().unwrap_or_default(),
                payload.get("input"),
            )
            .title(ask.title),
        );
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
        Response::Permission(pb::PermissionResponse {
            allowed: matches!(selected.as_ref(), ALLOW_ONCE | ALLOW_ALWAYS),
            persist: selected.as_ref() == ALLOW_ALWAYS,
        })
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
    match session.sdk.respond_interaction(&ask.id, response).await {
        Ok(_) => Ok(()),
        Err(hya_sdk::SdkError::Api { code, .. }) if code == "not_found" => Ok(()),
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
