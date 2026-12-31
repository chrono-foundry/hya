//! Provider kind registration: labels, aliases, and OAuth types.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;

use crate::provider_test_support::stub_protocol;
use futures::future::BoxFuture;
use hya_backend::provider::{
    OAuthCredential, OAuthError, OAuthLoginRequest, ProviderAuthFlow, ProviderKindEntry,
    ProviderKinds,
};

struct Flow(&'static str);

impl ProviderAuthFlow for Flow {
    fn oauth_type(&self) -> &str {
        self.0
    }
    fn default_base_url(&self) -> &str {
        "https://example.test/v1"
    }
    fn default_model(&self) -> &str {
        "model"
    }
    fn login<'a>(
        &'a self,
        _request: OAuthLoginRequest,
        _http: Arc<dyn hya_backend::provider::OAuthHttpClient>,
    ) -> BoxFuture<'a, Result<OAuthCredential, OAuthError>> {
        Box::pin(async move { Err(OAuthError::Timeout("not interactive".into())) })
    }
    fn refresh<'a>(
        &'a self,
        credential: &'a OAuthCredential,
        _http: Arc<dyn hya_backend::provider::OAuthHttpClient>,
    ) -> BoxFuture<'a, Result<OAuthCredential, OAuthError>> {
        Box::pin(async move { Ok(credential.clone()) })
    }
}

fn entry(label: &str, flow: Option<&'static str>) -> ProviderKindEntry {
    ProviderKindEntry {
        protocol: stub_protocol(label),
        auth_flow: flow.map(|oauth_type| Arc::new(Flow(oauth_type)) as Arc<dyn ProviderAuthFlow>),
    }
}

#[test]
fn provider_kinds_find_a_protocol_by_label_alias_and_oauth_type() {
    let mut kinds = ProviderKinds::core();
    assert_eq!(
        kinds.labels().collect::<Vec<_>>(),
        ["openai", "openai-compatible", "openai-completion"]
    );
    assert!(kinds.protocol("openai-compatible").is_some());
    assert!(kinds.protocol("anthropic").is_none());

    kinds.register("hya/provider-x", entry("x", Some("x-oauth")));
    assert!(kinds.supports_oauth("x"));
    assert!(!kinds.supports_oauth("openai"));
    assert_eq!(kinds.auth_flow("x-oauth").unwrap().oauth_type(), "x-oauth");
    assert!(kinds.auth_flow("y-oauth").is_none());

    assert_eq!(kinds.source("x"), Some("hya/provider-x"));
}
