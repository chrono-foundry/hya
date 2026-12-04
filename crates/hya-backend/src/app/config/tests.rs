#![allow(clippy::unwrap_used, clippy::expect_used)]

use crate::app::provider_kinds::ProviderKinds;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use hya_provider::{
    ModelCatalogSource, OpenAiChatProtocol, Protocol, ProviderCatalogSource, ProviderRouter,
    ReasoningEffort,
};

use super::catalog::ProviderPlanResult;
use super::catalog::test_support::plan_for_provider;
use super::file::parse_config;
use super::models_file::parse_models;
use super::provider::test_support::resolve_provider_credential_with;
use super::provider::{
    ModelConfig, ParsedProvider, ProviderCredential, merge_provider_models,
    resolve_providers_filtered,
};
use super::*;
use crate::app::test_env::{EnvGuard, StableEnvGuard};

const FIXTURE: &str = "schema_version = 3\ndefault_model = \"gpt-5.5\"\n\n[providers.gw-oai]\nkind = \"openai\"\nbase_url = \"https://gw.example/v1\"\napi_key = \"sk-test-literal\"\nmodels = [\"gpt-5.5\", \"gpt-5.4\"]\n\n[providers.gw-anth]\nkind = \"anthropic\"\nbase_url = \"https://gw.example/v1\"\napi_key = \"sk-test-literal\"\nmodels = [\"claude-sonnet-4-6\"]\n\n[providers.gw-google]\nkind = \"google\"\nbase_url = \"https://gl.googleapis.com/v1beta\"\napi_key = \"sk-test-literal\"\nmodels = [\"gemini-2.0-flash\"]\n\n[providers.no-models]\nkind = \"openai\"\nbase_url = \"https://y/v1\"\napi_key = \"x\"\n";

fn parse_providers(raw: &str) -> anyhow::Result<Vec<ParsedProvider>> {
    let (config, models) = split_provider_fixture(raw);
    let config = parse_config(&config)?;
    let models = parse_models(&models)?;
    resolve_providers_filtered(&models, config.provider_retry.as_ref(), None, true)
}

fn split_provider_fixture(raw: &str) -> (String, String) {
    let raw = raw.trim();
    let (settings, providers) = if raw.starts_with("schema_version = 1") {
        (
            "",
            raw.strip_prefix("schema_version = 1").unwrap_or_default(),
        )
    } else if let Some(i) = raw.find("[providers") {
        (&raw[..i], &raw[i..])
    } else {
        (raw, "")
    };
    let settings = if settings.starts_with("schema_version") {
        settings.to_owned()
    } else if settings == "{}" {
        "schema_version = 3".to_owned()
    } else {
        format!("schema_version = 3\n{settings}")
    };
    (settings, format!("schema_version = 1\n{providers}"))
}

fn cached(id: &str) -> crate::app::model_cache::CachedModel {
    crate::app::model_cache::CachedModel {
        id: id.to_string(),
        tools: Some(true),
        fetched_at_ms: 1,
        ..crate::app::model_cache::CachedModel::default()
    }
}

fn no_key() -> ProviderCredential {
    ProviderCredential {
        saved: false,
        token: None,
        account_id: None,
        oauth_type: None,
    }
}

/// A kind with the metadata of a provider bundle's protocol (`cargo test -p
/// crate::app` cannot load the bundles) over the OpenAI Chat wire: the
/// partition, merge, and catalog logic reads only this metadata.
struct TestKind {
    label: &'static str,
    variants: &'static [&'static str],
    min_output_tokens: u32,
    prompt_cache: bool,
}

impl Protocol for TestKind {
    fn kind(&self) -> &str {
        self.label
    }
    fn description(&self) -> &str {
        "test kind"
    }
    fn min_output_tokens(&self) -> u32 {
        self.min_output_tokens
    }
    fn supports_prompt_cache(&self) -> bool {
        self.prompt_cache
    }
    fn reasoning_variant_labels(&self) -> &'static [&'static str] {
        self.variants
    }
    fn encode(
        &self,
        req: &hya_provider::CompletionRequest,
    ) -> Result<serde_json::Value, hya_provider::ProviderError> {
        OpenAiChatProtocol.encode(req)
    }
    fn decoder(
        &self,
        session: hya_native_v3_wire::domain::SessionId,
        message: hya_native_v3_wire::domain::MessageId,
        reasoning: Option<ReasoningEffort>,
    ) -> Box<dyn hya_provider::Decoder> {
        OpenAiChatProtocol.decoder(session, message, reasoning)
    }
}

