#![allow(clippy::unwrap_used)]

use std::convert::Infallible;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

use futures::{future::try_join_all, poll};
use http_body_util::{BodyExt as _, Full, StreamBody};
use hyper::body::Frame;
use hyper::{
    Response,
    server::conn::{http1, http2},
    service::service_fn,
};
use hyper_util::rt::{TokioExecutor, TokioIo};
use rustls::pki_types::PrivatePkcs8KeyDer;
use tokio::net::TcpListener;
use tokio::task::JoinSet;
use tokio_rustls::TlsAcceptor;

use super::*;

fn tls_fixture(protocol: &[u8]) -> (TlsAcceptor, reqwest::Certificate) {
    let cert = rcgen::generate_simple_self_signed(vec!["localhost".to_owned()]).unwrap();
    let mut tls = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(
        vec![cert.cert.der().clone()],
        PrivatePkcs8KeyDer::from(cert.key_pair.serialize_der()).into(),
    )
    .unwrap();
    tls.alpn_protocols = vec![protocol.to_vec()];
    (
        TlsAcceptor::from(Arc::new(tls)),
        reqwest::Certificate::from_der(cert.cert.der()).unwrap(),
    )
}

fn trust_fixture(route: &HttpProvider, root: reqwest::Certificate, addr: std::net::SocketAddr) {
    for shard in &route.core.clients {
        assert!(
            shard
                .client
                .set(Ok(ClientShard::builder()
                    .no_proxy()
                    .add_root_certificate(root.clone())
                    .resolve("localhost", addr)
                    .build()
                    .unwrap()))
                .is_ok()
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn thousand_sse_streams_fit_the_peer_http2_slots() {
    const STREAMS: usize = 1000;
    let (tls, root) = tls_fixture(b"h2");
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base = format!("https://localhost:{}/v1", addr.port());
    let served = Arc::new(AtomicUsize::new(0));
    let serving_connections = Arc::new(AtomicUsize::new(0));
    let established = Arc::new(AtomicUsize::new(0));
    let server = tokio::spawn({
        let served = served.clone();
        let established = established.clone();
        let serving_connections = serving_connections.clone();
        async move {
            let mut connections = JoinSet::new();
            loop {
                tokio::select! {
                    result = listener.accept() => {
                        let (socket, _) = result.unwrap();
                        let (tls, served, serving_connections) =
                            (tls.clone(), served.clone(), serving_connections.clone());
                        let established = established.clone();
                        connections.spawn(async move {
                            let Ok(socket) = tls.accept(socket).await else { return };
                            established.fetch_add(1, Relaxed);
                            let requests = Arc::new(AtomicUsize::new(0));
                            let service = service_fn(move |request: hyper::Request<hyper::body::Incoming>| {
                                let (requests, serving_connections, served) =
                                    (requests.clone(), serving_connections.clone(), served.clone());
                                async move {
                                    request.into_body().collect().await.unwrap();
                                    if requests.fetch_add(1, Relaxed) == 0 {
                                        serving_connections.fetch_add(1, Relaxed);
                                    }
                                    served.fetch_add(1, Relaxed);
                                    let body = StreamBody::new(futures::stream::pending::<
                                        Result<Frame<hyper::body::Bytes>, Infallible>,
                                    >());
                                    Ok::<_, Infallible>(Response::new(body))
                                }
                            });
                            let _ = http2::Builder::new(TokioExecutor::new())
                                .max_concurrent_streams(100)
                                .serve_connection(TokioIo::new(socket), service).await;
                            established.fetch_sub(1, Relaxed);
                        });
                    }
                    _ = connections.join_next(), if !connections.is_empty() => {}
                }
            }
        }
    });

    let route = HttpProvider::new_openai_chat("test", &base, None, ["model".to_owned()])
        .unwrap()
        .with_response_header_timeout(Duration::from_secs(10));
    trust_fixture(&route, root, addr);

    let result = timeout(
        Duration::from_secs(12),
        try_join_all((0..STREAMS).map(|_| {
            route.open_encoded(
                PreparedRequest {
                    model: ModelRef::new("model"),
                    reasoning: None,
                    headers: BTreeMap::new(),
                    body: Bytes::from_static(br#"{"model":"model","stream":true}"#),
                },
                SessionId::new(),
                MessageId::new(),
            )
        })),
    )
    .await;
    let opened = served.load(Relaxed);
    let sockets = serving_connections.load(Relaxed);
    eprintln!(
        "streams={opened} HTTP/2 sockets={sockets} unadmitted={}",
        STREAMS - opened
    );
    // The peer keeps every response open. Every request must reach headers
    // without any earlier request freeing a stream slot.
    let streams = result.unwrap().unwrap();
    assert_eq!(opened, STREAMS);
    assert!((10..=16).contains(&sockets));
    // All bodies remain open, so an extra cold connection would stay visible.
    timeout(Duration::from_secs(1), async {
        while established.load(Relaxed) != sockets {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        route
            .core
            .clients
            .iter()
            .map(|s| s.slots.available_permits())
            .sum::<usize>(),
        ROUTE_REQUESTS - STREAMS
    );
    drop(streams);
    timeout(Duration::from_secs(2), async {
        while route
            .core
            .clients
            .iter()
            .any(|s| s.slots.available_permits() != STREAMS_PER_SHARD)
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    server.abort();
    let _ = server.await;
}

#[tokio::test(start_paused = true)]
async fn saturated_route_waits_for_a_slot_or_returns_a_transient_timeout() {
    let route = HttpProvider::new_openai_chat("test", "https://localhost", None, ["model".into()])
        .unwrap()
        .with_response_header_timeout(Duration::from_secs(10));
    let core = &route.core;
    // Reserve the route capacity without competing for the process budget
    // with the thousand-stream test running in another Tokio runtime.
    let mut active = core
        .route_slots
        .acquire_many(ROUTE_REQUESTS as u32)
        .await
        .unwrap();

    let mut waiting = std::pin::pin!(core.request_slot());
    assert!(poll!(waiting.as_mut()).is_pending());
    tokio::time::advance(Duration::from_secs(9)).await;
    assert!(poll!(waiting.as_mut()).is_pending());
    drop(active.split(1).unwrap());
    let admitted = waiting.await.unwrap().1;

    let mut waiting = std::pin::pin!(core.request_slot());
    assert!(poll!(waiting.as_mut()).is_pending());
    tokio::time::advance(Duration::from_secs(10)).await;
    match waiting.await {
        Err(error) => {
            assert!(error.is_retryable_before_stream());
            assert!(error.to_string().contains("slot wait exceeded"));
        }
        Ok(_) => panic!("a full route admitted an extra request"),
    }
    drop((active, admitted));
    assert_eq!(core.route_slots.available_permits(), ROUTE_REQUESTS);
}

#[tokio::test]
async fn concurrent_http1_requests_dial_in_parallel() {
    let (tls, root) = tls_fixture(b"http/1.1");
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let url = format!("https://localhost:{}/v1", addr.port());
    let route = HttpProvider::new_openai_chat("test", &url, None, ["model".into()]).unwrap();
    trust_fixture(&route, root, addr);

    let server = tokio::spawn(async move {
        // Wait for both TCP dials before accepting either TLS handshake.
        // A single dial lane can never advance through this barrier.
        let (first, _) = listener.accept().await.unwrap();
        let (second, _) = listener.accept().await.unwrap();
        let mut connections = JoinSet::new();
        for socket in [first, second] {
            let tls = tls.clone();
            connections.spawn(async move {
                let socket = tls.accept(socket).await.unwrap();
                http1::Builder::new()
                    .serve_connection(
                        TokioIo::new(socket),
                        service_fn(|req: hyper::Request<hyper::body::Incoming>| async {
                            req.into_body().collect().await.unwrap();
                            Ok::<_, Infallible>(Response::new(Full::new(
                                hyper::body::Bytes::from_static(b"ok"),
                            )))
                        }),
                    )
                    .await
                    .unwrap();
            });
        }
        while let Some(result) = connections.join_next().await {
            result.unwrap();
        }
    });

    let body = Bytes::from_static(b"{}");
    let headers = BTreeMap::new();
    timeout(
        Duration::from_secs(5),
        try_join_all((0..2).map(|_| async {
            let (response, _slot) = route
                .core
                .send_request(&url, HttpBody::Bytes(&body), &headers, None, 1)
                .await?;
            assert_eq!(response.version(), reqwest::Version::HTTP_11);
            assert_eq!(response.text().await.unwrap(), "ok");
            Ok::<_, ProviderError>(())
        })),
    )
    .await
    .unwrap()
    .unwrap();
    server.abort();
    let _ = server.await;
}
