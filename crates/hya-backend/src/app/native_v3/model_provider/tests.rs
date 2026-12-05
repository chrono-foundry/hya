#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::{collections::BTreeMap, sync::OnceLock, time::Duration};

use crate::bundle::{BundleSource, PreparedCatalog, SourceFile};
use crate::provider::{
    OAuthCredential, OAuthError, OAuthHttpClient, OAuthLoginRequest, RetryConfig, RouteCredential,
    http::HttpProvider, oauth::OAuthHttpResponse,
};
use async_trait::async_trait;
use axum::{Router, body::Body, extract::Request, http::Response, routing::post};
use futures::StreamExt;
use hya_native_v3_wire::domain::{FinishReason, Message, ModelRef, Part, PartId};
use serde_json::{Value, json};

use super::*;
use crate::app::provider_kinds::ProviderKinds;

fn kinds() -> ProviderKinds {
    static CATALOG: OnceLock<PreparedCatalog> = OnceLock::new();
    let cat = CATALOG.get_or_init(|| {
        let path = std::env::current_exe()
            .unwrap()
            .ancestors()
            .map(|p| {
                p.join(format!(
                    "examples/{}test_v3_provider_peer{}",
                    std::env::consts::DLL_PREFIX,
                    std::env::consts::DLL_SUFFIX
                ))
            })
            .find(|p| p.is_file())
            .expect("Cargo must build the test peer example");
        let manifest = r#"kind: Bundle
schema_version: 2
identity: { id: test/provider-peer, version: 1.0.0, publisher: test }
runtime:
  kind: native
  abi_version: 3
  required_interfaces:
    - { interface_id: 2, min_revision: 1 }
    - { interface_id: 203, min_revision: 2 }
  optional_interfaces:
    - { interface_id: 12, min_revision: 2 }
  library: native/libprovider-peer.so
  capabilities: [providers, rewriters, tools, services]
"#;
        crate::bundle::prepare::prepare_package(BundleSource::new(
            "test-provider-peer",
            vec![
                SourceFile::new("bundle.yaml", manifest.as_bytes().to_vec()),
                SourceFile::new("native/libprovider-peer.so", std::fs::read(path).unwrap()),
            ],
        ))
        .unwrap()
    });
    let bundle = &cat.bundles()[0];
    ProviderKinds::from_bundles(BTreeMap::from([(
        bundle.identity().id.clone(),
        Arc::new(crate::app::provider_kinds::BundleKinds::load(bundle, false).unwrap()),
    )]))
    .unwrap()
}