/// An OAuth flow that is never run.
struct TestFlow(&'static str);

#[async_trait::async_trait]
impl hya_provider::ProviderAuthFlow for TestFlow {
    fn oauth_type(&self) -> &str {
        self.0
    }
    fn default_base_url(&self) -> &str {
        "http://127.0.0.1:9/v1"
    }
    fn default_model(&self) -> &str {
        "m"
    }
    async fn login(
        &self,
        _request: hya_provider::OAuthLoginRequest,
        _http: std::sync::Arc<dyn hya_provider::OAuthHttpClient>,
    ) -> Result<hya_provider::OAuthCredential, hya_provider::OAuthError> {
        Err(hya_provider::OAuthError::Protocol(
            "no login in tests".into(),
        ))
    }
    async fn refresh(
        &self,
        _credential: &hya_provider::OAuthCredential,
        _http: std::sync::Arc<dyn hya_provider::OAuthHttpClient>,
    ) -> Result<hya_provider::OAuthCredential, hya_provider::OAuthError> {
        Err(hya_provider::OAuthError::Protocol(
            "no refresh in tests".into(),
        ))
    }
}

/// Core plus the provider bundles' kinds as [`TestKind`]s.
fn kinds() -> std::sync::Arc<ProviderKinds> {
    const RESPONSES: &[&str] = &["none", "minimal", "low", "medium", "high", "xhigh", "max"];
    let mut kinds = ProviderKinds::core();
    for (label, variants, min_output_tokens, prompt_cache, oauth) in [
        (
            "anthropic",
            &["low", "medium", "high", "xhigh", "max"][..],
            1,
            true,
            false,
        ),
        (
            "google",
            &["minimal", "low", "medium", "high", "max"][..],
            1,
            false,
            false,
        ),
        ("openai-response", RESPONSES, 16, false, false),
        ("openai-chatgpt", RESPONSES, 16, false, true),
        (
            "grok-build",
            &["low", "medium", "high"][..],
            16,
            false,
            true,
        ),
    ] {
        kinds
            .register(
                "test",
                hya_provider::ProviderKindEntry {
                    protocol: std::sync::Arc::new(TestKind {
                        label,
                        variants,
                        min_output_tokens,
                        prompt_cache,
                    }),
                    auth_flow: oauth.then(|| {
                        std::sync::Arc::new(TestFlow(if label == "openai-chatgpt" {
                            "chatgpt-plan"
                        } else {
                            label
                        }))
                            as std::sync::Arc<dyn hya_provider::ProviderAuthFlow>
                    }),
                },
            )
            .unwrap();
    }
    std::sync::Arc::new(kinds)
}

fn plan(provider: &ParsedProvider) -> anyhow::Result<ProviderPlanResult> {
    plan_for_provider(provider, &no_key(), &[], None, &kinds())
}

/// The effort menu a provider's catalog row publishes for `model_id`.
fn row_variants(provider: &ParsedProvider, model_id: &str) -> Vec<String> {
    plan(provider)
        .unwrap()
        .models
        .into_iter()
        .find(|row| row.model_id == model_id)
        .unwrap()
        .reasoning_variants
}

fn labels(protocol: &dyn Protocol) -> Vec<String> {
    protocol
        .reasoning_variant_labels()
        .iter()
        .map(|label| (*label).to_string())
        .collect()
}

fn temp_config(label: &str, yaml: &str) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let dir = std::env::temp_dir().join(format!(
        "hya-cfg-{label}-{}-{nanos}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("config.toml");
    if yaml.contains("[providers") {
        let (config, models) = split_provider_fixture(yaml);
        std::fs::write(&path, config).unwrap();
        std::fs::write(path.with_file_name("models.toml"), models).unwrap();
    } else {
        std::fs::write(&path, yaml).unwrap();
    }
    path
}

#[test]
fn parses_provider_kinds_aliases_empty_and_no_apikey() {
    let _env = StableEnvGuard::new();
    assert!(parse_providers("{}").unwrap().is_empty());

    let parsed = parse_providers(FIXTURE).unwrap();
    assert_eq!(parsed.len(), 4);
    for (id, kind) in [
        ("gw-oai", "openai"),
        ("gw-anth", "anthropic"),
        ("gw-google", "google"),
    ] {
        let provider = parsed.iter().find(|p| p.id == id).unwrap();
        assert_eq!(plan(provider).unwrap().state.kind, kind);
    }

    for kind in ["openai", "openai-compatible", "openai-completion"] {
        let yaml = format!(
            "[providers.gw]\nkind = \"{kind}\"\nbase_url = \"https://gw.example/v1\"\nmodels = [\"m1\"]\n"
        );
        let p = parse_providers(&yaml).unwrap();
        let plan = plan(&p[0]).unwrap();
        assert_eq!((plan.state.kind.as_str(), plan.routes.len()), ("openai", 1));
        assert_eq!(plan.routes[0].kind(), "openai");
        assert_eq!(p[0].api_key, None);
        assert_eq!(p[0].models[0].reasoning_default, None);
    }
    let codex = parse_providers("[providers.c]\nkind = \"openai-chatgpt\"\nbase_url = \"https://api.openai.com/v1\"\nmodels = [\"gpt-5.3-codex\"]\n").unwrap();
    let codex_state = plan(&codex[0]).unwrap().state;
    assert_eq!(
        (
            codex_state.kind.as_str(),
            codex_state.supports_oauth,
            codex_state.min_output_tokens
        ),
        ("openai-chatgpt", true, 16)
    );
    let grok = parse_providers("[providers.g]\nkind = \"grok-build\"\nbase_url = \"https://grok.example/v1\"\nmodels = [\"grok-4.5\"]\n").unwrap();
    assert_eq!(
        row_variants(&grok[0], "grok-4.5"),
        vec!["low", "medium", "high"]
    );
    assert_eq!(grok[0].models[0].reasoning_default, None);
}

#[test]
fn retired_codex_provider_kind_and_oauth_credential_show_the_upgrade_command() {
    let provider = parse_providers(
        "[providers.chatgpt]\nkind = 'openai-codex'\nbase_url = 'https://chatgpt.com/backend-api/codex'\nmodels = ['m']",
    ).unwrap().remove(0);
    let no_auth = ProviderCredential {
        saved: false,
        token: None,
        account_id: None,
        oauth_type: None,
    };
    let kinds = ProviderKinds::core();
    let Err(reason) = super::provider::provider_support(&provider, &no_auth, &kinds) else {
        panic!("the retired kind was accepted");
    };
    for text in [
        "hya/openai-oauth",
        "hya auth login chatgpt --oauth chatgpt-plan",
    ] {
        assert!(reason.contains(text), "{reason}");
    }
    let dir = tempfile::tempdir().unwrap();
    let models_path = dir.path().join("models.toml");
    std::fs::write(&models_path, "schema_version = 1\n[providers.chatgpt]\nkind = 'openai-codex'\nbase_url = 'https://chatgpt.com/backend-api/codex'\nmodels = ['m']\n").unwrap();
    assert_eq!(
        super::validate_models_file(&models_path)
            .unwrap_err()
            .to_string(),
        reason
    );
    std::fs::write(
        crate::app::auth::auth_file_in(dir.path()),
        r#"{"chatgpt":{"type":"oauth","oauth_type":"openai-codex","access_token":"retired-access","refresh_token":"retired-refresh","expires_at":"2030-01-01T00:00:00Z"}}"#,
    ).unwrap();
    let err = crate::app::auth::load_credential_in(dir.path(), "chatgpt")
        .unwrap_err()
        .to_string();
    assert_eq!(err, reason);
    assert!(!err.contains("retired-access") && !err.contains("retired-refresh"));
}

#[test]
fn provider_retry_precedence_defaults_global_per_provider_and_env() {
    let mut env = EnvGuard::new();
    for p in parse_providers(FIXTURE).unwrap() {
        assert_eq!(p.retry, hya_provider::RetryConfig::default());
    }
    let yaml = "[provider_retry]\nmax_attempts = 5\nbackoff_base_ms = 250\nbackoff_max_ms = 60000\n\n[providers.tuned]\nkind = \"openai\"\nbase_url = \"https://a/v1\"\napi_key = \"x\"\nmodels = [\"m1\"]\n\n[providers.tuned.retry]\nmax_attempts = 2\n\n[providers.stock]\nkind = \"openai\"\nbase_url = \"https://b/v1\"\napi_key = \"x\"\nmodels = [\"m2\"]\n";
    let parsed = parse_providers(yaml).unwrap();
    let tuned = parsed.iter().find(|p| p.id == "tuned").unwrap();
    let stock = parsed.iter().find(|p| p.id == "stock").unwrap();
    assert_eq!(tuned.retry.max_attempts, 2);
    assert_eq!(tuned.retry.backoff_base, Duration::from_millis(250));
    assert_eq!(tuned.retry.backoff_max, Duration::from_millis(60_000));
    assert_eq!(stock.retry.max_attempts, 5);

    env.set("HYA_PROVIDER_RETRY_MAX_ATTEMPTS", "7");
    let env_over = parse_providers(yaml).unwrap();
    assert_eq!(
        env_over
            .iter()
            .find(|p| p.id == "tuned")
            .unwrap()
            .retry
            .max_attempts,
        7
    );
}

#[test]
fn credentials_and_secret_templates_resolve_by_provider_kind() {
    let mut env = EnvGuard::new();
    env.set("HYA_TEST_KEY_XYZ", "resolved-secret");
    assert_eq!(
        resolve_secret("{env:HYA_TEST_KEY_XYZ}").unwrap(),
        "resolved-secret"
    );
    assert_eq!(resolve_secret("literal-key").unwrap(), "literal-key");

    let cases = [
        (Some("oauth"), Some("inline"), Some("oauth")),
        (None, Some("inline"), Some("inline")),
        (Some("jwt"), None, Some("jwt")),
        (Some(" "), None, None),
    ];
    for (login, inline, tok) in cases {
        let cred = resolve_provider_credential_with(login, inline);
        assert_eq!(cred.and_then(|cred| cred.token).as_deref(), tok);
    }
}

#[test]
fn reasoning_variants_order_boolean_and_validation() {
    let _env = StableEnvGuard::new();
    let parsed = parse_providers(FIXTURE).unwrap();
    let variants =
        |id: &str, model: &str| row_variants(parsed.iter().find(|p| p.id == id).unwrap(), model);
    assert_eq!(
        variants("gw-oai", "gpt-5.5"),
        vec!["minimal", "low", "medium", "high", "xhigh"]
    );
    assert_eq!(
        variants("gw-anth", "claude-sonnet-4-6"),
        vec!["low", "medium", "high", "xhigh", "max"]
    );
    assert_eq!(
        variants("gw-google", "gemini-2.0-flash"),
        vec!["minimal", "low", "medium", "high", "max"]
    );

    let detailed = parse_providers(
        "[providers.gw]\nkind = \"openai-response\"\nbase_url = \"https://gw.example/v1\"\nmodels = [{ id = \"ordered\", name = \"Ordered\", reasoning = { default = \"medium\", variants = [\"max\", \"high\", \"low\", \"medium\"] } }, { id = \"on\", reasoning = true }, { id = \"off\", reasoning = false }]\n",
    )
    .unwrap()
    .remove(0);
    assert_eq!(detailed.models[0].display_name.as_deref(), Some("Ordered"));
    assert_eq!(
        detailed.models[0].reasoning_variants,
        vec!["max", "high", "low", "medium"]
    );
    assert_eq!(
        detailed.models[0].reasoning_default,
        Some(ReasoningEffort::Medium)
    );
    assert!(!detailed.models[1].variants_configured);
    assert!(
        detailed.models[2].reasoning_variants.is_empty() && detailed.models[2].variants_configured
    );

    let unknown = parse_providers(
        "[providers.g]\nkind = \"openai-responses\"\nbase_url = \"https://x\"\nmodels = [\"m\"]\n",
    )
    .unwrap()
    .remove(0);
    let unsupported = plan(&unknown).unwrap();
    assert!(unsupported.routes.is_empty());
    assert_eq!(unsupported.state.kind, "openai-responses");
    assert_eq!(
        unsupported.state.result,
        hya_provider::ProviderCatalogResult::Unsupported
    );
    assert!(parse_providers("[providers.g]\nkind = \"openai-response\"\nbase_url = \"https://x\"\nmodels = [{ id = \"m\", reasoning = { variants = [\"medium\", \"extreme\"] } }]\n").unwrap_err().to_string().contains("unknown reasoning variant extreme"));
    assert!(parse_providers("[providers.g]\nkind = \"openai-response\"\nbase_url = \"https://x\"\nmodels = [{ id = \"m\", reasoning = { default = \"high\", variants = [\"low\", \"medium\"] } }]\n").unwrap_err().to_string().contains("reasoning default high is not advertised"));
    let off_menu = parse_providers("[providers.g]\nkind = \"grok-build\"\nbase_url = \"https://x\"\nmodels = [{ id = \"m\", reasoning = { default = \"max\" } }]\n").unwrap().remove(0);
    assert!(
        plan(&off_menu)
            .err()
            .unwrap()
            .to_string()
            .contains("reasoning default max is not advertised")
    );
}

#[test]
fn model_limits_and_modalities_validate_and_reach_route_capabilities() {
    let _env = StableEnvGuard::new();
    let yaml = "[providers.12th]\nkind = \"anthropic\"\nbase_url = \"https://api.12th.day/v1\"\nmodels = [\"glm-5.3\", { id = \"glm-5.3-flash\", limit = { context = 1048576, output = 131072 }, modalities = { input = [\"text\", \"image\"] } }, { id = \"glm-5.3-ctx\", limit = { context = 262144 }, modalities = { input = [\"text\"] } }]\n";
    let provider = parse_providers(yaml).unwrap().remove(0);
    let plan = plan(&provider).unwrap();
    let caps = |id: &str| {
        plan.models
            .iter()
            .find(|r| r.model_id == id)
            .unwrap()
            .capabilities
            .clone()
    };
    assert_eq!(
        (
            caps("glm-5.3").max_context,
            caps("glm-5.3").max_output,
            caps("glm-5.3").image_input
        ),
        (0, 0, None)
    );
    assert_eq!(
        (
            caps("glm-5.3-flash").max_context,
            caps("glm-5.3-flash").max_output,
            caps("glm-5.3-flash").image_input
        ),
        (1_048_576, 131_072, Some(true))
    );
    assert_eq!(
        (
            caps("glm-5.3-ctx").max_context,
            caps("glm-5.3-ctx").max_output,
            caps("glm-5.3-ctx").image_input
        ),
        (262_144, 0, Some(false))
    );
    assert_eq!(
        hya_provider::Provider::capabilities(
            &plan.routes[0],
            &hya_native_v3_wire::domain::ModelRef::new("12th/glm-5.3-flash")
        )
        .map(|c| c.max_output),
        Some(131_072)
    );

    for (limit, expected) in [
        ("{ output = 0 }", "limit.output must be a positive integer"),
        (
            "{ context = 0 }",
            "limit.context must be a positive integer",
        ),
        ("{ output = -5 }", "limit.output must be a positive integer"),
        (
            "{ output = 4294967296 }",
            "limit.output must be a positive integer",
        ),
        (
            "{ context = 1000, output = 2000 }",
            "limit.output 2000 exceeds limit.context 1000",
        ),
        ("{ outputs = 2000 }", "unknown limit key outputs"),
        ("[1, 2]", "limit must be a mapping"),
    ] {
        let err = format!("{:#}", parse_providers(&format!("[providers.12th]\nkind = \"anthropic\"\nbase_url = \"https://x\"\nmodels = [{{ id = \"m\", limit = {limit} }}]\n")).unwrap_err());
        assert!(
            err.contains(expected) || err.contains("parse hya models.toml"),
            "{limit}: {err}"
        );
    }
    let modalities_err = format!(
        "{:#}",
        parse_providers("[providers.g]\nkind = \"openai\"\nbase_url = \"https://x\"\nmodels = [{ id = \"m\", modalities = { input = \"image\" } }]\n").unwrap_err()
    );
    assert!(
        modalities_err.contains("parse hya models.toml") && modalities_err.contains("sequence"),
        "{modalities_err}"
    );
}

#[test]
fn model_kind_override_partitions_routes_and_applies_to_cached_rows() {
    let _env = StableEnvGuard::new();
    let yaml = "[providers.12th]\nkind = \"openai-response\"\nbase_url = \"https://api.12th.day/v1\"\nmodels = [\"gpt-6-astra\", { id = \"claude-opus-5\", kind = \"anthropic\" }, { id = \"glm-exp\", kind = \"anthropic\", reasoning = { variants = [\"low\", \"high\"] } }]\n";
    let provider = parse_providers(yaml).unwrap().remove(0);
    assert_eq!(
        row_variants(&provider, "claude-opus-5"),
        labels(kinds().protocol("anthropic").unwrap().as_ref())
    );
    assert_eq!(row_variants(&provider, "glm-exp"), vec!["low", "high"]);

    let plan = plan(&provider).unwrap();
    assert_eq!(plan.routes.len(), 2);
    assert_eq!(plan.routes[0].kind(), "openai-response");
    assert_eq!(plan.routes[1].kind(), "anthropic");
    let mut router = ProviderRouter::new();
    for route in plan.routes {
        router = router.with(std::sync::Arc::new(route));
    }
    assert!(
        router
            .resolve(&hya_native_v3_wire::domain::ModelRef::new(
                "12th/gpt-6-astra"
            ))
            .is_some()
    );
    assert!(
        router
            .resolve(&hya_native_v3_wire::domain::ModelRef::new(
                "12th/claude-opus-5"
            ))
            .is_some()
    );
    assert!(
        router
            .resolve(&hya_native_v3_wire::domain::ModelRef::new("missing"))
            .is_none()
    );

    // Cached row follows the model's effective kind, not the provider's.
    let overridden = parse_providers("[providers.12th]\nkind = \"anthropic\"\nbase_url = \"https://x\"\nmodels = [{ id = \"gpt-6\", kind = \"openai\" }]\n").unwrap().remove(0);
    let plan =
        plan_for_provider(&overridden, &no_key(), &[cached("gpt-6")], None, &kinds()).unwrap();
    assert_eq!(plan.routes[0].kind(), "openai");
    assert_eq!(
        plan.models[0].reasoning_variants,
        labels(&OpenAiChatProtocol)
    );

    // An unregistered entry kind makes the whole provider unsupported;
    // every registered label routes.
    let unknown = parse_providers("[providers.12th]\nkind = \"openai\"\nbase_url = \"https://x\"\nmodels = [{ id = \"m\", kind = \"anthropic-msgs\" }]\n").unwrap().remove(0);
    let plan = plan_for_provider(&unknown, &no_key(), &[], None, &kinds()).unwrap();
    assert!(plan.routes.is_empty() && plan.models.is_empty());
    assert_eq!(
        plan.state.result,
        hya_provider::ProviderCatalogResult::Unsupported
    );
    for label in kinds().labels() {
        let provider = parse_providers(&format!("[providers.12th]\nkind = \"openai\"\nbase_url = \"https://x\"\nmodels = [{{ id = \"m\", kind = \"{label}\" }}]\n")).unwrap().remove(0);
        plan_for_provider(&provider, &no_key(), &[], None, &kinds()).unwrap();
    }
}

#[test]
fn cache_and_config_merge_preserves_overrides_unknowns_and_constraints() {
    let _env = StableEnvGuard::new();
    let provider = parse_providers(
        "[providers.gw]\nkind = \"openai-response\"\nbase_url = \"https://gw.example/v1\"\nmodels = [{ id = \"shared\", name = \"Shared (config)\", limit = { context = 1000 }, reasoning = { default = \"high\" } }, { id = \"pinned-only\", reasoning = false }, \"plain\"]\n",
    )
    .unwrap()
    .remove(0);

    let mut shared = cached("shared");
    shared.display_name = Some("Shared (remote)".into());
    shared.context_limit = 50_000;
    shared.output_limit = 8_000; // exceeds configured context 1000 -> clamped to 0
    shared.reasoning_variants = vec!["low".into(), "medium".into()];
    shared.reasoning_default = Some("low".into());
    let mut remote = cached("remote-only");
    remote.context_limit = 32_000;
    let bare = cached("remote-bare");

    let merged = merge_provider_models(
        &provider,
        &[shared.clone(), remote.clone(), bare.clone()],
        &kinds(),
    )
    .unwrap()
    .models;
    let by_id = |id: &str| merged.iter().find(|m| m.id == id).unwrap();
    assert_eq!(by_id("shared").source, ModelCatalogSource::Overridden);
    assert_eq!(
        by_id("shared").display_name.as_deref(),
        Some("Shared (config)")
    );
    assert_eq!(
        (by_id("shared").limit.context, by_id("shared").limit.output),
        (1_000, 0)
    );
    assert_eq!(by_id("shared").reasoning_variants, vec!["low", "medium"]);
    assert_eq!(
        by_id("shared").reasoning_default,
        Some(ReasoningEffort::High)
    );
    assert_eq!(by_id("remote-only").source, ModelCatalogSource::Discovered);
    assert_eq!(by_id("pinned-only").source, ModelCatalogSource::Configured);
    assert!(by_id("pinned-only").reasoning_variants.is_empty());

    let cfg_plan = plan(&provider).unwrap();
    assert_eq!(cfg_plan.state.source, ProviderCatalogSource::Configured);
    let plan = plan_for_provider(
        &provider,
        &no_key(),
        &[shared, remote, bare],
        None,
        &kinds(),
    )
    .unwrap();
    for id in ["plain", "remote-bare"] {
        let row = plan.models.iter().find(|r| r.model_id == id).unwrap();
        assert_eq!((row.capabilities.max_context, row.reasoning), (0, None));
    }
    assert_eq!(
        hya_provider::Provider::capabilities(
            &plan.routes[0],
            &hya_native_v3_wire::domain::ModelRef::new("gw/plain")
        )
        .map(|c| c.max_context),
        Some(200_000)
    );
}

#[test]
fn upsert_provider_and_oauth_entries_preserve_other_keys_and_models() {
    let _env = StableEnvGuard::new();
    let path = temp_config(
        "upsert",
        "schema_version = 3\ndefault_model = \"gw/m\"\n\n[provider_retry]\nmax_attempts = 5\n\n[providers.gw]\nkind = \"openai\"\nbase_url = \"https://old.example/v1\"\napi_key = \"{env:GW_KEY}\"\nmodels = [\"m\"]\n\n[providers.gw.retry]\nmax_attempts = 2\n",
    );
    assert!(!upsert_provider_entry(&path, "gw", "anthropic", "https://new.example/v1").unwrap());
    assert!(upsert_provider_entry(&path, "fresh", "google", "https://g.example").unwrap());
    // The edit writes any label: callers check it against the registered kinds.
    assert!(upsert_provider_entry(&path, "x", "bogus", "https://x").unwrap());
    let file = parse_models(&std::fs::read_to_string(path.with_file_name("models.toml")).unwrap())
        .unwrap();
    let gw = file.providers.get("gw").unwrap();
    assert_eq!(
        (
            gw.kind.as_deref().unwrap(),
            gw.base_url.as_deref().unwrap(),
            gw.api_key.as_deref()
        ),
        ("anthropic", "https://new.example/v1", Some("{env:GW_KEY}"))
    );
    assert_eq!(file.providers["x"].kind.as_deref(), Some("bogus"));
    assert!(file.providers.get("fresh").unwrap().models.is_empty());

    // OAuth upsert creates with empty models and preserves explicit user models on re-upsert.
    let oauth_path = temp_config("oauth", "").parent().unwrap().join("new.toml");
    upsert_oauth_provider(
        &oauth_path,
        "codex",
        "openai-chatgpt",
        "https://api.openai.com/v1",
    )
    .unwrap();
    let parsed =
        parse_models(&std::fs::read_to_string(oauth_path.with_file_name("models.toml")).unwrap())
            .unwrap();
    assert!(parsed.providers["codex"].models.is_empty());
    assert!(!oauth_path.exists());
    std::fs::write(oauth_path.with_file_name("models.toml"), "schema_version = 1\n\n[providers.codex]\nkind = \"openai-chatgpt\"\nbase_url = \"https://old\"\nmodels = [\"user-model\"]\n").unwrap();
    upsert_oauth_provider(
        &oauth_path,
        "codex",
        "openai-chatgpt",
        "https://api.openai.com/v1",
    )
    .unwrap();
    let parsed =
        parse_models(&std::fs::read_to_string(oauth_path.with_file_name("models.toml")).unwrap())
            .unwrap();
    assert!(
        matches!(parsed.providers["codex"].models.as_slice(), [ModelConfig::Id(id)] if id == "user-model")
    );
}

#[test]
fn set_and_remove_model_entries_patch_preserve_kind_and_validate() {
    let _env = StableEnvGuard::new();
    let path = temp_config(
        "model-edit",
        "schema_version = 3\n\n[providers.gw]\nkind = \"openai\"\nbase_url = \"https://gw.example/v1\"\nmodels = [\"plain\", { id = \"typed\", kind = \"anthropic\", name = \"Mine\", limit = { context = 1000, output = 100 }, reasoning = { variants = [\"low\", \"high\"] } }]\n",
    );
    let entry = |id: &str| {
        parse_providers(&std::fs::read_to_string(path.with_file_name("models.toml")).unwrap())
            .unwrap()
            .remove(0)
            .models
            .into_iter()
            .find(|m| m.id == id)
            .unwrap()
    };

    // Patching one field keeps kind, name, limits, and reasoning variants.
    set_model_entry(
        &path,
        "gw",
        "typed",
        &ModelEntryOverride {
            output_limit: Some(200),
            ..Default::default()
        },
    )
    .unwrap();
    let m = entry("typed");
    assert_eq!(
        (
            m.kind.as_str(),
            m.display_name.as_deref(),
            m.limit.as_ref().map(|l| (l.context, l.output))
        ),
        ("anthropic", Some("Mine"), Some((1000, 200)))
    );
    assert_eq!(m.reasoning_variants, vec!["low", "high"]);

    // Output above kept context fails without modifying file.
    let before = std::fs::read_to_string(path.with_file_name("models.toml")).unwrap();
    assert!(matches!(
        set_model_entry(
            &path,
            "gw",
            "typed",
            &ModelEntryOverride {
                output_limit: Some(2000),
                ..Default::default()
            }
        ),
        Err(ConfigEditError::Invalid(_))
    ));
    assert_eq!(
        std::fs::read_to_string(path.with_file_name("models.toml")).unwrap(),
        before
    );

    // Clearing name and zeroing limits drops limit block; bare string entry converts and reverts cleanly.
    set_model_entry(
        &path,
        "gw",
        "typed",
        &ModelEntryOverride {
            display_name: Some(" ".into()),
            context_limit: Some(0),
            output_limit: Some(0),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(entry("typed").display_name, None);
    assert!(
        !std::fs::read_to_string(path.with_file_name("models.toml"))
            .unwrap()
            .contains("limit")
    );

    set_model_entry(
        &path,
        "gw",
        "vendor/new:free",
        &ModelEntryOverride {
            output_limit: Some(1000),
            ..Default::default()
        },
    )
    .unwrap();
    set_model_entry(
        &path,
        "gw",
        "vendor/new:free",
        &ModelEntryOverride {
            output_limit: Some(0),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(
        std::fs::read_to_string(path.with_file_name("models.toml"))
            .unwrap()
            .contains("\"vendor/new:free\"")
    );
    assert!(remove_model_entry(&path, "gw", "vendor/new:free").unwrap());
    assert!(!remove_model_entry(&path, "gw", "vendor/new:free").unwrap());
    assert!(matches!(
        remove_model_entry(&path, "missing", "m"),
        Err(ConfigEditError::NotFound(_))
    ));
    assert!(matches!(
        set_model_entry(&path, "missing", "m", &Default::default()),
        Err(ConfigEditError::NotFound(_))
    ));
}

#[tokio::test]
async fn implicit_local_presets_start_without_models_dev_metadata() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let mut env = EnvGuard::new();
    env.set("HYA_HOME", home.path());
    env.remove("HYA_CONFIG");
    env.remove("HYA_MODELS_CONFIG");
    env.remove("HYA_DISABLE_MODELS_FETCH");
    env.remove("HYA_DISABLE_LOCAL_DISCOVERY");

    let config = home.path().join("config");
    std::fs::create_dir(&config)?;
    std::fs::write(config.join("config.toml"), "schema_version = 3\n")?;
    let cache = home.path().join("cache");
    std::fs::create_dir(&cache)?;
    std::fs::write(
        cache.join("models-registry.json"),
        r#"{"ollama":{"models":{"test-local":{"name":"Synced name"}}}}"#,
    )?;

    for provider in ["ollama", "lmstudio"] {
        crate::app::model_cache::store_provider_or_warn(provider, &[cached("test-local")]).await;
    }
    let parsed = parse()?.ok_or_else(|| anyhow::anyhow!("missing test config"))?;
    assert_eq!(parsed.provider_count(), 0);
    let resolved = resolve(parsed, &bare_kinds()).await?;
    let ollama = resolved
        .catalog
        .models()
        .iter()
        .find(|model| model.provider_id == "ollama")
        .ok_or_else(|| anyhow::anyhow!("implicit Ollama model missing"))?;
    assert_eq!(ollama.model_id, "test-local");
    assert_ne!(ollama.display_name.as_deref(), Some("Synced name"));
    Ok(())
}

fn bare_kinds() -> std::sync::Arc<ProviderKinds> {
    std::sync::Arc::new(ProviderKinds::core())
}

const MIXED_KINDS: &str = "schema_version = 3\ndefault_model = \"local/qwen\"\n\n[providers.claude]\nkind = \"anthropic\"\nbase_url = \"https://anthropic.example.test/v1\"\napi_key = \"k\"\nmodels = [\"sonnet\"]\n\n[providers.codex]\nkind = \"openai\"\nbase_url = \"https://codex.example.test/v1\"\nmodels = [\"m\"]\n\n[providers.local]\nkind = \"openai\"\nbase_url = \"https://local.example.test/v1\"\napi_key = \"k\"\nmodels = [\"qwen\"]\n";

#[tokio::test]
async fn unregistered_kind_is_unsupported_and_other_providers_route() {
    let home = std::env::temp_dir().join(format!(
        "hya-unsupported-{}",
        hya_native_v3_wire::domain::SessionId::new()
    ));
    let mut env = EnvGuard::with_home(&home, &home);
    env.set("XDG_CACHE_HOME", home.join("cache"));
    std::fs::create_dir_all(home.join("hya")).unwrap();
    env.set("HYA_DISABLE_MODELS_FETCH", "1");
    env.set("HYA_DISABLE_LOCAL_DISCOVERY", "1");
    let (config, models) = split_provider_fixture(MIXED_KINDS);
    std::fs::write(home.join("hya/config.toml"), config).unwrap();
    std::fs::write(home.join("hya/models.toml"), models).unwrap();
    // `codex` holds an OAuth credential whose type no registered kind provides.
    crate::app::auth::save_credential_in(
        &crate::app::auth::auth_dir().unwrap(),
        "codex",
        &crate::app::auth::AuthCredential::OAuth(crate::app::auth::OAuthCredential {
            oauth_type: "other-oauth".into(),
            client_id: None,
            access_token: "a".into(),
            refresh_token: "r".into(),
            expires_at: "2099-01-01T00:00:00Z".into(),
            account_id: None,
            id_token: None,
        }),
    )
    .unwrap();

    let claude = parse_providers(MIXED_KINDS).unwrap().remove(0);
    let reason = super::provider::provider_support(&claude, &no_key(), &bare_kinds())
        .err()
        .unwrap();
    assert_eq!(
        reason,
        "provider claude: kind `anthropic` is not provided by any enabled bundle (enabled kinds: openai, openai-compatible, openai-completion)"
    );

    let resolved = resolve(parse().unwrap().unwrap(), &bare_kinds())
        .await
        .unwrap();
    let state = |id: &str| {
        resolved
            .catalog
            .providers()
            .iter()
            .find(|state| state.provider_id == id)
            .unwrap()
            .clone()
    };
    assert_eq!(
        (state("claude").result, state("claude").kind.as_str()),
        (
            hya_provider::ProviderCatalogResult::Unsupported,
            "anthropic"
        )
    );
    assert_eq!(
        state("codex").result,
        hya_provider::ProviderCatalogResult::Unsupported
    );
    assert_eq!(
        state("local").result,
        hya_provider::ProviderCatalogResult::Models
    );
    let routed = |model: &str| {
        resolved
            .router
            .resolve(&hya_native_v3_wire::domain::ModelRef::new(model))
            .is_some()
    };
    assert!(routed("local/qwen") && !routed("claude/sonnet") && !routed("codex/m"));
    assert_eq!(resolved.default_model, "local/qwen");
    assert!(
        resolved
            .pending_discovery
            .iter()
            .all(|entry| entry.provider_id == "local")
    );

    // With the kinds registered, the same file routes every provider except
    // the one whose OAuth type is still unknown.
    let full = resolve(parse().unwrap().unwrap(), &kinds()).await.unwrap();
    assert!(
        full.router
            .resolve(&hya_native_v3_wire::domain::ModelRef::new("claude/sonnet"))
            .is_some()
    );
    assert!(
        full.router
            .resolve(&hya_native_v3_wire::domain::ModelRef::new("codex/m"))
            .is_none()
    );
    drop(env);
    let _ = std::fs::remove_dir_all(home);
}

#[tokio::test]
async fn edit_succeeds_while_another_providers_kind_is_unregistered() {
    let _env = StableEnvGuard::new();
    let path = temp_config("edit-unregistered", MIXED_KINDS);
    let kinds = bare_kinds();
    crate::app::provider_control::persist_provider_upsert(
        &path,
        "gw",
        "openai",
        "https://gw.example.test/v1",
        crate::app::provider_control::SavedProviderKey::Keep,
        None,
        &kinds,
    )
    .await
    .unwrap();
    set_model_entry(
        &path,
        "claude",
        "opus",
        &ModelEntryOverride {
            display_name: Some("Opus".into()),
            context_limit: None,
            output_limit: None,
            reasoning: None,
        },
    )
    .unwrap();
    // Only the written kind is checked.
    let refused = crate::app::provider_control::persist_provider_upsert(
        &path,
        "other",
        "anthropic",
        "https://other.example.test/v1",
        crate::app::provider_control::SavedProviderKey::Keep,
        None,
        &kinds,
    )
    .await
    .unwrap_err();
    assert!(
        matches!(refused, ConfigEditError::Invalid(ref message) if message.contains("unknown provider kind `anthropic`")),
        "{refused:?}"
    );
    let file = parse_models(&std::fs::read_to_string(path.with_file_name("models.toml")).unwrap())
        .unwrap();
    assert_eq!(file.providers["gw"].kind.as_deref(), Some("openai"));
    assert_eq!(file.providers["claude"].kind.as_deref(), Some("anthropic"));
    assert!(!file.providers.contains_key("other"));
}

#[test]
fn unavailable_model_override_keeps_servable_partitions_online_and_skips_cached_override() {
    const MIXED_GATEWAY: &str = "schema_version = 3\n\n[providers.gw]\nkind = \"openai\"\nbase_url = \"https://gw.example.test/v1\"\nmodels = [\"gpt-5\", { id = \"claude-sonnet\", kind = \"anthropic\" }]\n";
    let provider = parse_providers(MIXED_GATEWAY).unwrap().remove(0);
    // Even if `claude-sonnet` is also in the model cache, its unavailable
    // `kind: anthropic` override must be skipped rather than routed as `openai`.
    let cached = vec![cached("claude-sonnet"), cached("gpt-4o-cached")];
    let merged = merge_provider_models(&provider, &cached, &bare_kinds()).unwrap();
    assert_eq!(merged.skipped.len(), 1);
    assert_eq!(merged.skipped[0].model_id, "claude-sonnet");
    assert_eq!(merged.skipped[0].kind, "anthropic");
    let servable_ids: Vec<&str> = merged.models.iter().map(|m| m.id.as_str()).collect();
    assert_eq!(servable_ids, vec!["gpt-4o-cached", "gpt-5"]);

    let plan = plan_for_provider(&provider, &no_key(), &cached, None, &bare_kinds()).unwrap();
    assert_eq!(
        plan.state.result,
        hya_provider::ProviderCatalogResult::Models
    );
    assert_eq!(plan.routes.len(), 1);
    assert_eq!(plan.routes[0].kind(), "openai");
    let catalog_ids: Vec<&str> = plan.models.iter().map(|m| m.model_id.as_str()).collect();
    assert_eq!(catalog_ids, vec!["gpt-4o-cached", "gpt-5"]);
}

#[tokio::test]
async fn mixed_gateway_scopes_grok_and_codex_session_headers_strictly_to_own_partition() {
    use hya_provider::{
        Provider as _, RequestHeader, RequestPurpose, RouteCredential, bearer_header,
    };
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    struct SessionHeaderProtocol {
        kind: &'static str,
    }
    impl hya_provider::Protocol for SessionHeaderProtocol {
        fn kind(&self) -> &str {
            self.kind
        }
        fn description(&self) -> &str {
            self.kind
        }
        fn auth_headers(
            &self,
            credential: Option<&RouteCredential>,
            _purpose: RequestPurpose,
            model: Option<&str>,
        ) -> Vec<RequestHeader> {
            let mut headers: Vec<_> = bearer_header(credential).into_iter().collect();
            if self.kind == "grok-build" {
                headers.push(RequestHeader::new("x-xai-token-auth", "xai-grok-cli", true));
                headers.push(RequestHeader::new(
                    "x-grok-client-identifier",
                    "grok-cli",
                    true,
                ));
                if let Some(m) = model {
                    headers.push(RequestHeader::new("x-grok-model-override", m, true));
                }
            }
            if self.kind == "openai-chatgpt"
                && let Some(acct) = credential.and_then(|c| c.account_id.as_deref())
            {
                headers.push(RequestHeader::new("chatgpt-account-id", acct, true));
            }
            headers
        }
        fn gateway_auth_headers(
            &self,
            credential: Option<&RouteCredential>,
            _purpose: RequestPurpose,
            _model: Option<&str>,
        ) -> Vec<RequestHeader> {
            bearer_header(credential).into_iter().collect()
        }
        fn encode(
            &self,
            req: &hya_provider::CompletionRequest,
        ) -> Result<serde_json::Value, hya_provider::ProviderError> {
            OpenAiChatProtocol.encode(req)
        }
        fn decoder(
            &self,
            session: hya_native_v3_wire::domain::SessionId,
            message: hya_native_v3_wire::domain::MessageId,
            reasoning: Option<ReasoningEffort>,
        ) -> Box<dyn hya_provider::Decoder> {
            OpenAiChatProtocol.decoder(session, message, reasoning)
        }
    }

    let mut kinds = ProviderKinds::core();
    for kind in ["grok-build", "openai-chatgpt"] {
        kinds
            .register(
                "test",
                hya_provider::ProviderKindEntry {
                    protocol: std::sync::Arc::new(SessionHeaderProtocol { kind }),
                    auth_flow: None,
                },
            )
            .unwrap();
    }

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let mut captured = Vec::new();
        for _ in 0..4 {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let n = socket.read(&mut buf).await.unwrap();
            captured.push(String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase());
            let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
            let resp = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{sse}",
                sse.len()
            );
            socket.write_all(resp.as_bytes()).await.unwrap();
        }
        captured
    });

    let yaml = format!(
        "schema_version = 3\n\n[providers.gw]\nkind = \"openai\"\nbase_url = \"http://{addr}/v1\"\nmodels = [\"gpt-5\", {{ id = \"grok-via-gw\", kind = \"grok-build\" }}, {{ id = \"codex-via-gw\", kind = \"openai-chatgpt\" }}]\n\n[providers.grok_direct]\nkind = \"grok-build\"\nbase_url = \"http://{addr}/v1\"\nmodels = [\"grok-4.5\"]\n\n[providers.codex_direct]\nkind = \"openai-chatgpt\"\nbase_url = \"http://{addr}/v1\"\nmodels = [\"gpt-5-codex\"]\n"
    );
    let providers = parse_providers(&yaml).unwrap();
    let shared_cred = ProviderCredential {
        saved: false,
        token: Some("tok-123".into()),
        account_id: Some("acct-secret".into()),
        oauth_type: None,
    };

    let gw = providers.iter().find(|p| p.id == "gw").unwrap();
    let gw_plan = plan_for_provider(gw, &shared_cred, &[], None, &kinds).unwrap();
    let grok_gw_route = gw_plan
        .routes
        .iter()
        .find(|r| r.kind() == "grok-build")
        .unwrap();
    let codex_gw_route = gw_plan
        .routes
        .iter()
        .find(|r| r.kind() == "openai-chatgpt")
        .unwrap();

    let grok_direct = providers.iter().find(|p| p.id == "grok_direct").unwrap();
    let grok_direct_plan = plan_for_provider(grok_direct, &shared_cred, &[], None, &kinds).unwrap();
    let codex_direct = providers.iter().find(|p| p.id == "codex_direct").unwrap();
    let codex_direct_plan =
        plan_for_provider(codex_direct, &shared_cred, &[], None, &kinds).unwrap();

    let make_req = |model: &str| hya_provider::CompletionRequest {
        model: hya_native_v3_wire::domain::ModelRef::new(model),
        system: None,
        messages: vec![],
        tools: vec![],
        max_output_tokens: None,
        temperature: None,
        reasoning: None,
        headers: Default::default(),
    };

    let _ = grok_gw_route
        .stream(
            make_req("grok-via-gw"),
            hya_native_v3_wire::domain::SessionId::new(),
            hya_native_v3_wire::domain::MessageId::new(),
        )
        .await
        .unwrap();
    let _ = codex_gw_route
        .stream(
            make_req("codex-via-gw"),
            hya_native_v3_wire::domain::SessionId::new(),
            hya_native_v3_wire::domain::MessageId::new(),
        )
        .await
        .unwrap();
    let _ = grok_direct_plan.routes[0]
        .stream(
            make_req("grok-4.5"),
            hya_native_v3_wire::domain::SessionId::new(),
            hya_native_v3_wire::domain::MessageId::new(),
        )
        .await
        .unwrap();
    let _ = codex_direct_plan.routes[0]
        .stream(
            make_req("gpt-5-codex"),
            hya_native_v3_wire::domain::SessionId::new(),
            hya_native_v3_wire::domain::MessageId::new(),
        )
        .await
        .unwrap();

    let reqs = server.await.unwrap();
    // Mixed OpenAI gateway partitions must NOT leak Grok or Codex session headers.
    assert!(!reqs[0].contains("x-xai-token-auth"), "{}", reqs[0]);
    assert!(!reqs[0].contains("x-grok-client-identifier"), "{}", reqs[0]);
    assert!(!reqs[0].contains("x-grok-model-override"), "{}", reqs[0]);
    assert!(!reqs[1].contains("chatgpt-account-id"), "{}", reqs[1]);
    // Direct Grok and Codex partitions MUST still send their session headers.
    assert!(
        reqs[2].contains("x-xai-token-auth: xai-grok-cli"),
        "{}",
        reqs[2]
    );
    assert!(
        reqs[2].contains("x-grok-client-identifier: grok-cli"),
        "{}",
        reqs[2]
    );
    assert!(
        reqs[3].contains("chatgpt-account-id: acct-secret"),
        "{}",
        reqs[3]
    );
}

#[test]
fn configured_builtin_bundles_surfaces_config_parse_errors() {
    let broken = temp_config("broken-bundles", "schema_version = 3\nbundles = [\n");
    let err = super::file::configured_builtin_bundles_at(&broken).unwrap_err();
    assert!(
        format!("{err:#}").contains("parse hya config.toml"),
        "expected parse error, got: {err:#}"
    );

    let v1 = temp_config("v1-bundles", "default_model = \"hya/offline\"\n");
    let err = super::file::configured_builtin_bundles_at(&v1).unwrap_err();
    assert!(
        format!("{err:#}").contains("schema_version = 3"),
        "expected schema_version error, got: {err:#}"
    );

    let blank = temp_config("blank-bundles", "   \n");
    assert!(super::file::configured_builtin_bundles_at(&blank).is_err());
}

#[test]
fn preset_models_enrich_cached_rows_and_keep_explicit_exclusions() {
    let _env = StableEnvGuard::new();
    let mut providers = parse_providers(
        r#"
[providers.anthropic]
api_key = "test"
include = ["claude-*"]
exclude = ["*-private", "claude-sonnet-4-6"]

[providers.anthropic.models."claude-sonnet-4-6"]
name = "My Sonnet"
limit = { output = 8192 }
"#,
    )
    .unwrap();
    let provider = &mut providers[0];
    assert_eq!(provider.kind, "anthropic");
    assert_eq!(provider.base_url, "https://api.anthropic.com/v1");
    provider.registry = Some(std::sync::Arc::new(
        hya_provider::registry::parse_models_dev_json(r#"{"anthropic":{"models":{
            "claude-sonnet-4-6":{"limit":{"context":123456},"cost":{"input":4,"output":16,"tiers":[]}}
        }}}"#).unwrap()
    ));
    let rows = [
        crate::app::model_cache::CachedModel {
            output_limit: 16384,
            tools: Some(false),
            ..cached("claude-sonnet-4-6")
        },
        cached("claude-private"),
        cached("other"),
    ];
    let plan = plan_for_provider(provider, &no_key(), &rows, None, &kinds()).unwrap();
    assert_eq!(plan.models.len(), 1);
    let row = &plan.models[0];
    assert_eq!(row.source, ModelCatalogSource::Overridden);
    assert_eq!(row.display_name.as_deref(), Some("My Sonnet"));
    assert_eq!(row.capabilities.max_context, 123456);
    assert_eq!(row.capabilities.max_output, 8192);
    assert_eq!(row.capabilities.image_input, Some(true));
    assert_eq!(row.reasoning, Some(true));
    assert!(!row.capabilities.streaming_tool_calls);
    assert_eq!(row.capabilities.cost.unwrap().input, 4.0);
}

