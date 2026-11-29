//! The ChatGPT Codex subscription protocol: the Responses wire with Codex
//! session headers and model list.

use hya_proto::{MessageId, SessionId};
use hya_provider::catalog_discovery::{
    NAME_KEYS, RowShape, append_query, models_resource_url, parse_rows,
};
use hya_provider::{
    CatalogFailure, CompactWire, CompletionRequest, Decoder, DiscoveredModel, Protocol,
    ProviderError, ReasoningEffort, RequestHeader, RequestPurpose, RouteCredential, bearer_header,
};
use hya_provider_openai_core::{
    OpenAiResponsesProtocol, RESPONSES_MIN_OUTPUT_TOKENS, ResponsesCompactWire, level_labels,
    non_empty_string,
};
use serde_json::{Map, Value};

/// Codex CLI version the ChatGPT model list expects as `client_version`.
const CODEX_MODELS_CLIENT_VERSION: &str = "0.144.0";

/// ChatGPT Codex subscription backend (`kind: openai-codex`): the Responses
/// wire with Codex session headers and model list.
pub struct OpenAiCodexProtocol;

impl Protocol for OpenAiCodexProtocol {
    fn kind(&self) -> &str {
        "openai-codex"
    }

    fn description(&self) -> &str {
        "ChatGPT Codex subscription (<base>/responses)"
    }

    fn endpoint_url(&self, base: &str, model: &str) -> String {
        OpenAiResponsesProtocol.endpoint_url(base, model)
    }

    fn auth_headers(
        &self,
        credential: Option<&RouteCredential>,
        purpose: RequestPurpose,
        _model: Option<&str>,
    ) -> Vec<RequestHeader> {
        let mut headers: Vec<_> = bearer_header(credential).into_iter().collect();
        if let Some(account) = credential
            .and_then(|credential| credential.account_id.as_deref())
            .filter(|account| !account.is_empty())
        {
            headers.push(RequestHeader::new("chatgpt-account-id", account, true));
        }
        if purpose == RequestPurpose::Catalog {
            headers.push(RequestHeader::new(
                "openai-beta",
                "responses=experimental",
                false,
            ));
            headers.push(RequestHeader::new("user-agent", "codex_cli_rs", false));
        }
        headers
    }

    fn gateway_auth_headers(
        &self,
        credential: Option<&RouteCredential>,
        _purpose: RequestPurpose,
        _model: Option<&str>,
    ) -> Vec<RequestHeader> {
        // Scope `chatgpt-account-id` strictly to Codex partitions; foreign
        // gateways receive only the standard bearer token.
        bearer_header(credential).into_iter().collect()
    }

    fn compaction(&self) -> Option<&dyn CompactWire> {
        Some(&ResponsesCompactWire)
    }

    fn min_output_tokens(&self) -> u32 {
        RESPONSES_MIN_OUTPUT_TOKENS
    }

    fn models_url(&self, base: &str) -> Result<String, CatalogFailure> {
        let url = models_resource_url(base, None)?;
        append_query(url.as_str(), "client_version", CODEX_MODELS_CLIENT_VERSION)
    }

    fn parse_models(&self, payload: &Value) -> Result<Vec<DiscoveredModel>, CatalogFailure> {
        const CODEX_ROWS: RowShape = RowShape {
            arrays: &["data", "models"],
            ids: &["slug", "id"],
            names: NAME_KEYS,
            string_rows: false,
            reasoning: codex_reasoning,
        };
        parse_rows(payload, &CODEX_ROWS)
    }

    fn reasoning_replay_policy(&self) -> hya_provider::ReasoningReplayPolicy {
        OpenAiResponsesProtocol.reasoning_replay_policy()
    }

    fn reasoning_variant_labels(&self) -> &'static [&'static str] {
        OpenAiResponsesProtocol.reasoning_variant_labels()
    }

    fn encode(&self, req: &CompletionRequest) -> Result<Value, ProviderError> {
        OpenAiResponsesProtocol.encode(req)
    }

    fn encode_for_model(
        &self,
        req: &CompletionRequest,
        output_limit: Option<u32>,
        images: bool,
    ) -> Result<Value, ProviderError> {
        OpenAiResponsesProtocol.encode_for_model(req, output_limit, images)
    }

    fn decoder(
        &self,
        session: SessionId,
        message: MessageId,
        reasoning: Option<ReasoningEffort>,
    ) -> Box<dyn Decoder> {
        OpenAiResponsesProtocol.decoder(session, message, reasoning)
    }
}

fn codex_reasoning(object: &Map<String, Value>) -> (Option<String>, Vec<String>) {
    (
        non_empty_string(object.get("default_reasoning_level")),
        level_labels(object.get("supported_reasoning_levels"), ["effort", "id"]),
    )
}