#[tokio::test]
async fn http_route_flushes_pre_error_events_and_eof_reasoning() {
    let kinds = kinds();
    assert_eq!(
        kinds.protocol("fixture-alias").unwrap().min_output_tokens(),
        9
    );
    assert_eq!(
        kinds.protocol("fixture").unwrap().reasoning_replay_policy(),
        ReasoningReplayPolicy::SignedCurrentTurn
    );
    let app = Router::new().route(
        "/chat",
        post(|req: Request| async {
            assert_eq!(req.headers()["authorization"], "Bearer fixture-token");
            let input: Value =
                serde_json::from_slice(&axum::body::to_bytes(req.into_body(), 1024 * 1024).await.unwrap()).unwrap();
            let prefix = concat!(
                "data: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"delta\":\"a\"}\n\n",
                "data: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"delta\":\"b\"}\n\n",
            );
            let suffix = if input["model"] == "error" {
                "data: {\"error\":{\"message\":\"oops\"}}\n\ndata: ignored\n\n"
            } else {
                "data: {\"type\":\"response.completed\",\"response\":{\"output\":[{\"type\":\"message\"},{\"type\":\"reasoning\",\"encrypted_content\":\"ciphertext\"}]}}\n\n"
            };
            Response::builder()
                .header("content-type", "text/event-stream")
                .body(Body::from([prefix, suffix].concat()))
                .unwrap()
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let route = HttpProvider::new(
        "fixture",
        kinds.protocol("fixture").unwrap().clone(),
        &base,
        Some(RouteCredential::new(
            "fixture-token",
            Some("fixture-account".into()),
        )),
        ["error".into(), "eof".into()],
    )
    .unwrap()
    .with_host_codec(kinds.host_codec("fixture").unwrap().clone())
    .with_session_headers(false)
    .with_retry(RetryConfig {
        max_attempts: 1,
        ..Default::default()
    });

    for model in ["error", "eof"] {
        let req = CompletionRequest {
            model: ModelRef::new(model),
            system: Some("be concise".into()),
            messages: vec![Message::User {
                id: MessageId::new(),
                parts: vec![Part::Text {
                    id: PartId::new(),
                    text: "hello".into(),
                }],
            }],
            tools: Vec::new(),
            temperature: Some(0.2),
            max_output_tokens: Some(64),
            reasoning: None,
            headers: Default::default(),
        };
        let mut stream = route
            .stream_batches(req, SessionId::new(), MessageId::new())
            .await
            .unwrap();
        let events = stream.next().await.unwrap().unwrap();
        let [
            Event::TextStart { part: text, .. },
            Event::TextDelta { part, delta, .. },
        ] = events.as_slice()
        else {
            panic!("unexpected text events {events:?}");
        };
        assert_eq!((text, delta.as_str()), (part, "ab"));
        let next = stream.next().await.unwrap();
        if model == "error" {
            assert!(next.unwrap_err().to_string().contains("oops"));
        } else {
            let events = next.unwrap();
            let [
                Event::TextEnd { part, .. },
                Event::ReasoningStart { part: reason, .. },
                Event::ReasoningEnd {
                    part: end,
                    provider_data: Some(value),
                    ..
                },
                Event::MessageFinished {
                    finish: FinishReason::Stop,
                    ..
                },
            ] = events.as_slice()
            else {
                panic!("unexpected EOF events {events:?}");
            };
            assert_eq!((text, reason), (part, end));
            assert_eq!(
                value,
                &json!({"type":"reasoning", "encrypted_content":"ciphertext"})
            );
        }
        assert!(stream.next().await.is_none());
    }
    server.abort();
    let _ = server.await;
}

const ACCESS_JWT: &str = "e30.eyJzdWIiOiJhY2Nlc3MifQ.sig";
const ID_JWT: &str = "e30.eyJzdWIiOiJmaXh0dXJlIiwiZW1haWwiOiJmaXh0dXJlQGV4YW1wbGUuaW52YWxpZCJ9.sig";

struct OAuthHttp {
    host_id: std::path::PathBuf,
}

#[async_trait]
impl OAuthHttpClient for OAuthHttp {
    async fn post_form(
        &self,
        url: &str,
        form: &[(String, String)],
    ) -> Result<OAuthHttpResponse, OAuthError> {
        use tokio::io::AsyncWriteExt as _;
        let body = match url {
            "https://example.invalid/probe" => {
                let host_id = std::fs::read_to_string(&self.host_id).unwrap();
                assert_eq!(
                    form,
                    &[
                        ("client_id".into(), "previous-client".into()),
                        ("host_id".into(), host_id),
                    ]
                );
                let mut cb = tokio::net::TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, 1455))
                    .await
                    .unwrap();
                cb.write_all(b"GET /auth/callback?state=fixture-state&code=fixture-code&client_id=issued-client&scope=openid+email HTTP/1.1\r\n\r\n")
                    .await
                    .unwrap();
                json!({})
            }
            "https://example.invalid/token" if form == [("code".into(), "fixture-code".into())] => {
                json!({"access_token": ACCESS_JWT, "refresh_token": "refresh", "id_token": ID_JWT})
            }
            "https://example.invalid/token" => {
                assert_eq!(
                    form,
                    &[
                        ("client_id".into(), "issued-client".into()),
                        ("refresh_token".into(), "refresh".into()),
                    ]
                );
                json!({"access_token": ACCESS_JWT})
            }
            _ => panic!("unexpected OAuth request to {url}"),
        };
        Ok(OAuthHttpResponse {
            status: 200,
            body: body.to_string(),
        })
    }
    async fn post_json(&self, _: &str, _: &Value) -> Result<OAuthHttpResponse, OAuthError> {
        panic!("fixture OAuth uses form requests")
    }
}

#[tokio::test]
async fn oauth_control_resolves_scoped_tokens_and_returns_host_credential() {
    let root = tempfile::tempdir().unwrap();
    let mut env = crate::app::test_env::EnvGuard::new();
    env.set("HYA_HOME", root.path());
    let kinds = kinds();
    let flow = kinds.auth_flow("fixture-oauth").unwrap();
    assert!(flow.supports_loopback());
    let host_id = root.path().join("data/oauth-host-id");
    let http = Arc::new(OAuthHttp {
        host_id: host_id.clone(),
    });
    let req = OAuthLoginRequest {
        client_id: Some("previous-client".into()),
        login_hint: None,
        id_token_hint: None,
        loopback: false,
        browser: Some(false),
        timeout: Duration::from_secs(5),
    };
    let cred: OAuthCredential = flow.login(req, http.clone()).await.unwrap();
    assert_eq!(cred.access_token, ACCESS_JWT);
    assert_eq!(cred.refresh_token, "refresh");
    assert_eq!(cred.client_id.as_deref(), Some("issued-client"));
    std::fs::remove_file(&host_id).unwrap();
    assert_eq!(flow.refresh(&cred, http).await.unwrap(), cred);
    assert!(!host_id.exists());
}