#[test]
fn rejects_legacy_provider_table_with_migration_guidance() {
    let error = parse_config("schema_version = 3\n[providers]\n").unwrap_err();
    assert!(
        error
            .to_string()
            .contains("move [providers] from config.toml to models.toml")
    );
}

#[test]
fn relative_and_environment_models_paths_are_used_by_the_editor() {
    let mut env = EnvGuard::new();
    env.remove("HYA_MODELS_CONFIG");
    let config = temp_config(
        "models-path",
        "schema_version = 3\nmodels_file = \"custom/models.toml\"\n",
    );
    let selected = config.with_file_name("custom/models.toml");
    upsert_provider_entry(&config, "test", "openai", "https://test.example/v1").unwrap();
    assert!(selected.is_file());
    assert!(!config.with_file_name("models.toml").exists());

    let override_path = config.with_file_name("override.toml");
    env.set("HYA_MODELS_CONFIG", &override_path);
    std::fs::write(
        &override_path,
        r#"schema_version = 1
[providers.test]
kind = "openai"
base_url = "https://test.example/v1"

# Keep this note
[providers.test.models."vendor/model"]
tools = false
"#,
    )
    .unwrap();
    set_model_entry(
        &config,
        "test",
        "vendor/model",
        &ModelEntryOverride {
            display_name: Some("Named Model".to_string()),
            ..Default::default()
        },
    )
    .unwrap();
    let rendered = std::fs::read_to_string(&override_path).unwrap();
    assert!(rendered.contains("# Keep this note"));
    assert!(rendered.contains("tools = false"));
    assert!(rendered.contains("name = \"Named Model\""));
    assert!(remove_model_entry(&config, "test", "vendor/model").unwrap());
    assert!(!remove_model_entry(&config, "test", "vendor/model").unwrap());
    assert!(
        std::fs::read_to_string(&selected)
            .unwrap()
            .contains("models = []")
    );
}

