//! Per-model output limits shape the OpenAI-compatible max-tokens field and
//! the catalog rows.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use hya_proto::ModelRef;
use serde_json::Value;

use std::sync::Arc;

use super::{HttpProvider, ModelLimitOverride};
use crate::{
    CompletionRequest, OpenAiChatProtocol, Protocol, Provider as _, ReasoningEffort,
    RouteCredential,
};

const LIMITED: &str = "glm-5.3-flash";
const UNLIMITED: &str = "glm-5.3";

fn route(protocol: impl Protocol + 'static, output: u32) -> HttpProvider {
    HttpProvider::new(
        "12th",
        Arc::new(protocol),
        "https://api.12th.day/v1",
        Some(RouteCredential {
            token: "key".to_string(),
            account_id: None,
        }),
        [LIMITED.to_string(), UNLIMITED.to_string()],
    )
    .unwrap()
    .with_model_limits([(
        LIMITED.to_string(),
        ModelLimitOverride {
            context: 1_048_576,
            output,
        },
    )])
}

fn request(model: &str, max: Option<u32>, reasoning: Option<ReasoningEffort>) -> CompletionRequest {
    CompletionRequest {
        model: ModelRef::new(model),
        system: None,
        messages: Vec::new(),
        tools: Vec::new(),
        temperature: None,
        max_output_tokens: max,
        reasoning,
        headers: Default::default(),
    }
}

fn body(route: &HttpProvider, req: CompletionRequest) -> Value {
    route.prepare_request(req).unwrap().1
}

#[test]
fn openai_compatible_sends_max_tokens_only_when_the_limit_is_known() {
    let route = route(OpenAiChatProtocol, 131_072);
    assert_eq!(
        body(&route, request(LIMITED, None, None))["max_tokens"],
        131_072
    );
    assert_eq!(
        body(&route, request(LIMITED, Some(500_000), None))["max_tokens"],
        131_072
    );
    let unknown = body(&route, request(UNLIMITED, None, None));
    assert!(unknown.get("max_tokens").is_none(), "got {unknown}");
    assert_eq!(
        body(&route, request(UNLIMITED, Some(64), None))["max_tokens"],
        64
    );
}

#[test]
fn catalog_rows_advertise_the_known_output_limit() {
    let route = route(OpenAiChatProtocol, 131_072);
    let caps = route
        .capabilities(&ModelRef::new("12th/glm-5.3-flash"))
        .unwrap();
    assert_eq!(caps.max_output, 131_072);
    assert_eq!(caps.max_context, 1_048_576);
    let row = route
        .catalog()
        .into_iter()
        .find(|row| row.model_id == LIMITED)
        .unwrap();
    assert_eq!(row.capabilities.max_output, 131_072);
}