#[test]
fn profile_relative_models_file_resolves_against_declaring_profile() {
    let mut env = EnvGuard::new();
    env.remove("HYA_MODELS_CONFIG");
    env.remove("HYA_PROFILE");
    let config = temp_config("profile-models-path", "schema_version = 3\n");
    let profiles_dir = config.with_file_name("profiles");
    std::fs::create_dir_all(&profiles_dir).unwrap();
    std::fs::write(
        profiles_dir.join("work.toml"),
        "models_file = \"work-models.toml\"\n",
    )
    .unwrap();
    std::fs::write(
        profiles_dir.join("work-models.toml"),
        "schema_version = 1\n[providers.corp]\nkind = \"openai\"\nbase_url = \"https://corp.example/v1\"\nmodels = [\"m1\"]\n",
    )
    .unwrap();
    env.set("HYA_CONFIG", &config);
    env.set("HYA_PROFILE", "work");
    let expected = profiles_dir.join("work-models.toml");
    assert_eq!(active_models_path().unwrap(), expected);
    let declarations = provider_declarations().unwrap();
    assert_eq!(declarations.len(), 1);
    assert_eq!(declarations[0].id, "corp");
}

#[test]
fn toml_parse_error_never_echoes_adjacent_inline_secret() {
    let sentinel = "sk-super-secret-sentinel-987654321";
    let bad = format!(
        "schema_version = 1\n[providers.gw]\nkind = \"openai\"\nbase_url = \"https://gw.example/v1\"\napi_key = \"{sentinel}\"\nenabled = \"not-a-bool\"\n"
    );
    let err = super::models_file::parse_models(&bad).unwrap_err();
    let rendered = format!("{err:#}");
    assert!(
        !rendered.contains(sentinel),
        "TOML parse error leaked secret: {rendered}"
    );
    assert!(rendered.contains("line"), "{rendered}");
}

#[test]
fn saved_credential_wins_over_unresolved_inline_api_key() {
    let home = std::env::temp_dir().join(format!(
        "hya-saved-cred-win-{}",
        hya_native_v3_wire::domain::SessionId::new()
    ));
    let mut env = EnvGuard::with_home(&home, &home);
    env.set("XDG_DATA_HOME", home.join("data"));
    env.remove("MISSING_OLD_API_KEY_SENTINEL");
    crate::app::auth::save_credential_in(
        &crate::app::auth::auth_dir().unwrap(),
        "gw",
        &crate::app::auth::AuthCredential::Api {
            token: "saved-token".into(),
        },
    )
    .unwrap();
    let models = super::models_file::parse_models(
        "schema_version = 1\n[providers.gw]\nkind = \"openai\"\nbase_url = \"https://gw.example/v1\"\napi_key = \"{env:MISSING_OLD_API_KEY_SENTINEL}\"\nmodels = [\"m1\"]\n",
    )
    .unwrap();
    let parsed = super::provider::resolve_providers_filtered(&models, None, None, true).unwrap();
    let cred = super::provider::resolve_provider_credential(&parsed[0]).unwrap();
    assert_eq!(cred.token.as_deref(), Some("saved-token"));
    let _ = std::fs::remove_dir_all(&home);
}

#[tokio::test]
async fn published_route_uses_external_oauth_login_and_changed_issuer() -> anyhow::Result<()> {
    use hya_provider::Provider as _;
    let home = tempfile::tempdir()?;
    let _env = EnvGuard::with_home(home.path(), home.path());
    let dir = crate::app::auth::auth_dir().unwrap();
    std::fs::create_dir_all(&dir)?;
    let body = "data: [DONE]\n\n";
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let (url, _, requests) =
        hya_provider_test_support::start_scripted_server(vec![response; 3]).await;
    let parsed = parse_providers(&format!(
        "schema_version = 3\n[providers.oauth-test]\nkind = 'openai'\nbase_url = '{url}'\nmodels = ['m']\n"
    ))?;
    let provider = parsed.first().unwrap();
    let mut initial = no_key();
    initial.token = Some("initial-api-key".into());
    let plan = plan_for_provider(provider, &initial, &[], None, &kinds())?;
    let route = &plan.routes[0];
    let cache = crate::app::auth::cached_auth(&dir);
    let request = || hya_provider::CompletionRequest {
        model: "oauth-test/m".into(),
        system: None,
        messages: vec![],
        tools: vec![],
        max_output_tokens: None,
        temperature: None,
        reasoning: None,
        headers: Default::default(),
    };
    drop(
        route
            .stream(
                request(),
                hya_native_v3_wire::domain::SessionId::new(),
                hya_native_v3_wire::domain::MessageId::new(),
            )
            .await?,
    );
    for (issuer, access) in [
        ("chatgpt-plan", "external-first"),
        ("grok-build", "external-second"),
    ] {
        let staging = tempfile::tempdir_in(&dir)?;
        crate::app::auth::save_credential_in(
            staging.path(),
            "oauth-test",
            &crate::app::auth::AuthCredential::OAuth(crate::app::auth::OAuthCredential {
                oauth_type: issuer.into(),
                client_id: Some(format!("client-{issuer}")),
                access_token: access.into(),
                refresh_token: "refresh".into(),
                expires_at: "2099-01-01T00:00:00Z".into(),
                account_id: None,
                id_token: None,
            }),
        )?;
        std::fs::rename(
            crate::app::auth::auth_file_in(staging.path()),
            crate::app::auth::auth_file_in(&dir),
        )?;
        // Wait for the watcher without forcing a reload, then issue a request
        // against the same published route.
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if cache
                    .credential("oauth-test", false)?
                    .is_some_and(|saved| saved.credential().access_token() == access)
                {
                    return Ok::<_, std::io::Error>(());
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await??;
        drop(
            route
                .stream(
                    request(),
                    hya_native_v3_wire::domain::SessionId::new(),
                    hya_native_v3_wire::domain::MessageId::new(),
                )
                .await?,
        );
    }
    let store =
        crate::app::auth::JsonFileCredentialStore::new(crate::app::auth::auth_file_in(&dir));
    let logout = store.begin_logout("oauth-test", 1)?.unwrap();
    let Err(during) = route
        .stream(
            request(),
            hya_native_v3_wire::domain::SessionId::new(),
            hya_native_v3_wire::domain::MessageId::new(),
        )
        .await
    else {
        panic!("route used an account during revocation");
    };
    assert!(during.to_string().contains("is signing out"));
    logout.finish(false)?;
    let Err(after) = route
        .stream(
            request(),
            hya_native_v3_wire::domain::SessionId::new(),
            hya_native_v3_wire::domain::MessageId::new(),
        )
        .await
    else {
        panic!("route used a signed-out account");
    };
    assert!(
        after
            .to_string()
            .contains("hya auth login oauth-test --oauth grok-build --account 1")
    );
    let requests = requests.lock().unwrap();
    for (request, token) in
        requests
            .iter()
            .zip(["initial-api-key", "external-first", "external-second"])
    {
        assert!(request.headers.contains(&format!("Bearer {token}")));
    }
    assert_eq!(requests.len(), 3);
    Ok(())
}
