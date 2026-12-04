#![allow(clippy::unwrap_used)]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{OnceLock, Weak};
use std::time::Duration;

use crate::engine::{
    AgentCatalog, AgentSpec, CategoryRegistry, CreateSession, EventBus, RuntimeRegistry,
    SessionEngine,
};
use hya_bundle::{BundleCatalog, BundleSource, PreparedCatalog, SourceFile};
use hya_native_v3_wire::domain::{
    AgentName, EventSeq, ModelRef, OwnerRunId, ProjectId, SessionId, SessionKind,
};
use hya_native_v3_wire::{
    dispatch::host::*,
    ffi::*,
    rpc::{CallError, Encoded, Method, WireMessage},
    wire::{host as h, stream},
};
use hya_provider::ProviderRouter;
use hya_provider_test_support::{FakeProvider, FakeStep};
use hya_store::SessionStore;
use hya_tool::host_runtime::{
    HookPoint, HostError, NativeHook, NativeToolAfterInput, NativeToolAfterOutcome,
};
use hya_tool::{Action, Mode, PermissionPlane, PermissionRules, Rule};
use serde_json::json;

use super::*;
use crate::tool_loader::Attachment;

const ID: &str = "test/host-peer";
const ACTOR: &str = "test/requester";
const FENCE: &str = "hya.session.turn_fence";

fn prepared() -> &'static PreparedCatalog {
    static CATALOG: OnceLock<PreparedCatalog> = OnceLock::new();
    CATALOG.get_or_init(|| {
        let path = std::env::current_exe().unwrap().ancestors()
            .map(|path| path.join(format!("examples/{}test_v3_host_peer{}", std::env::consts::DLL_PREFIX, std::env::consts::DLL_SUFFIX)))
            .find(|path| path.is_file()).unwrap();
        let library = std::fs::read(path).unwrap();
        hya_bundle::prepare::prepare_package(BundleSource::new("test-host-peer", vec![
            SourceFile::new("bundle.yaml", br#"kind: Bundle
schema_version: 2
identity: { id: test/host-peer, version: 1.0.0, publisher: test }
runtime:
  kind: native
  abi_version: 3
  required_interfaces:
    - { interface_id: 1, min_revision: 1 }
    - { interface_id: 2, min_revision: 1 }
    - { interface_id: 3, min_revision: 1 }
    - { interface_id: 4, min_revision: 1 }
    - { interface_id: 5, min_revision: 1 }
    - { interface_id: 6, min_revision: 1 }
    - { interface_id: 7, min_revision: 1 }
  optional_interfaces:
    - { interface_id: 11, min_revision: 1 }
  library: native/libhost-peer.so
  capabilities: [apis, hooks, services]
resources:
  hooks: [{ id: permission.approve, path: approve.json }]
permission_modes:
  - { id: careful, title: Careful, description: Approves reads }
default_agent: build
agents:
  - path: agents/build.md
  - path: agents/worker.md
"#.as_slice()),
            SourceFile::new("native/libhost-peer.so", library),
            SourceFile::new("approve.json", "{}"),
            SourceFile::new("agents/build.md", b"---\nid: build\nrole: main\ncan_spawn: [worker]\n---\nUse the tools available.\n".as_slice()),
            SourceFile::new("agents/worker.md", b"---\nid: worker\nrole: subagent\n---\nHandle the delegated task.\n".as_slice()),
        ])).unwrap()
    })
}

struct Fixture {
    loaded: Arc<LoadedV3>,
    host: Arc<AppHostRuntime>,
    engine: Arc<SessionEngine>,
    _dir: tempfile::TempDir,
    root: SessionId,
    project: ProjectId,
}

impl Fixture {
    async fn new(scripts: Vec<Vec<FakeStep>>, hook: Option<Arc<StageHook>>) -> Self {
        Self::with_sidecars(scripts, hook, None).await
    }

    async fn with_sidecars(
        scripts: Vec<Vec<FakeStep>>,
        hook: Option<Arc<StageHook>>,
        sidecars: Option<Arc<SidecarCounts>>,
    ) -> Self {
        Self::build(scripts, hook, sidecars, false).await
    }

    async fn build(
        scripts: Vec<Vec<FakeStep>>,
        hook: Option<Arc<StageHook>>,
        sidecars: Option<Arc<SidecarCounts>>,
        install_hooks: bool,
    ) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let workdir = dir.path().to_str().unwrap().to_string();
        let config = dir.path().join("config.toml");
        std::fs::write(&config, "schema_version = 3\ndefault_model = 'fake'\n").unwrap();
        std::fs::write(dir.path().join("hello.txt"), "fixture").unwrap();
        let store = SessionStore::connect_memory().await.unwrap();
        let project = store
            .create_project("fixture", std::slice::from_ref(&workdir))
            .await
            .unwrap()
            .id;
        let router =
            Arc::new(ProviderRouter::new().with(Arc::new(FakeProvider::scripted_turns(scripts))));
        let agent = AgentSpec {
            name: AgentName::new("build"),
            model: ModelRef::new("fake"),
            workdir: dir.path().into(),
            system_prompt: String::new(),
            reasoning: None,
        };
        let host = Arc::new(AppHostRuntime::new(
            store.clone(),
            OwnerRunId::new(),
            config,
            router.clone(),
            agent,
            Arc::new(CategoryRegistry::default()),
        ));
        host.declare_native_v3_hook_points(&[format!("{ID}:probe")]);
        let catalog = BundleCatalog::from_verified_catalogs(&[prepared()]).unwrap();
        let runtime = Arc::new(RuntimeRegistry::new(
            crate::core::kernel::tools::standard_registry(),
            Arc::new(AgentCatalog::new(Arc::new(catalog)).unwrap()),
        ));
        let permission = PermissionPlane::new(PermissionRules::new(vec![Rule::new(
            Action::Read,
            "*",
            Mode::Allow,
        )]))
        .0;
        let mut engine =
            SessionEngine::new(store, router, runtime, permission, EventBus::default())
                .with_fenced_sidecars(host.fenced_sidecars.clone());
        if let Some(sidecars) = sidecars {
            engine = engine.with_sidecar_environment(Arc::new(CounterEnvironment(sidecars)));
        }
        let hook = hook.unwrap_or_default();
        let bundle = &prepared().bundles()[0];
        let (loaded, _, _) = super::load(bundle, &host).unwrap();
        engine = if install_hooks {
            engine.with_hook_chain(crate::engine::HookChain::new(
                super::hooks::entries(bundle, &loaded, &host, false).unwrap(),
            ))
        } else {
            engine.with_hooks(hook.clone())
        };
        let engine = Arc::new(engine);
        host.attach_engine(&engine);
        let (apis, provider) = super::apis(bundle, &loaded).unwrap().unwrap();
        engine
            .runtime_registry()
            .refresh(|candidate| {
                candidate.upsert_sources(vec![
                    crate::engine::RuntimeSource::new(
                        crate::engine::RuntimeSourceId::bundle(ID),
                        [0; 32],
                        Arc::new(()),
                        Vec::new(),
                    )
                    .with_apis(apis, provider),
                ])
            })
            .unwrap();
        let root = engine
            .create(CreateSession {
                parent: None,
                agent: "build".into(),
                model: "fake".into(),
                workdir,
                project: Some(project),
                kind: SessionKind::Project,
            })
            .await
            .unwrap();
        hook.peer
            .set((Arc::downgrade(&engine), loaded.client()))
            .ok()
            .unwrap();
        Self {
            host,
            engine,
            loaded,
            _dir: dir,
            root,
            project,
        }
    }

    fn session(&self) -> String {
        self.root.to_string()
    }

    fn foreign_peer(&self) -> LoadedV3 {
        // This fixture binary uses one manifest identity. The trusted test host
        // binds this separate loader generation to another caller identity.
        crate::tool_loader::load_bundle_v3_with_host(
            &prepared().bundles()[0],
            crate::tool_loader::runtime_host_rpc(ACTOR, self.host.clone(), Some(self.host.clone())),
        )
        .unwrap()
    }

    async fn rpc<I: WireMessage, O: WireMessage>(
        &self,
        method: Method<I, O>,
        input: I,
    ) -> Packet<O, Attachment> {
        unary(
            &self.loaded.client(),
            method,
            Packet::new(input),
            ENCODING_PROTOBUF,
        )
        .await
        .unwrap()
    }
}

fn options(interface_id: u32, method_id: u32, encoding: u32) -> CallOptions {
    CallOptions {
        interface_id,
        method_id,
        encoding,
        deadline_mono_ns: 0,
        budget_ns: 0,
        context_token: 0,
    }
}

async fn unary<I: WireMessage, O: WireMessage>(
    peer: &V3Client,
    method: Method<I, O>,
    input: Packet<I, Attachment>,
    encoding: u32,
) -> Result<Packet<O, Attachment>, CallError> {
    relay(
        peer,
        701,
        (method.id.interface << 16) | method.id.method,
        input,
        encoding,
    )
    .await
}

async fn relay<I: WireMessage, O: WireMessage>(
    peer: &V3Client,
    interface: u32,
    method: u32,
    input: Packet<I, Attachment>,
    encoding: u32,
) -> Result<Packet<O, Attachment>, CallError> {
    let running = peer.invoke(
        options(interface, method, encoding),
        input.encode(encoding)?,
        None,
    )?;
    let reply: Result<Encoded<Attachment>, CallError> =
        tokio::time::timeout(Duration::from_secs(15), running.wait())
            .await
            .unwrap()
            .into();
    let reply = reply?;
    assert!(reply.message.len() <= crate::tool_loader::HOST_MESSAGE_BYTES);
    reply.decode(encoding)
}

fn json_body<M>(
    message: M,
    make_ref: impl FnOnce(&mut M, w::AttachmentRef),
    value: Value,
) -> Packet<M, Attachment> {
    let mut packet = Packet::new(message);
    let body = packet
        .attach(Attachment::Bytes {
            media: MEDIA_JSON,
            data: serde_json::to_vec(&value).unwrap(),
        })
        .unwrap();
    make_ref(&mut packet.message, body);
    packet
}

fn bytes(attachment: &Attachment) -> &[u8] {
    match attachment {
        Attachment::Bytes { data, .. } => data,
        Attachment::Slab(slab) => slab.bytes(),
    }
}

#[tokio::test]
async fn session_store_ranges_masks_observation_and_project_changes() {
    let f = Fixture::new(Vec::new(), None).await;
    let session = f.session();
    let key = w::SessionRef {
        session: session.clone(),
    };
    assert!(
        f.rpc(session_store::SESSION_EXISTS, key.clone())
            .await
            .message
            .exists
    );
    assert!(
        f.rpc(session_store::RUNTIME_OWNER_ID, w::Empty {})
            .await
            .message
            .owner_run_id
            .is_some()
    );
    let client = f.loaded.client();
    let events = vec![
        w::event::Payload::SessionTitled(w::SessionTitled {
            title: "renamed".into(),
        }),
        w::event::Payload::UsageRecorded(w::UsageRecorded {
            model: Some(w::ModelRef {
                model: "fake".into(),
                ..Default::default()
            }),
            purpose: w::UsagePurpose::Title as i32,
            tokens: Some(w::TokenUsage {
                input: 7,
                ..Default::default()
            }),
            ..Default::default()
        }),
    ];
    let appended = f
        .rpc(
            session_store::APPEND_EVENTS,
            h::AppendEventsRequest {
                session: session.clone(),
                events: events
                    .into_iter()
                    .map(|payload| w::Event {
                        payload: Some(payload),
                    })
                    .collect(),
                fence: None,
            },
        )
        .await;
    assert_eq!(appended.message.envelopes.len(), 2);
    assert_eq!(
        f.rpc(session_store::SESSION_METADATA, key)
            .await
            .message
            .metadata
            .unwrap()
            .title
            .as_deref(),
        Some("renamed")
    );
    let extension = unary(
        &client,
        session_store::APPEND_EXTENSION_EVENT,
        json_body(
            h::AppendExtensionEventRequest {
                session: session.clone(),
                bundle: ID.into(),
                kind: "probe".into(),
                ..Default::default()
            },
            |req, reference| req.payload = Some(reference),
            json!({"visible":7}),
        ),
        ENCODING_PROTOJSON,
    )
    .await
    .unwrap();
    let seq = extension.message.envelope.unwrap().seq;
    let missing_extension = f
        .rpc(
            session_store::READ_EXTENSION_STATE,
            h::ReadExtensionStateRequest {
                session: session.clone(),
                bundle: "test/absent".into(),
                ..Default::default()
            },
        )
        .await;
    assert!(missing_extension.message.value.is_none());
    assert_eq!(missing_extension.message.revision, seq);
    let found = f
        .rpc(
            session_store::FIND_SESSIONS_WITH_EXTENSION,
            h::FindSessionsWithExtensionRequest {
                bundle: ID.into(),
                kind: "probe".into(),
                page: None,
            },
        )
        .await;
    assert_eq!(found.message.sessions, std::slice::from_ref(&session));
    let roots = f
        .rpc(session_store::ALLOWED_WORKSPACE_ROOTS, w::Empty {})
        .await;
    assert!(
        roots
            .message
            .roots
            .iter()
            .any(|root| root == f._dir.path().to_str().unwrap().as_bytes())
    );
    let file = f
        ._dir
        .path()
        .join("created.txt")
        .to_string_lossy()
        .into_owned();
    f.engine
        .store()
        .append_event(
            f.root,
            &Event::FilesChanged {
                session: f.root,
                message: hya_native_v3_wire::domain::MessageId::new(),
                call: None,
                files: vec![hya_native_v3_wire::domain::revert::FileChange {
                    path: file.clone(),
                    before: hya_native_v3_wire::domain::revert::FileState::Absent,
                    observed: false,
                }],
            },
        )
        .await
        .unwrap();
    let query = h::ProjectChangesRequest {
        project: f.project.to_string(),
        since_millis: 0,
        limit: 1,
        ..Default::default()
    };
    let change = f.rpc(session_store::PROJECT_CHANGES, query.clone()).await;
    assert_eq!(change.message.sessions[0].session, session);
    assert_eq!(change.message.files[0].path, file.as_bytes());
    assert!(change.message.files[0].created);
    let excluded = f
        .rpc(
            session_store::PROJECT_CHANGES,
            h::ProjectChangesRequest {
                exclude_session: Some(session.clone()),
                ..query
            },
        )
        .await;
    assert!(excluded.message.files.is_empty());
    assert!(excluded.message.sessions.is_empty());
    let range = |after| h::ReadEventsRequest {
        session: session.clone(),
        range: Some(w::SequenceRange {
            after,
            through: Some(seq),
            limit: 1,
        }),
    };
    let mut after = None;
    loop {
        let page = f
            .rpc(session_store::READ_EVENTS, range(after))
            .await
            .message;
        assert_eq!(page.envelopes.len(), 1);
        assert!(page.envelopes[0].seq > after.unwrap_or(0));
        after = page.next_after;
        if after.is_none() {
            assert_eq!(page.envelopes[0].seq, seq);
            break;
        }
    }
    let big = "é".repeat(70_000);
    let message = f
        .engine
        .admit_user_prompt(f.root, big.clone())
        .await
        .unwrap();
    f.engine
        .admit_user_prompt(f.root, "small".into())
        .await
        .unwrap();
    let read = |cursor: Vec<u8>| h::ReadProjectionRequest {
        session: session.clone(),
        page: Some(w::Page { cursor, limit: 1 }),
        field_mask: Some(w::FieldMask {
            paths: vec!["messages".into(), "extensions".into()],
        }),
        ..Default::default()
    };
    let page = unary(
        &client,
        session_store::READ_PROJECTION,
        Packet::new(read(Vec::new())),
        ENCODING_PROTOJSON,
    )
    .await
    .unwrap();
    let projection = page.message.projection.as_ref().unwrap();
    assert!(projection.session.is_none());
    assert_eq!(projection.extensions[0].bundle, ID);
    let row = projection.messages[0].message.as_ref().unwrap();
    assert_eq!(row.message_id, message.to_string());
    let Some(w::message_part::Content::TextBody(body)) = &row.parts[0].content else {
        panic!("expected attachment");
    };
    assert_eq!(bytes(page.attachment(body).unwrap()), big.as_bytes());
    let next = projection.next_cursor.clone();
    let page2 = f
        .rpc(session_store::READ_PROJECTION, read(next.clone()))
        .await
        .message
        .projection
        .unwrap();
    assert!(page2.next_cursor.is_empty());
    assert_eq!(page2.messages.len(), 1);
    f.engine
        .admit_user_prompt(f.root, "changed".into())
        .await
        .unwrap();
    assert_eq!(
        unary(
            &client,
            session_store::READ_PROJECTION,
            Packet::new(read(next)),
            ENCODING_PROTOBUF
        )
        .await
        .unwrap_err()
        .code,
        STATUS_INVALID_ARGUMENT
    );
    assert_eq!(
        unary(
            &client,
            session_store::SESSION_EXISTS,
            Packet::new(w::SessionRef {
                session: "x".repeat(crate::tool_loader::HOST_MESSAGE_BYTES)
            }),
            ENCODING_PROTOBUF
        )
        .await
        .unwrap_err()
        .code,
        STATUS_RESOURCE_EXHAUSTED
    );
    f.loaded.shutdown().await;
}

#[tokio::test]
async fn storage_cas_transient_stream_and_fence_holder() {
    let f = Fixture::new(Vec::new(), None).await;
    let client = f.loaded.client();
    let foreign = f.foreign_peer();
    let key = h::TransientStateKey {
        bundle: ID.into(),
        session: f.session(),
        key: "value".into(),
    };
    unary(
        &client,
        bundle_storage::SET_TRANSIENT_STATE,
        json_body(
            h::SetTransientStateRequest {
                key: Some(key.clone()),
                value: None,
            },
            |msg, r| msg.value = Some(r),
            json!("present"),
        ),
        ENCODING_PROTOBUF,
    )
    .await
    .unwrap();
    let result = f
        .rpc(bundle_storage::GET_TRANSIENT_STATE, key.clone())
        .await;
    assert_eq!(
        bytes(
            result
                .attachment(result.message.value.as_ref().unwrap())
                .unwrap()
        ),
        b"\"present\""
    );
    let state: Packet<stream::TransientState, _> =
        relay(&client, 702, 1, Packet::new(key.clone()), ENCODING_PROTOBUF)
            .await
            .unwrap();
    assert_eq!(state.message.key, "value");
    assert_eq!(
        unary(
            &foreign.client(),
            bundle_storage::SET_TRANSIENT_STATE,
            Packet::new(h::SetTransientStateRequest {
                key: Some(key),
                value: None
            }),
            ENCODING_PROTOBUF
        )
        .await
        .unwrap_err()
        .code,
        STATUS_PERMISSION_DENIED
    );

    let key = h::StateKey {
        bundle: ID.into(),
        scope: "session".into(),
        key: f.session(),
    };
    let put = |expected_version| {
        json_body(
            h::PutStateRequest {
                key: Some(key.clone()),
                expected_version,
                value: None,
            },
            |msg, r| msg.value = Some(r),
            json!({"value":true}),
        )
    };
    let first = unary(
        &client,
        bundle_storage::PUT_STATE,
        put(None),
        ENCODING_PROTOBUF,
    )
    .await
    .unwrap()
    .message
    .entry
    .unwrap();
    assert_eq!(
        f.rpc(bundle_storage::GET_STATE, key.clone())
            .await
            .message
            .entry
            .unwrap()
            .version,
        first.version
    );
    assert_eq!(
        unary(
            &client,
            bundle_storage::PUT_STATE,
            put(Some(first.version + 10)),
            ENCODING_PROTOBUF
        )
        .await
        .unwrap_err()
        .code,
        STATUS_ABORTED
    );
    assert_eq!(
        unary(
            &foreign.client(),
            bundle_storage::PUT_STATE,
            put(None),
            ENCODING_PROTOBUF
        )
        .await
        .unwrap_err()
        .code,
        STATUS_PERMISSION_DENIED
    );

    let owner = OwnerRunId::new().as_uuid().to_string();
    let claim = |holder| {
        json_body(
            h::ClaimRequest {
                bundle: FENCE.into(),
                resource_key: f.session(),
                owner_id: owner.clone(),
                ttl_millis: 60_000,
                metadata: None,
            },
            |msg, r| msg.metadata = Some(r),
            json!({"holder":holder}),
        )
    };
    assert_eq!(
        unary(
            &client,
            bundle_storage::ACQUIRE_CLAIM,
            claim(ACTOR),
            ENCODING_PROTOBUF
        )
        .await
        .unwrap_err()
        .code,
        STATUS_PERMISSION_DENIED
    );
    let lease = unary(
        &client,
        bundle_storage::ACQUIRE_CLAIM,
        claim(ID),
        ENCODING_PROTOBUF,
    )
    .await
    .unwrap();
    let renew = |label| {
        json_body(
            h::RenewClaimRequest {
                lease: Some(lease.message.clone()),
                ttl_millis: 60_000,
            },
            |msg, r| msg.lease.as_mut().unwrap().metadata = Some(r),
            json!({"holder":label}),
        )
    };
    assert_eq!(
        unary(
            &client,
            bundle_storage::RENEW_CLAIM,
            renew(ID),
            ENCODING_PROTOBUF
        )
        .await
        .unwrap()
        .message
        .epoch,
        lease.message.epoch
    );
    assert_eq!(
        unary(
            &foreign.client(),
            bundle_storage::RENEW_CLAIM,
            renew(ACTOR),
            ENCODING_PROTOBUF
        )
        .await
        .unwrap_err()
        .code,
        STATUS_PERMISSION_DENIED
    );
    let read = h::ReadClaimRequest {
        bundle: FENCE.into(),
        resource_key: f.session(),
    };
    assert!(
        f.rpc(bundle_storage::READ_CLAIM, read.clone())
            .await
            .message
            .lease
            .is_some()
    );
    assert_eq!(
        f.rpc(
            bundle_storage::LIST_CLAIMS,
            h::ListClaimsRequest {
                bundle: FENCE.into(),
                page: None
            }
        )
        .await
        .message
        .leases
        .len(),
        1
    );
    f.rpc(
        turn_runner::STOP_FENCED_SIDECAR,
        w::SessionFence {
            session: f.session(),
            holder_bundle: ID.into(),
            owner_run_id: owner,
            epoch: lease.message.epoch,
            ..Default::default()
        },
    )
    .await;
    let forged = json_body(
        lease.message.clone(),
        |msg, r| msg.metadata = Some(r),
        json!({"holder": ACTOR}),
    );
    assert_eq!(
        unary(
            &foreign.client(),
            bundle_storage::RELEASE_CLAIM,
            forged,
            ENCODING_PROTOBUF
        )
        .await
        .unwrap_err()
        .code,
        STATUS_PERMISSION_DENIED
    );
    unary(
        &client,
        bundle_storage::RELEASE_CLAIM,
        lease,
        ENCODING_PROTOBUF,
    )
    .await
    .unwrap();
    assert!(
        f.rpc(bundle_storage::READ_CLAIM, read)
            .await
            .message
            .lease
            .is_none()
    );
    foreign.shutdown().await;
    f.loaded.shutdown().await;
}

#[tokio::test]
async fn prepared_events_are_explicit_target_bound_and_single_use() {
    let f = Fixture::new(Vec::new(), None).await;
    let foreign = f.foreign_peer();
    let peer = foreign.client();
    let offer = unary(
        &peer,
        extension_registry::INVOKE_BUNDLE_API,
        Packet::new(w::BundleApiCall {
            bundle: ID.into(),
            method: w::HttpMethod::Post as i32,
            session: Some(f.session()),
            path: "/offer".into(),
            ..Default::default()
        }),
        ENCODING_PROTOBUF,
    )
    .await
    .unwrap();
    assert_eq!(offer.message.result.as_ref().unwrap().status, 200);
    assert_eq!(offer.message.prepared_events.len(), 1);
    let event = &offer.message.prepared_events[0];
    let append = |session, capability| {
        let mut event = event.event.clone().unwrap();
        let Some(w::event::Payload::Extension(extension)) = &mut event.payload else {
            panic!("expected extension");
        };
        let payload = bytes(
            offer
                .attachment(extension.payload.as_ref().unwrap())
                .unwrap(),
        )
        .to_vec();
        extension.payload = Some(w::AttachmentRef { index: 0 });
        Packet {
            message: h::AppendBatchRequest {
                events: vec![h::EventWrite {
                    session,
                    event: Some(event),
                    capability,
                }],
                ..Default::default()
            },
            attachments: vec![Attachment::Bytes {
                media: MEDIA_JSON,
                data: payload,
            }],
        }
    };
    assert_eq!(
        unary(
            &peer,
            session_store::APPEND_EXTENSION_EVENT,
            Packet::new(h::AppendExtensionEventRequest {
                session: f.session(),
                bundle: ID.into(),
                kind: "denied".into(),
                ..Default::default()
            }),
            ENCODING_PROTOBUF
        )
        .await
        .unwrap_err()
        .code,
        STATUS_PERMISSION_DENIED
    );
    let mut tampered = append(f.session(), event.capability);
    tampered.attachments[0] = Attachment::Bytes {
        media: MEDIA_JSON,
        data: b"null".to_vec(),
    };
    assert_eq!(
        unary(
            &peer,
            session_store::APPEND_BATCH,
            tampered,
            ENCODING_PROTOBUF
        )
        .await
        .unwrap_err()
        .code,
        STATUS_PERMISSION_DENIED
    );
    let copied = f.foreign_peer();
    assert_eq!(
        unary(
            &copied.client(),
            session_store::APPEND_BATCH,
            append(f.session(), event.capability),
            ENCODING_PROTOBUF
        )
        .await
        .unwrap_err()
        .code,
        STATUS_PERMISSION_DENIED
    );
    assert_eq!(
        unary(
            &peer,
            session_store::APPEND_BATCH,
            append(f.session(), None),
            ENCODING_PROTOBUF
        )
        .await
        .unwrap_err()
        .code,
        STATUS_PERMISSION_DENIED
    );
    assert_eq!(
        unary(
            &peer,
            session_store::APPEND_BATCH,
            append(SessionId::new().to_string(), event.capability),
            ENCODING_PROTOBUF
        )
        .await
        .unwrap_err()
        .code,
        STATUS_PERMISSION_DENIED
    );
    let successful = unary(
        &peer,
        session_store::APPEND_BATCH,
        append(f.session(), event.capability),
        ENCODING_PROTOBUF,
    )
    .await
    .unwrap()
    .message;
    assert_eq!(successful.envelopes.len(), 1);
    assert_eq!(
        unary(
            &peer,
            session_store::APPEND_BATCH,
            append(f.session(), event.capability),
            ENCODING_PROTOBUF
        )
        .await
        .unwrap_err()
        .code,
        STATUS_PERMISSION_DENIED
    );
    assert!(
        matches!(f.engine.replay(f.root).await.unwrap().last().unwrap().event, Event::Extension { ref bundle, ref kind, .. } if bundle == ID && kind == "offered")
    );
    copied.shutdown().await;
    foreign.shutdown().await;
    f.loaded.shutdown().await;
}

#[tokio::test]
async fn turn_and_model_clients_use_credit_and_admission_under_the_lease() {
    let f = Fixture::new(
        vec![
            vec![
                FakeStep::Text("fixture".into()),
                FakeStep::Finish(hya_native_v3_wire::domain::FinishReason::Stop)
            ];
            4
        ],
        None,
    )
    .await;
    let client = f.loaded.client();
    let result = f.rpc(model_caller::COMPLETE, h::ModelCall::default()).await;
    assert_eq!(result.message.text, "fixture");
    let _: Packet<w::Empty, _> = relay(
        &client,
        702,
        3,
        Packet::new(h::ModelCall::default()),
        ENCODING_PROTOBUF,
    )
    .await
    .unwrap();
    let default_model = Some(w::ModelRef {
        model: "fake".into(),
        ..Default::default()
    });
    assert!(
        f.rpc(
            model_caller::COMPACT_WINDOW,
            h::CompactWindowRequest {
                model: default_model.clone(),
                messages: Vec::new()
            }
        )
        .await
        .message
        .marker
        .is_none()
    );
    let route = f
        .rpc(
            model_caller::RESOLVE_MODEL_ROUTE,
            h::ResolveModelRouteRequest {
                candidates: vec![h::ModelRouteEntry {
                    model: default_model,
                    reasoning: None,
                }],
            },
        )
        .await;
    assert_eq!(
        route.message.candidates[0].model.as_ref().unwrap().model,
        "fake"
    );
    assert!(
        f.rpc(
            model_caller::MODEL_CATALOG,
            h::ModelCatalogRequest::default()
        )
        .await
        .message
        .default_model
        .is_some()
    );
    assert!(
        !f.rpc(
            turn_runner::CANCEL_TURN,
            h::CancelTurnRequest {
                session: f.session(),
                reason: None
            }
        )
        .await
        .message
        .signalled
    );
    let status = f
        .rpc(
            turn_runner::TURN_STATUS,
            w::SessionRef {
                session: f.session(),
            },
        )
        .await;
    assert_eq!(status.message.state, h::TurnState::Idle as i32);
    assert_eq!(
        f.rpc(
            turn_runner::USER_TEXT,
            h::UserTextRequest {
                session: f.session(),
                text: "go".into()
            }
        )
        .await
        .message
        .text,
        "go"
    );
    assert!(
        f.rpc(turn_runner::DRAIN_CAUSE, w::Empty {})
            .await
            .message
            .cause
            .is_none()
    );
    let request = h::TurnStartInput {
        session: f.session(),
        prompt: Some("go".into()),
        ..Default::default()
    };
    let declined = f
        .rpc(
            turn_runner::RUN_TURN_WITH_ADMISSION,
            h::RunTurnWithAdmissionRequest {
                turn: Some(h::TurnStartInput {
                    prompt: None,
                    ..request.clone()
                }),
                admission_handle: 41,
            },
        )
        .await;
    assert_eq!(declined.message.finish_reason, 0);
    assert_eq!(
        f.rpc(turn_runner::RUN_TURN, request)
            .await
            .message
            .output_text,
        "fixture"
    );
    let spawned = f
        .rpc(
            turn_runner::SPAWN_SESSION_AND_RUN,
            h::SpawnSessionAndRunRequest {
                parent: Some(f.session()),
                agent: "worker".into(),
                prompt: "go".into(),
                ..Default::default()
            },
        )
        .await;
    assert_eq!(spawned.message.output_text, "fixture");
    assert_ne!(spawned.message.session, f.session());
    f.loaded.shutdown().await;
}

#[tokio::test]
async fn catalogs_hooks_and_event_observation_round_trip() {
    let inspection = crate::tool_loader::load_bundle_v3(&prepared().bundles()[0]).unwrap();
    inspection.shutdown().await;
    let f = Fixture::new(Vec::new(), None).await;
    assert!(
        f.rpc(
            extension_registry::HAS_BUNDLE,
            h::HasBundleRequest { bundle: ID.into() }
        )
        .await
        .message
        .present
    );
    assert!(
        f.rpc(
            extension_registry::HAS_HOOK,
            h::HasHookRequest {
                session: Some(f.session()),
                point: format!("{ID}:probe")
            }
        )
        .await
        .message
        .present
    );
    let hook = f
        .rpc(
            extension_registry::INVOKE_HOOK,
            h::InvokeHookRequest {
                session: Some(f.session()),
                point: format!("{ID}:probe"),
                input: None,
            },
        )
        .await;
    assert_eq!(
        bytes(
            hook.attachment(hook.message.output.as_ref().unwrap())
                .unwrap()
        ),
        br#"{"hook":true}"#
    );
    assert_eq!(
        f.rpc(
            catalog_reader::GET_AGENT,
            h::GetAgentRequest {
                session: Some(f.session()),
                name: "build".into(),
                ..Default::default()
            }
        )
        .await
        .message
        .agent
        .unwrap()
        .name,
        "build"
    );
    assert_eq!(
        f.rpc(
            catalog_reader::GET_BUNDLE,
            h::GetBundleRequest {
                id: ID.into(),
                field_mask: None
            }
        )
        .await
        .message
        .bundle
        .unwrap()
        .id,
        ID
    );
    f.rpc(
        catalog_reader::BUNDLE_CONFIG,
        h::BundleConfigRequest {
            bundle: ID.into(),
            field_mask: None,
        },
    )
    .await;
    let config = f
        .rpc(
            catalog_reader::GLOBAL_CONFIG,
            h::GlobalConfigRequest {
                field_mask: Some(w::FieldMask {
                    paths: vec!["default_model".into()],
                }),
            },
        )
        .await;
    assert_eq!(
        serde_json::from_slice::<Value>(bytes(
            config
                .attachment(config.message.config.as_ref().unwrap())
                .unwrap()
        ))
        .unwrap(),
        json!({"default_model":"fake"})
    );
    assert!(
        !f.rpc(
            catalog_reader::RESOLVE_SCOPE_CATALOG,
            h::ResolveScopeCatalogRequest {
                session: Some(f.session()),
                ..Default::default()
            }
        )
        .await
        .message
        .bundles
        .is_empty()
    );
    assert!(
        f.rpc(
            catalog_reader::AGENT_CALL_OPTIONS,
            h::AgentCallOptionsRequest {
                session: f.session(),
                agent: "build".into()
            }
        )
        .await
        .message
        .system
        .is_some()
    );
    f.rpc(
        catalog_reader::AUTHORIZE_AGENT_RUN,
        h::AuthorizeAgentRunRequest {
            session: f.session(),
            caller: "build".into(),
            agent: "worker".into(),
        },
    )
    .await;
    f.rpc(
        catalog_reader::AUTHORIZE_PERMISSION,
        h::AuthorizePermissionRequest {
            action: Some(w::PermissionAction {
                name: "read".into(),
            }),
            resource: Some(w::PermissionResource {
                kind: "any".into(),
                ..Default::default()
            }),
            read_only: true,
            tool: None,
        },
    )
    .await;
    let client = f.loaded.client();
    unary(
        &client,
        event_bus::PUBLISH_EXTENSION,
        json_body(
            h::PublishExtensionRequest {
                session: f.session(),
                bundle: ID.into(),
                kind: "observe".into(),
                payload: None,
            },
            |req, r| req.payload = Some(r),
            json!("event"),
        ),
        ENCODING_PROTOBUF,
    )
    .await
    .unwrap();
    let frame: Packet<stream::ObserverEvent, _> = relay(
        &client,
        702,
        2,
        Packet::new(h::SubscribeRequest {
            after_seq: Some(0),
            delivery_class: w::DeliveryClass::LosslessOrdered as i32,
            filter: Some(stream::EventFilter {
                sessions: vec![f.session()],
                owner_bundles: vec![ID.into()],
                event_kinds: vec!["extension".into()],
            }),
            ..Default::default()
        }),
        ENCODING_PROTOBUF,
    )
    .await
    .unwrap();
    assert!(
        matches!(frame.message.envelope.unwrap().event.unwrap().payload, Some(w::event::Payload::Extension(event)) if event.kind == "observe")
    );
    f.loaded.shutdown().await;
}

struct StageHook {
    peer: OnceLock<(Weak<SessionEngine>, V3Client)>,
    points: [String; 1],
    stage: bool,
}

impl Default for StageHook {
    fn default() -> Self {
        Self {
            peer: OnceLock::new(),
            points: [format!("{ID}:probe")],
            stage: false,
        }
    }
}

#[async_trait::async_trait]
impl NativeHook for StageHook {
    fn id(&self) -> &str {
        "native-v3-stage-test"
    }
    fn hook_points(&self) -> &[HookPoint] {
        if self.stage {
            &[HookPoint::ToolExecuteAfter]
        } else {
            &[]
        }
    }
    fn declared_points(&self) -> &[String] {
        &self.points
    }
    async fn invoke_declared(&self, _: &str, _: Value) -> Result<Option<Value>, HostError> {
        Ok(Some(json!({"hook":true})))
    }

    async fn tool_execute_after(
        &self,
        input: NativeToolAfterInput,
    ) -> Result<NativeToolAfterOutcome, HostError> {
        let (engine, peer) = self.peer.get().unwrap();
        let stage = engine
            .upgrade()
            .unwrap()
            .capture_event_stager(input.session)
            .unwrap();
        let packet = Packet::new(h::StageExtensionEventRequest {
            target_session: input.session.to_string(),
            bundle: ID.into(),
            kind: "stage".into(),
            receipt_id: Some(42),
            ..Default::default()
        })
        .encode(ENCODING_PROTOBUF)
        .unwrap();
        let call = peer
            .invoke_for_staged_session(
                input.session,
                options(702, 4, ENCODING_PROTOBUF),
                packet,
                Arc::new(stage),
            )
            .unwrap();
        let reply = call.wait().await;
        assert_eq!(reply.code, STATUS_OK, "{reply:?}");
        Ok(NativeToolAfterOutcome::Continue {
            result: input.result,
        })
    }
}

#[tokio::test]
async fn extension_staging_commits_through_the_active_tool_result() {
    let stage = Arc::new(StageHook {
        stage: true,
        ..StageHook::default()
    });
    let f = Fixture::new(
        vec![vec![
            FakeStep::ToolCall {
                name: "read".into(),
                input: json!({"path":"hello.txt"}),
            },
            FakeStep::Finish(hya_native_v3_wire::domain::FinishReason::ToolCalls),
        ]],
        Some(stage),
    )
    .await;
    let client = f.loaded.client();
    let staged = h::StageExtensionEventRequest {
        target_session: f.session(),
        bundle: ID.into(),
        kind: "denied".into(),
        ..Default::default()
    };
    assert_eq!(
        unary(
            &client,
            session_store::STAGE_EXTENSION_EVENT,
            Packet::new(staged),
            ENCODING_PROTOBUF
        )
        .await
        .unwrap_err()
        .code,
        STATUS_PERMISSION_DENIED
    );
    f.rpc(
        turn_runner::RUN_TURN,
        h::TurnStartInput {
            session: f.session(),
            prompt: Some("read hello.txt".into()),
            ..Default::default()
        },
    )
    .await;
    let entries = f.engine.replay(f.root).await.unwrap();
    let index = entries
        .iter()
        .position(
            |entry| matches!(entry.event, Event::Extension { ref kind, .. } if kind == "stage"),
        )
        .unwrap();
    let result = entries[..index]
        .iter()
        .rposition(|entry| matches!(entry.event, Event::ToolResult { .. }))
        .unwrap();
    assert!(
        entries[result + 1..index]
            .iter()
            .all(|entry| matches!(entry.event, Event::FilesObserved { .. }))
    );
    assert_eq!(
        entries[index].seq,
        EventSeq(entries[result].seq.0 + (index - result) as u64)
    );
    let transcript = f
        .rpc(
            session_store::READ_PROJECTION,
            h::ReadProjectionRequest {
                session: f.session(),
                field_mask: Some(w::FieldMask {
                    paths: vec!["messages.tools".into()],
                }),
                ..Default::default()
            },
        )
        .await
        .message
        .projection
        .unwrap();
    assert!(transcript.messages.iter().flat_map(|row| &row.message.as_ref().unwrap().parts).any(|part|
        matches!(&part.content, Some(w::message_part::Content::Tool(tool))
            if tool.name == "read" && tool.state.as_ref().is_some_and(|state| state.phase == w::ToolPartPhase::Completed as i32 && state.output.is_none()))));
    let _: Packet<w::Empty, _> =
        relay(&client, 702, 5, Packet::new(w::Empty {}), ENCODING_PROTOBUF)
            .await
            .unwrap();
    f.loaded.shutdown().await;
}

use crate::engine::sidecar::{
    BoundSidecarFactory, SidecarEnvironment, SidecarHandle, SidecarLifecycle, SidecarStart,
};

#[derive(Default)]
struct SidecarCounts {
    ready: AtomicUsize,
    stopped: AtomicUsize,
}
struct CounterEnvironment(Arc<SidecarCounts>);
struct CounterFactory(Arc<SidecarCounts>);
struct CounterHandle(Arc<SidecarCounts>);

impl SidecarEnvironment for CounterEnvironment {
    fn factory_for(
        &self,
        _: &crate::engine::TurnBinding,
        _: &str,
    ) -> Result<Option<Arc<dyn BoundSidecarFactory>>, CoreError> {
        Ok(Some(Arc::new(CounterFactory(self.0.clone()))))
    }
}

#[async_trait::async_trait]
impl BoundSidecarFactory for CounterFactory {
    async fn start(&self, start: SidecarStart) -> Result<Box<dyn SidecarHandle>, CoreError> {
        assert_eq!(start.lifecycle, SidecarLifecycle::Persistent);
        Ok(Box::new(CounterHandle(self.0.clone())))
    }
}

#[async_trait::async_trait]
impl SidecarHandle for CounterHandle {
    async fn ready(&mut self) -> Result<(), CoreError> {
        self.0.ready.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
    async fn shutdown(&mut self) -> Result<(), CoreError> {
        self.0.stopped.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

#[tokio::test]
async fn fence_release_and_session_close_stop_kept_sidecars() {
    let sidecars = Arc::new(SidecarCounts::default());
    let f = Fixture::with_sidecars(Vec::new(), None, Some(sidecars.clone())).await;
    let client = f.loaded.client();
    for i in 1..=2 {
        let child = f
            .engine
            .create(CreateSession {
                parent: Some(f.root),
                agent: "worker".into(),
                model: "fake".into(),
                workdir: f._dir.path().to_string_lossy().into_owned(),
                project: Some(f.project),
                kind: SessionKind::Project,
            })
            .await
            .unwrap();
        let owner = OwnerRunId::new().as_uuid().to_string();
        let lease = unary(
            &client,
            bundle_storage::ACQUIRE_CLAIM,
            json_body(
                h::ClaimRequest {
                    bundle: FENCE.into(),
                    resource_key: child.to_string(),
                    owner_id: owner.clone(),
                    ttl_millis: 60_000,
                    metadata: None,
                },
                |claim, r| claim.metadata = Some(r),
                json!({"holder":ID}),
            ),
            ENCODING_PROTOBUF,
        )
        .await
        .unwrap();
        let turn = h::TurnStartInput {
            session: child.to_string(),
            actor_claim: Some(w::SessionFence {
                session: child.to_string(),
                holder_bundle: ID.into(),
                epoch: lease.message.epoch,
                owner_run_id: owner,
                ..Default::default()
            }),
            ..Default::default()
        };
        let declined = f
            .rpc(
                turn_runner::RUN_TURN_WITH_ADMISSION,
                h::RunTurnWithAdmissionRequest {
                    turn: Some(turn),
                    admission_handle: 41,
                },
            )
            .await;
        assert_eq!(declined.message.finish_reason, 0);
        assert_eq!(sidecars.ready.load(Ordering::SeqCst), i);
        assert_eq!(sidecars.stopped.load(Ordering::SeqCst), i - 1);
        if i == 1 {
            unary(
                &client,
                bundle_storage::RELEASE_CLAIM,
                lease,
                ENCODING_PROTOBUF,
            )
            .await
            .unwrap();
        } else {
            assert!(f.engine.delete_session(child).await.unwrap());
        }
        assert_eq!(sidecars.stopped.load(Ordering::SeqCst), i);
    }
    f.loaded.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn c_v3_tool_context_preserves_fence_and_nested_staged_events() -> anyhow::Result<()> {
    use crate::engine::{ApiMethod, BundleApiCall};
    use hya_native_v3_wire::domain::{ActorClaim, ActorEpoch, SESSION_FENCE_CLAIMS};
    use hya_tool::host_runtime::{HostRuntime, NativeToolResult, TurnStart, TurnStartRequest};
    use hya_tool::{
        Decision, InteractionPlane, PostWriteOutcome, QuestionAnswer, Tool, ToolCtx, ToolError,
        ToolPermission,
    };
    use tokio_util::sync::CancellationToken;

    struct ClaimProbe(ActorClaim);
    #[async_trait::async_trait]
    impl Tool for ClaimProbe {
        fn name(&self) -> &str {
            "claim_probe"
        }
        fn schema(&self) -> hya_native_v3_wire::domain::ToolSchema {
            hya_native_v3_wire::domain::ToolSchema {
                name: self.name().into(),
                description: "Assert nested actor claim".into(),
                input_schema: json!({"type":"object"}),
                output_schema: None,
            }
        }
        async fn execute(&self, ctx: &ToolCtx, _: Value) -> Result<Value, ToolError> {
            assert_eq!(ctx.operation.actor_claim(), Some(self.0));
            assert_eq!(
                ctx.handles()
                    .resolve_uri(ctx.session, "fixture://data")
                    .await
                    .unwrap()
                    .body,
                "fixture URI"
            );
            assert_eq!(
                ctx.handles()
                    .write_uri(ctx.session, "fixture://data", "sample")
                    .await
                    .unwrap(),
                hya_tool::handle::WriteHandleOutcome::Handled(json!({"ok":true})),
            );
            Ok(json!("nested-before-hook"))
        }
    }

    struct After(OnceLock<Weak<SessionEngine>>);
    #[async_trait::async_trait]
    impl NativeHook for After {
        fn id(&self) -> &str {
            "after"
        }
        fn hook_points(&self) -> &[HookPoint] {
            &[HookPoint::ToolExecuteAfter]
        }
        async fn tool_execute_after(
            &self,
            input: NativeToolAfterInput,
        ) -> Result<NativeToolAfterOutcome, HostError> {
            if input.tool != "claim_probe" {
                return Ok(NativeToolAfterOutcome::Continue {
                    result: input.result,
                });
            }
            assert!(
                matches!(input.result, NativeToolResult::Ok { output, .. } if output == "nested-before-hook")
            );
            self.0
                .get()
                .unwrap()
                .upgrade()
                .unwrap()
                .stage_extension_event(
                    input.session,
                    input.session,
                    "acme/v3-demo",
                    "nested-stage",
                    json!({"verified": true}),
                    None,
                )?;
            Ok(NativeToolAfterOutcome::Continue {
                result: NativeToolResult::Ok {
                    output: json!("nested-after-hook"),
                    time_ms: 0,
                },
            })
        }
    }

    struct Normalize;
    #[async_trait::async_trait]
    impl hya_tool::PostWriteNormalizer for Normalize {
        async fn normalize(&self, _: &std::path::Path, path: &std::path::Path) -> PostWriteOutcome {
            assert_eq!(path.file_name().unwrap(), "owned.txt");
            tokio::fs::write(path, "normalized").await.unwrap();
            PostWriteOutcome {
                modified: true,
                warnings: vec![],
            }
        }
    }

    let prepared = super::conformance::prepare();
    let bundle = &prepared.bundles()[0];
    let dir = tempfile::tempdir()?;
    std::fs::write(dir.path().join("owned.txt"), "original")?;
    std::fs::write(dir.path().join("other.txt"), "other")?;
    let store = SessionStore::connect_memory().await?;
    let session = SessionId::new();
    let parent = SessionId::new();
    let owner = OwnerRunId::new();
    let fence = store
        .acquire_bundle_claim(
            SESSION_FENCE_CLAIMS,
            &session.to_string(),
            &owner.as_uuid().to_string(),
            None,
            None,
        )
        .await?;
    let claim = ActorClaim {
        actor_id: session,
        epoch: ActorEpoch::from_storage(fence.epoch),
        owner_run_id: owner,
    };
    let providers = Arc::new(
        ProviderRouter::new().with(Arc::new(FakeProvider::scripted_turns(vec![
            vec![
                FakeStep::ToolCall {
                    name: "v3_probe".into(),
                    input: json!({"path":"owned.txt"}),
                },
                FakeStep::Finish(hya_native_v3_wire::domain::FinishReason::ToolCalls),
            ],
            vec![FakeStep::Finish(
                hya_native_v3_wire::domain::FinishReason::Stop,
            )],
        ]))),
    );
    let agent = AgentSpec {
        name: "build".into(),
        model: "fake".into(),
        workdir: dir.path().into(),
        system_prompt: String::new(),
        reasoning: None,
    };
    let host = Arc::new(AppHostRuntime::new(
        store.clone(),
        owner,
        dir.path().join("config.toml"),
        providers.clone(),
        agent.clone(),
        Default::default(),
    ));
    let (loaded, registrations, _) = super::load(bundle, &host)?;
    let tools = crate::core::kernel::tools::standard_registry();
    crate::tool_loader::register_v3_tools(&tools, bundle, &loaded).map_err(anyhow::Error::msg)?;
    tools.register_with_permission(Arc::new(ClaimProbe(claim)), ToolPermission::ReadOnly)?;
    let catalog = BundleCatalog::from_verified_catalogs(&[&prepared])?;
    let runtime = Arc::new(RuntimeRegistry::new(
        tools,
        Arc::new(AgentCatalog::new(Arc::new(catalog))?),
    ));
    let (permission, mut asks) = PermissionPlane::new(PermissionRules::new(vec![
        Rule::new(Action::Tool, "*", Mode::Allow),
        Rule::new(Action::Edit, "*", Mode::Allow),
        Rule::new(Action::Read, "*", Mode::Allow),
        Rule::new(Action::custom("fixture-check"), "*", Mode::Ask),
    ]));
    let (interaction, mut questions) = InteractionPlane::new();
    let after = Arc::new(After(OnceLock::new()));
    let engine = Arc::new(
        SessionEngine::new(store, providers, runtime, permission, EventBus::default())
            .with_hooks(after.clone())
            .with_interaction(interaction),
    );
    after.0.set(Arc::downgrade(&engine)).ok().unwrap();
    host.attach_engine(&engine);
    let (apis, provider) = super::apis(bundle, &loaded)?.unwrap();
    let uri_handlers = registrations
        .uri_schema_handlers
        .into_iter()
        .map(|handler| {
            let description = handler.description().to_owned();
            (
                description,
                hya_tool::host_runtime::adapt_uri_schema_handler(handler, Some(host.clone())),
            )
        })
        .collect();
    engine.runtime_registry().refresh(|candidate| {
        candidate.upsert_sources(vec![
            crate::engine::RuntimeSource::new(
                crate::engine::RuntimeSourceId::bundle("acme/v3-demo"),
                [0; 32],
                Arc::new(()),
                Vec::new(),
            )
            .with_native_integrations(
                Vec::new(),
                Vec::new(),
                vec![Arc::new(Normalize)],
                uri_handlers,
            )
            .with_apis(apis, provider),
        ])
    })?;
    for (id, parent) in [(parent, None), (session, Some(parent))] {
        engine
            .store()
            .append_event(
                id,
                &Event::SessionCreated {
                    session: id,
                    parent,
                    agent: agent.name.clone(),
                    model: agent.model.clone(),
                    workdir: dir.path().to_string_lossy().into_owned(),
                    project: None,
                    kind: SessionKind::Project,
                },
            )
            .await?;
    }

    let run = host.turn_runner().run_turn(
        TurnStartRequest {
            session,
            prompt: Some("probe".into()),
            agent: None,
            model: None,
            system_override: None,
            metadata: None,
            actor_claim: Some(claim),
            guidance: Some("fixture guidance".into()),
            route: None,
            start: TurnStart::Always,
        },
        CancellationToken::new(),
    );
    let answer = async {
        let ask = asks.recv().await.unwrap();
        assert_eq!(ask.action, Action::custom("fixture-check"));
        assert_eq!(ask.session, Some(session));
        assert!(ask.message_id.is_some() && ask.call_id.is_some());
        ask.reply.send(Decision::AllowOnce).unwrap();
        let question = questions.recv().await.unwrap();
        assert_eq!(question.session, Some(session));
        assert_eq!(question.info.question, "Continue?");
        let context = engine
            .invoke_bundle_api(BundleApiCall {
                bundle: "acme/v3-demo".into(),
                method: ApiMethod::Post,
                path: "/context".into(),
                session: None,
                query: Default::default(),
                body: Value::Null,
            })
            .await
            .unwrap();
        assert_eq!(
            context.status, 204,
            "ReadContext must complete while Ask is parked"
        );
        question
            .reply
            .send_many(vec![QuestionAnswer::FreeText("approved".into())])
            .unwrap();
    };
    let (outcome, ()) =
        tokio::time::timeout(Duration::from_secs(15), async { tokio::join!(run, answer) }).await?;
    outcome?;
    let events = engine.replay(session).await?;
    let result = events.iter().position(|row| matches!(row.event, Event::ToolResult { ref output, .. } if output == "fixture complete")).unwrap();
    let stage = events
        .iter()
        .position(
            |row| matches!(row.event, Event::Extension { ref kind, .. } if kind == "nested-stage"),
        )
        .unwrap();
    assert!(
        stage < result,
        "nested results commit their staged events before returning to the outer tool"
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("owned.txt"))?,
        "normalized"
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("other.txt"))?,
        "other"
    );
    let stale = engine
        .invoke_bundle_api(BundleApiCall {
            bundle: "acme/v3-demo".into(),
            method: ApiMethod::Post,
            path: "/stale".into(),
            session: None,
            query: Default::default(),
            body: Value::Null,
        })
        .await?;
    assert_eq!(stale.status, 204);
    assert_eq!(loaded.shutdown().await.finish_status, Some(STATUS_OK));
    Ok(())
}

fn reducer_event(session: SessionId, kind: &str, payload: Value) -> Event {
    Event::Extension {
        session,
        bundle: ID.to_owned(),
        kind: kind.to_owned(),
        payload,
    }
}

async fn reducer_stats(peer: &V3Client) -> [usize; 6] {
    let call = peer
        .invoke(
            options(702, 10, ENCODING_PROTOBUF),
            Packet::new(Vec::new()),
            None,
        )
        .unwrap();
    let reply = call.wait().await;
    assert_eq!(reply.code, STATUS_OK, "{}", reply.message);
    serde_json::from_slice(&reply.payload.message).unwrap()
}

async fn await_resident(peer: &V3Client, handles: usize, bytes: usize) -> [usize; 6] {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let stats = reducer_stats(peer).await;
            if (stats[0], stats[1]) == (handles, bytes) {
                return stats;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn native_reducer_replay_2300_events_and_reclaims_on_rollback_and_eviction() {
    use std::num::NonZeroUsize;
    use std::time::Instant;

    let loaded = crate::tool_loader::load_bundle_v3(&prepared().bundles()[0]).unwrap();
    let peer = loaded.client();
    let dir = tempfile::tempdir().unwrap();
    let database = dir.path().join("reducers.db");
    // Keep slow commits from degrading the store during reducer assertions.
    let store = SessionStore::connect_with_write_timeout(
        database.to_str().unwrap(),
        Duration::from_secs(30),
    )
    .await
    .unwrap()
    .with_projection_snapshot_interval(u64::MAX);
    store
        .set_stateful_reducers(vec![loaded.stateful_reducer().unwrap().unwrap()])
        .unwrap();
    let mut timings = [Vec::new(), Vec::new()];
    let mut warm_ns = [Vec::new(), Vec::new()];
    for round in 0..5 {
        for index in [round % 2, 1 - round % 2] {
            let size = [1024, 1024 * 1024][index];
            let session = SessionId::new();
            let batch = (0..2300)
                .map(|i| {
                    reducer_event(
                        session,
                        "tick",
                        if i == 0 { json!(size) } else { Value::Null },
                    )
                })
                .collect();
            let written = store.append_events(session, batch).await.unwrap();
            let before = reducer_stats(&peer).await;

            let start = Instant::now();
            let core = store.read_projection_core(session).await.unwrap();
            timings[index].push(start.elapsed().as_micros());
            assert_eq!(core.last_seq, written.last().unwrap().seq.0);
            let after = reducer_stats(&peer).await;
            assert_eq!(after[2] - before[2], 2300usize.div_ceil(32));
            assert_eq!(
                after[3], before[3],
                "replay never serializes the bundle state"
            );
            let resident = size + size_of::<(usize, Arc<[u8]>)>();
            await_resident(&peer, 1, resident).await;
            assert!(store.projection_cache_bytes() >= resident);

            let confirmed = store.read_projection_shared(session).await.unwrap();
            assert_eq!(confirmed.extensions[ID]["count"], 2300);
            assert_eq!(
                confirmed.extensions[ID]["padding"].as_str().unwrap().len(),
                size
            );
            let read_count = reducer_stats(&peer).await[3];
            let start = Instant::now();
            for _ in 0..2_000 {
                assert!(Arc::ptr_eq(
                    &confirmed,
                    &store.read_projection_shared(session).await.unwrap()
                ));
            }
            warm_ns[index].push(start.elapsed().as_nanos() / 2_000);
            store
                .append_event(session, &reducer_event(session, "clean", Value::Null))
                .await
                .unwrap();
            let clean = store.read_projection_shared(session).await.unwrap();
            assert!(clean.last_seq > confirmed.last_seq);
            assert_eq!(clean.extensions, confirmed.extensions);
            assert_eq!(reducer_stats(&peer).await[3], read_count);
            drop((core, clean, confirmed));

            if round == 0 {
                let historical = store
                    .read_projection_at(session, written[31].seq)
                    .await
                    .unwrap();
                assert_eq!(historical.extensions[ID]["count"], 32);
                let stable = store.read_projection_shared(session).await.unwrap();
                assert_eq!(stable.extensions[ID]["count"], 2300);

                let mut tx = store.begin_transaction().await.unwrap();
                let pending = hya_store::append_event_in_transaction(
                    &mut tx,
                    session,
                    reducer_event(session, "tick", Value::Null),
                )
                .await
                .unwrap();
                let inside = store
                    .replay_projection_in_transaction(&mut tx, session)
                    .await
                    .unwrap();
                assert_eq!(inside.last_seq, pending.seq.0);
                assert_eq!(inside.extensions[ID]["count"], 2301);
                tx.rollback().await.unwrap();
                await_resident(&peer, 1, resident).await;
                assert_eq!(store.read_projection_shared(session).await.unwrap(), stable);
            }

            if index == 1 {
                // Keep the session's log intact and force eviction on heap size.
                let _ = store
                    .clone()
                    .with_projection_cache_budget(NonZeroUsize::new(512 * 1024).unwrap());
                await_resident(&peer, 0, 0).await;
                assert_eq!(store.replay(session).await.unwrap().len(), 2301);
                let _ = store.clone().with_projection_cache_budget(
                    NonZeroUsize::new(hya_store::DEFAULT_PROJECTION_CACHE_BYTES).unwrap(),
                );
                store.read_projection_core(session).await.unwrap();
                await_resident(&peer, 1, resident).await;
            }
            assert!(store.delete_session(session).await.unwrap());
            await_resident(&peer, 0, 0).await;
        }
    }
    for (index, size) in ["1 KiB", "1 MiB"].into_iter().enumerate() {
        timings[index].sort_unstable();
        warm_ns[index].sort_unstable();
        eprintln!(
            "2300-event SQLite + C ABI replay at {size}: samples_us={:?}, median_us={}",
            timings[index], timings[index][2]
        );
        eprintln!(
            "warm shared projection at {size}: samples_ns={:?}, median_ns={}",
            warm_ns[index], warm_ns[index][2]
        );
    }
    loaded.shutdown().await;
}

#[tokio::test]
async fn native_reducer_overrides_restore_and_v2_session_info_parity() {
    use axum::body::Body;
    use axum::http::Request;
    use http_body_util::BodyExt;
    use hya_native_v3_wire::domain::{MessageId, PartId, PartProjection, Role, ToolCallId};
    use tower::ServiceExt;

    let fixture = Fixture::new(vec![], None).await;
    let store = fixture.engine.store();
    let session = fixture.root;
    let part = PartId::new();
    let message = MessageId::new();
    let call = ToolCallId::new();
    store
        .append_events(
            session,
            vec![
                Event::MessageStarted {
                    session,
                    message,
                    role: Role::Assistant,
                    agent: None,
                    model: None,
                },
                Event::ToolCallRequested {
                    session,
                    message,
                    part,
                    call,
                    name: "read".into(),
                    input: Value::Null,
                    provider_data: None,
                },
                Event::ToolResult {
                    session,
                    message,
                    part,
                    call,
                    output: json!("original"),
                    time_ms: 1,
                    authorization: None,
                },
                reducer_event(session, "tick", json!(1024)),
            ],
        )
        .await
        .unwrap();

    struct Legacy;
    impl hya_native_v3_wire::domain::ProjectionReducer for Legacy {
        fn bundle_id(&self) -> &str {
            ID
        }
        fn fold_extension(
            &self,
            projection: &mut hya_native_v3_wire::domain::Projection,
            _: SessionId,
            kind: &str,
            _: &Value,
        ) {
            if kind == "tick" {
                projection
                    .extensions
                    .insert(ID.into(), json!({"count": 1, "padding": "x".repeat(1024)}));
            }
        }
    }
    store.register_projection_reducer(Arc::new(Legacy));
    let app = crate::server::router(crate::server::AppState::new(
        fixture.engine.clone(),
        Arc::new(AgentSpec {
            name: AgentName::new("build"),
            model: ModelRef::new("fake"),
            workdir: fixture._dir.path().into(),
            system_prompt: String::new(),
            reasoning: None,
        }),
    ));
    let get = || async {
        let reply = app
            .clone()
            .oneshot(
                Request::get(format!("/v2/sessions/{session}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert!(reply.status().is_success());
        serde_json::from_slice::<Value>(&reply.into_body().collect().await.unwrap().to_bytes())
            .unwrap()
    };
    let legacy = get().await;

    store.set_projection_reducers(hya_native_v3_wire::domain::ProjectionReducerRegistry::new());
    let native = || fixture.loaded.stateful_reducer().unwrap().unwrap();
    store.set_stateful_reducers(vec![native()]).unwrap();
    let _ = store.clone().with_projection_snapshot_interval(1);
    assert_eq!(get().await["extensions"], legacy["extensions"]);
    let before = store.read_projection_core(session).await.unwrap();
    let mut transcript = store.track_transcript(session);
    store
        .append_event(
            session,
            &reducer_event(
                session,
                "override",
                json!({"part": part.to_string(), "text": "compacted"}),
            ),
        )
        .await
        .unwrap();
    let current = store.read_projection_core(session).await.unwrap();
    assert!(
        matches!(&current.session.messages[0].parts[0], PartProjection::Tool { eviction_notice: Some(text), .. } if text == "compacted")
    );
    assert!(matches!(
        &before.session.messages[0].parts[0],
        PartProjection::Tool {
            eviction_notice: None,
            ..
        }
    ));
    assert!(matches!(
        transcript
            .take(before.last_seq, current.last_seq)
            .unwrap()
            .as_slice(),
        [hya_store::TranscriptChange::Extension]
    ));
    let before_restore = reducer_stats(&fixture.loaded.client()).await[4];
    store.set_stateful_reducers(vec![native()]).unwrap();
    let restored = get().await;
    assert_eq!(restored["extensions"], legacy["extensions"]);
    assert_eq!(
        reducer_stats(&fixture.loaded.client()).await[4],
        before_restore + 1
    );
    store.delete_session(session).await.unwrap();
    await_resident(&fixture.loaded.client(), 0, 0).await;
    fixture.loaded.shutdown().await;
}

#[tokio::test]
async fn unary_event_subscription_filters_replay_and_live_before_crossing_c_abi() {
    let fixture = Fixture::new(vec![], None).await;
    let client = fixture.loaded.client();
    let store = fixture.engine.store();
    store
        .append_events(
            fixture.root,
            vec![
                Event::SessionTitled {
                    session: fixture.root,
                    title: "filtered history".into(),
                },
                reducer_event(fixture.root, "replayed", json!("from history")),
            ],
        )
        .await
        .unwrap();
    let subscription = fixture
        .rpc(
            event_bus::SUBSCRIBE,
            h::SubscribeRequest {
                after_seq: Some(0),
                delivery_class: w::DeliveryClass::LosslessOrdered as i32,
                filter: Some(stream::EventFilter {
                    sessions: vec![fixture.session()],
                    event_kinds: vec!["extension".into()],
                    owner_bundles: vec![ID.into()],
                }),
                session_byte_cap: 4096,
            },
        )
        .await
        .message;
    let read = || {
        relay::<_, stream::ObserverRecord>(
            &client,
            702,
            8,
            Packet::new(subscription),
            ENCODING_PROTOBUF,
        )
    };
    let observe = |record: stream::ObserverRecord| {
        let envelope = record.event.unwrap().envelope.unwrap();
        let Some(w::event::Payload::Extension(event)) = envelope.event.unwrap().payload else {
            panic!("expected extension");
        };
        let attachment = &record.attachments[event.payload.unwrap().index as usize];
        assert_eq!(attachment.media, MEDIA_JSON);
        (
            event.kind,
            serde_json::from_slice::<Value>(&attachment.data).unwrap(),
        )
    };
    assert_eq!(
        observe(read().await.unwrap().message),
        ("replayed".into(), json!("from history"))
    );
    let bus = fixture.engine.bus();
    let other = SessionId::new();
    for event in [
        reducer_event(other, "filtered session", Value::Null),
        Event::SessionTitled {
            session: fixture.root,
            title: "filtered kind".into(),
        },
        Event::Extension {
            session: fixture.root,
            bundle: "test/other".into(),
            kind: "filtered owner".into(),
            payload: Value::Null,
        },
        reducer_event(fixture.root, "live", json!("from live bus")),
    ] {
        bus.publish(hya_native_v3_wire::domain::Envelope {
            seq: EventSeq(0),
            ts_millis: 0,
            event,
        });
    }
    assert_eq!(
        observe(read().await.unwrap().message),
        ("live".into(), json!("from live bus"))
    );
    relay::<_, w::Empty>(
        &client,
        702,
        9,
        Packet::new(subscription),
        ENCODING_PROTOBUF,
    )
    .await
    .unwrap();
    assert_eq!(read().await.unwrap_err().code, STATUS_CLOSED);
    fixture.loaded.shutdown().await;
}

async fn hook_probe<O: WireMessage>(f: &Fixture, method: u32, session: String) -> O {
    relay(
        &f.loaded.client(),
        703,
        method,
        Packet::new(w::SessionRef { session }),
        ENCODING_PROTOBUF,
    )
    .await
    .unwrap()
    .message
}

#[tokio::test]
async fn v3_hook_registration_routes_custom_points_and_filters_before_ffi() {
    use crate::engine::hooks::{HookChain, ToolVisibilityInput, ToolVisibilityOutcome};
    let f = Fixture::new(vec![], None).await;
    let chain = HookChain::new(
        super::hooks::entries(&prepared().bundles()[0], &f.loaded, &f.host, false).unwrap(),
    );
    for point in HookPoint::ALL {
        assert_eq!(
            chain.handles(point),
            point != HookPoint::ModelStreamPermit,
            "{}",
            point.name()
        );
    }
    assert_eq!(
        chain.entries()[0].hook().permission_identity(),
        Some([3; 32])
    );
    assert_eq!(
        chain
            .invoke_declared("test/host-peer:custom", json!({"test": 5}))
            .await,
        Some(json!({"test": 5}))
    );

    let command = chain
        .command_execute_before(crate::engine::hooks::NativeCommandBeforeInput {
            session: f.root,
            command: "!".into(),
            arguments: "printf test".into(),
            text: "!printf test".into(),
        })
        .await;
    assert_eq!(
        command,
        crate::engine::hooks::NativeCommandBeforeOutcome::ExecuteUserTool {
            tool: "bash".into(),
            input: json!({"command": "printf test"}),
        }
    );

    let nonmatch = chain
        .tool_visibility(ToolVisibilityInput {
            session: f.root,
            agent: Some(AgentName::new("other")),
            candidate_tools: vec!["read".into()],
            interactive: false,
            depth: 0,
        })
        .await;
    assert!(matches!(nonmatch, ToolVisibilityOutcome::Preserve));
    let counts: b::AwaitReadinessRequest = hook_probe(&f, 1, f.session()).await;
    assert_eq!(counts.handle, 0, "nonmatching agent crossed FFI");

    for seq in 1..=2560 {
        chain.dispatch_event(&hya_native_v3_wire::domain::Envelope {
            seq: EventSeq(seq),
            ts_millis: 0,
            event: Event::SessionTitled {
                session: f.root,
                title: "no match".into(),
            },
        });
    }
    let edges: b::AwaitReadinessRequest = hook_probe(&f, 5, f.session()).await;
    assert_eq!(
        edges.readiness_handle, 0,
        "nonmatching events signalled the peer"
    );

    for seq in 2561..=2624 {
        chain.dispatch_event(&hya_native_v3_wire::domain::Envelope {
            seq: EventSeq(seq),
            ts_millis: 0,
            event: Event::TodosUpdated {
                session: f.root,
                todos: vec![],
            },
        });
    }
    let edges: b::AwaitReadinessRequest = hook_probe(&f, 6, f.session()).await;
    assert_eq!(edges.handle, 64, "only matching events reached the peer");
    assert!((1..=64).contains(&edges.readiness_handle));
    f.loaded.shutdown().await;
}

#[tokio::test]
async fn v3_permission_decisions_are_cached_for_the_declared_lifetime() {
    let f = Fixture::new(vec![], None).await;
    let chain = crate::engine::HookChain::new(
        super::hooks::entries(&prepared().bundles()[0], &f.loaded, &f.host, false).unwrap(),
    );
    let resource = hya_tool::Resource::Path("/project/file".into());
    let first = f.engine.try_begin_turn(f.root).unwrap();
    for _ in 0..2560 {
        assert_eq!(
            chain
                .permission_ask(Some(f.root), Action::Read, &resource)
                .await,
            Some(hya_tool::Decision::AllowOnce)
        );
    }
    let counts: b::AwaitReadinessRequest = hook_probe(&f, 1, f.session()).await;
    assert_eq!(
        counts.readiness_handle, 1,
        "2560 turn-scoped matches must make one peer call"
    );

    chain
        .permission_ask(Some(f.root), Action::Edit, &resource)
        .await
        .unwrap();
    drop(first);
    let _second = f.engine.try_begin_turn(f.root).unwrap();
    chain
        .permission_ask(Some(f.root), Action::Edit, &resource)
        .await
        .unwrap();
    chain
        .permission_ask(Some(f.root), Action::Read, &resource)
        .await
        .unwrap();
    let counts: b::AwaitReadinessRequest = hook_probe(&f, 1, f.session()).await;
    assert_eq!(
        counts.readiness_handle, 3,
        "session decision survived, turn decision expired"
    );
    chain.session_end(f.root).await;
    assert_eq!(
        chain
            .permission_ask(Some(f.root), Action::Edit, &resource)
            .await,
        Some(hya_tool::Decision::AllowOnce),
    );
    let counts: b::AwaitReadinessRequest = hook_probe(&f, 1, f.session()).await;
    assert_eq!(
        counts.readiness_handle, 4,
        "session end evicted the session decision"
    );
    f.loaded.shutdown().await;
}

#[tokio::test]
async fn v3_deferred_admission_wakes_and_headless_intercept_cancels() {
    use crate::engine::hooks::{HeadlessRunPhase, NativeHeadlessRunInput};
    use hya_tool::host_runtime::NativeTurnAdmitInput;
    let f = Fixture::new(vec![], None).await;
    let chain = crate::engine::HookChain::new(
        super::hooks::entries(&prepared().bundles()[0], &f.loaded, &f.host, false).unwrap(),
    );
    let session = f.root;
    {
        let mut admission = std::pin::pin!(chain.turn_admit(NativeTurnAdmitInput {
            session,
            root: session,
            agent: None,
            actor_claim: None,
        }));
        tokio::select! {
            result = &mut admission => panic!("admitted before readiness {result:?}"),
            _ = hook_probe::<w::Empty>(&f, 2, f.session()) => {}
        }
        let _: w::Empty = hook_probe(&f, 9, f.session()).await;
        assert!(
            tokio::time::timeout(Duration::from_secs(5), admission)
                .await
                .unwrap()
                .unwrap()
                .is_empty()
        );
    }

    let headless = tokio::spawn(async move {
        chain
            .headless_run(NativeHeadlessRunInput {
                session,
                phase: HeadlessRunPhase::Start,
            })
            .await
    });
    let _: w::Empty = hook_probe(&f, 7, f.session()).await;
    headless.abort();
    assert!(headless.await.unwrap_err().is_cancelled());
    let _: w::Empty = hook_probe(&f, 8, f.session()).await;
    f.loaded.shutdown().await;
}

#[tokio::test]
async fn v3_chat_params_projects_and_applies_compact_patch() {
    use crate::engine::hooks::ChatParamsContext;
    let f = Fixture::new(vec![], None).await;
    let chain = crate::engine::HookChain::new(
        super::hooks::entries(&prepared().bundles()[0], &f.loaded, &f.host, false).unwrap(),
    );
    let message = hya_native_v3_wire::domain::MessageId::new();
    let mut request = crate::core::kernel::request::request_with_messages(
        "original",
        vec![],
        &ModelRef::new("fake"),
        vec![hya_native_v3_wire::domain::Message::System {
            id: message,
            content: "x".repeat(2_000_000),
        }],
        None,
    );
    let original = request.messages.as_ptr();
    chain
        .chat_params(
            ChatParamsContext {
                session: f.root,
                root_session: f.root,
                agent: None,
                message,
            },
            &mut request,
        )
        .await;
    assert_eq!(request.system.as_deref(), Some("from v3"));
    assert_eq!(request.messages.as_ptr(), original);
    f.loaded.shutdown().await;
}

#[tokio::test]
async fn v3_tool_after_stages_cross_session_event_and_post_commit_callback() {
    let f = Fixture::build(
        vec![vec![
            FakeStep::ToolCall {
                name: "read".into(),
                input: json!({"path": "hello.txt"}),
            },
            FakeStep::Finish(hya_native_v3_wire::domain::FinishReason::ToolCalls),
        ]],
        None,
        None,
        true,
    )
    .await;
    let target = f
        .engine
        .create(CreateSession {
            parent: Some(f.root),
            agent: "worker".into(),
            model: "fake".into(),
            workdir: f._dir.path().to_str().unwrap().into(),
            project: Some(f.project),
            kind: SessionKind::Project,
        })
        .await
        .unwrap();
    let _: w::Empty = hook_probe(&f, 3, format!("{}/{target}", f.root)).await;
    f.rpc(
        turn_runner::RUN_TURN,
        h::TurnStartInput {
            session: f.session(),
            prompt: Some("read hello.txt".into()),
            ..Default::default()
        },
    )
    .await;
    let _: w::Empty = hook_probe(&f, 4, f.session()).await;
    let tool_result = f
        .engine
        .replay(f.root)
        .await
        .unwrap()
        .into_iter()
        .find(|entry| matches!(&entry.event, Event::ToolResult { .. }))
        .unwrap();
    let event = f.engine.replay(target).await.unwrap().into_iter()
        .find(|entry| matches!(&entry.event, Event::Extension { session, kind, .. } if session == &target && kind == "hook-stage")).unwrap();
    assert!(event.seq.0 > tool_result.seq.0);
    f.loaded.shutdown().await;
}

#[tokio::test]
async fn v3_refresh_offers_governor_and_newer_owner_can_reconfigure() {
    let f = Fixture::new(vec![], None).await;
    let bundle = &prepared().bundles()[0];
    let request = h::ConfigureRequest {
        tiers: [1, 2, 3]
            .into_iter()
            .enumerate()
            .map(|(depth, capacity)| h::StreamTier {
                min_depth: depth as u32,
                max_depth: (depth < 2).then_some(depth as u32),
                capacity,
                reserved: capacity,
            })
            .collect(),
        total_capacity: 6,
    };
    let rejected = unary(
        &f.loaded.client(),
        stream_governor::CONFIGURE,
        Packet::new(request.clone()),
        ENCODING_PROTOBUF,
    )
    .await
    .unwrap_err();
    assert_eq!(rejected.code, STATUS_UNIMPLEMENTED);

    for host_override in [false, true] {
        let mut policy = crate::engine::StreamGovernorPolicy::default();
        policy.depths[1].streams = 1000;
        policy.queue_capacity = 0;
        let host = Arc::new(
            AppHostRuntime::new(
                f.engine.store().clone(),
                OwnerRunId::new(),
                f._dir.path().join("config.toml"),
                Arc::new(ProviderRouter::new()),
                AgentSpec {
                    name: AgentName::new("build"),
                    model: ModelRef::new("fake"),
                    workdir: f._dir.path().into(),
                    system_prompt: String::new(),
                    reasoning: None,
                },
                Arc::new(crate::engine::CategoryRegistry::default()),
            )
            .with_governor(policy, host_override),
        );
        host.governor().attach(&f.engine).unwrap();
        let (peer, registrations, _) = super::load_generation(bundle, &host, true, None).unwrap();
        let peer = &peer.loaded;
        assert!(peer.granted(stream_governor::ID));
        super::governor::start_governor_services(peer)
            .await
            .unwrap();
        let err = unary(
            &peer.client(),
            stream_governor::CONFIGURE,
            Packet::new(request.clone()),
            ENCODING_PROTOBUF,
        )
        .await
        .unwrap_err();
        assert_eq!(err.code, STATUS_ALREADY_EXISTS);
        host.governor()
            .publish(&registrations.governor.unwrap())
            .unwrap();
        let count = if host_override { 1000 } else { 2 };
        let mut permits = Vec::with_capacity(count);
        for _ in 0..count {
            permits.push(
                f.engine
                    .admit_unbound_stream(&tokio_util::sync::CancellationToken::new())
                    .await
                    .unwrap(),
            );
        }
        assert_eq!(
            f.engine.stream_governor_metrics()[1].streams.active,
            count as u32
        );
        assert!(matches!(
            f.engine
                .admit_unbound_stream(&tokio_util::sync::CancellationToken::new())
                .await,
            Err(hya_tool::ToolError::Overloaded(_))
        ));
        drop(permits);
        assert_eq!(f.engine.stream_governor_metrics()[1].streams.active, 0);
        let (newer, registrations, _) = super::load_generation(bundle, &host, true, None).unwrap();
        let newer = &newer.loaded;
        let mut replacement = request.clone();
        replacement.tiers[1].capacity = 1;
        replacement.tiers[1].reserved = 1;
        replacement.total_capacity = 5;
        unary(
            &newer.client(),
            stream_governor::CONFIGURE,
            Packet::new(replacement),
            ENCODING_PROTOBUF,
        )
        .await
        .unwrap();
        host.governor()
            .publish(&registrations.governor.unwrap())
            .unwrap();
        let stale = unary(
            &peer.client(),
            stream_governor::CONFIGURE,
            Packet::new(request.clone()),
            ENCODING_PROTOBUF,
        )
        .await
        .unwrap_err();
        assert_eq!(stale.code, STATUS_FAILED_PRECONDITION);
        let limit = if host_override { 1000 } else { 1 };
        let mut permits = Vec::with_capacity(limit);
        for _ in 0..limit {
            permits.push(
                f.engine
                    .admit_unbound_stream(&tokio_util::sync::CancellationToken::new())
                    .await
                    .unwrap(),
            );
        }
        assert!(matches!(
            f.engine
                .admit_unbound_stream(&tokio_util::sync::CancellationToken::new())
                .await,
            Err(hya_tool::ToolError::Overloaded(_))
        ));
        newer.shutdown().await;
        peer.shutdown().await;
    }
    f.loaded.shutdown().await;
}

/// `CancelSession` and `WaitSessionIdle` are optional: the fixture service, like
/// the 0.2.0 goal, loop and multi-agent services, answers both `UNIMPLEMENTED`.
#[tokio::test]
async fn v3_service_without_session_methods_has_no_session_work() {
    use crate::engine::PushService as _;
    let f = Fixture::new(vec![], None).await;
    let (loaded, _, services) = super::load(&prepared().bundles()[0], &f.host).unwrap();
    let [service] = services.as_slice() else {
        panic!("the fixture exports one service");
    };
    service.wait_session_idle(f.root).await.unwrap();
    assert!(!service.cancel_session(f.root).await.unwrap());
    loaded.shutdown().await;
    f.loaded.shutdown().await;
}

/// Only `UNIMPLEMENTED` marks an optional method as absent; other failures surface.
#[tokio::test]
async fn optional_calls_still_surface_other_failures() {
    let f = Fixture::new(vec![], None).await;
    let peer = Peer::new(&f.loaded);
    let absent = peer
        .optional_reply::<w::Empty>(crate::tool_loader::Reply::new(
            STATUS_UNIMPLEMENTED,
            Vec::new(),
        ))
        .unwrap();
    assert!(absent.is_none());
    let failed = peer
        .optional_reply::<w::Empty>(crate::tool_loader::Reply::new(STATUS_INTERNAL, Vec::new()))
        .unwrap_err();
    assert!(
        matches!(&failed, HostError::Internal(message) if message.contains("native status 13")),
        "{failed:?}"
    );
    f.loaded.shutdown().await;
}

#[tokio::test]
async fn v3_remaining_interceptors_round_trip_over_ffi() {
    use crate::engine::hooks::*;
    use hya_native_v3_wire::domain::{FinishCause, MessageId, PartId, ToolCallId};
    let f = Fixture::new(vec![], None).await;
    let chain = HookChain::new(
        super::hooks::entries(&prepared().bundles()[0], &f.loaded, &f.host, false).unwrap(),
    );
    let session = f.root;
    let message = MessageId::new();
    let agent = Some(AgentName::new("eligible"));
    let before = |path| NativeToolBeforeInput {
        session,
        message,
        call: ToolCallId::new(),
        tool: "read".into(),
        input: json!({"path": path}),
    };
    assert_eq!(
        chain.tool_execute_before(before("fixture-rewrite")).await,
        NativeToolBeforeOutcome::Continue {
            input: json!({"path":"rewritten"})
        },
    );
    assert_eq!(
        chain.tool_execute_before(before("fixture-veto")).await,
        NativeToolBeforeOutcome::Veto {
            reason: "blocked by v3".into()
        },
    );
    assert_eq!(
        chain
            .compaction_before(NativeCompactionBeforeInput {
                session,
                trigger: NativeCompactionTrigger::Proactive,
                messages_token_estimate: 123,
            })
            .await,
        NativeCompactionDecision::Replace {
            instructions: "summarize v3".into()
        },
    );
    assert_eq!(
        chain
            .message_user_before(NativeMessageUserBeforeInput {
                session,
                text: "user".into(),
            })
            .await,
        "user from v3"
    );
    assert_eq!(
        chain
            .text_complete(NativeTextCompleteInput {
                session,
                message,
                part: PartId::new(),
                text: "assistant".into(),
            })
            .await,
        "assistant from v3"
    );
    assert_eq!(
        chain
            .model_fallback(NativeModelFallbackInput {
                session,
                root_session: session,
                agent: agent.clone(),
                message,
                model: ModelRef::new("fixture/original"),
                error_class: "retryable".into(),
                error_message: "fixture failure".into(),
                attempt: 2,
                tried: vec![ModelRef::new("fixture/prior")],
            })
            .await,
        Some(ModelRef::new("fixture/fallback"))
    );
    assert_eq!(
        chain
            .permission_approve(NativePermissionApproveInput {
                session,
                root_session: session,
                agent: agent.clone(),
                mode: "careful".into(),
                action: Action::Read,
                resource: hya_tool::Resource::Path("/fixture".into()),
            })
            .await,
        Some(hya_tool::Decision::Reject {
            feedback: Some("rejected by v3".into())
        })
    );
    assert!(matches!(chain.tool_visibility(ToolVisibilityInput {
        session, agent, candidate_tools: vec!["read".into(), "grep".into()],
        interactive: true, depth: 1,
    }).await, ToolVisibilityOutcome::Hide { tools } if tools == ["read", "grep"]));
    assert!(
        chain
            .turn_stop(NativeTurnStopInput {
                session,
                cause: FinishCause::UserCancel
            })
            .await
    );
    chain
        .session_close(NativeSessionCloseInput { session })
        .await
        .unwrap();
    assert_eq!(chain.session_restore(session).await, ["restore v3"]);
    chain.runtime_restored().await.unwrap();
    let calls: b::AwaitReadinessRequest = hook_probe(&f, 13, f.session()).await;
    assert_eq!((calls.handle, calls.readiness_handle), (1, 1));
    f.loaded.shutdown().await;
}

#[tokio::test]
async fn v3_tool_before_directory_grant_is_reused_only_inside_its_directory() {
    let f = Fixture::build(
        vec![vec![
            FakeStep::ToolCall {
                name: "read".into(),
                input: json!({"path": "grant-scope/a"}),
            },
            FakeStep::ToolCall {
                name: "read".into(),
                input: json!({"path": "grant-scope/b"}),
            },
            FakeStep::ToolCall {
                name: "read".into(),
                input: json!({"path": "hello.txt"}),
            },
            FakeStep::Finish(hya_native_v3_wire::domain::FinishReason::ToolCalls),
        ]],
        None,
        None,
        true,
    )
    .await;
    let directory = f._dir.path().join("grant-scope");
    std::fs::create_dir(&directory).unwrap();
    for file in ["a", "b"] {
        std::fs::write(directory.join(file), "granted").unwrap();
    }
    let _: w::Empty = hook_probe(&f, 9, f.session()).await;
    f.rpc(
        turn_runner::RUN_TURN,
        h::TurnStartInput {
            session: f.session(),
            prompt: Some("read files".into()),
            ..Default::default()
        },
    )
    .await;
    let calls: b::AwaitReadinessRequest = hook_probe(&f, 14, f.session()).await;
    assert_eq!(calls.handle, 2);
    let results = f.engine.replay(f.root).await.unwrap();
    assert_eq!(
        results
            .iter()
            .filter(|entry| matches!(entry.event, Event::ToolResult { .. }))
            .count(),
        3
    );
    f.loaded.shutdown().await;
}

#[tokio::test]
async fn v3_observes_every_lifecycle_point_over_the_conduit() {
    use crate::engine::hooks::*;
    use hya_native_v3_wire::domain::{FinishReason, MessageId, Role};
    let f = Fixture::new(vec![], None).await;
    let chain = HookChain::new(
        super::hooks::entries(&prepared().bundles()[0], &f.loaded, &f.host, false).unwrap(),
    );
    let session = f.root;
    chain.session_start(session).await;
    for (seq, event) in [
        Event::MessageFinished {
            session,
            message: MessageId::new(),
            role: Role::Assistant,
            finish: FinishReason::Stop,
            tokens: None,
            cause: None,
        },
        Event::Error {
            session: Some(session),
            code: "fixture".into(),
            message: "fixture error".into(),
            failed_message: None,
        },
    ]
    .into_iter()
    .enumerate()
    {
        chain.dispatch_event(&hya_native_v3_wire::domain::Envelope {
            event,
            seq: EventSeq(seq as u64 + 1),
            ts_millis: 0,
        });
    }
    chain
        .compaction_after(NativeCompactionAfterInput {
            session,
            summary_tokens: 17,
        })
        .await;
    chain.session_end(session).await;
    let reply: stream::HookObservation = hook_probe(&f, 12, "5".into()).await;
    let observations: Vec<stream::HookObservation> =
        serde_json::from_slice(&reply.payload_json).unwrap();
    let mut observed = std::collections::BTreeMap::new();
    for observation in observations {
        assert_eq!(observation.session.as_deref(), Some(f.session().as_str()));
        observed.insert(
            observation.hook_point_id,
            serde_json::from_slice::<Value>(&observation.payload_json).unwrap(),
        );
    }
    assert_eq!(observed.len(), 5);
    assert_eq!(observed["session.start"]["session"], json!(session));
    assert_eq!(observed["session.end"]["session"], json!(session));
    assert_eq!(
        observed["session.idle"]["event"]["type"],
        "message_finished"
    );
    assert_eq!(observed["session.error"]["event"]["code"], "fixture");
    assert_eq!(observed["compaction.after"]["summary_tokens"], 17);
    f.loaded.shutdown().await;
}

#[tokio::test]
async fn v3_different_permission_keys_in_one_session_can_enter_the_peer_concurrently() {
    let f = Fixture::new(vec![], None).await;
    let chain = crate::engine::HookChain::new(
        super::hooks::entries(&prepared().bundles()[0], &f.loaded, &f.host, false).unwrap(),
    );
    let resources = [
        hya_tool::Resource::Tool("parallel-first".into()),
        hya_tool::Resource::Tool("parallel-second".into()),
    ];
    let decisions = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(
            chain.permission_ask(Some(f.root), Action::Tool, &resources[0]),
            chain.permission_ask(Some(f.root), Action::Tool, &resources[1]),
        )
    })
    .await
    .unwrap();
    assert_eq!(
        decisions,
        (
            Some(hya_tool::Decision::AllowOnce),
            Some(hya_tool::Decision::AllowOnce)
        )
    );
    f.loaded.shutdown().await;
}

async fn stalled_observations(name: &str, count: usize) -> (Vec<stream::HookObservation>, u64) {
    use super::hooks::observe::ObservationSink;
    let f = Fixture::new(vec![], None).await;
    let id = f
        .loaded
        .conduits
        .iter()
        .find(|grant| grant.name == name)
        .unwrap()
        .conduit
        .as_ref()
        .unwrap()
        .id;
    let sink = ObservationSink::new(
        f.loaded.client().take_conduit(id).unwrap(),
        ENCODING_PROTOBUF,
    );
    let _: w::Empty = hook_probe(&f, 10, f.session()).await;
    for seq in 0..count {
        sink.send(1, 45, "event", Some(f.root), &seq);
    }
    let reply: stream::HookObservation = hook_probe(&f, 11, id.to_string()).await;
    let records = serde_json::from_slice(&reply.payload_json).unwrap();
    let dropped = sink.dropped();
    f.loaded.shutdown().await;
    (records, dropped)
}

#[tokio::test]
async fn v3_stalled_lossless_observer_keeps_bounded_fifo_and_counts_overflow() {
    let (records, dropped) = stalled_observations("hooks", 4096).await;
    assert_eq!(records.len(), 256);
    assert_eq!(dropped, 4096 - 256);
    for (seq, item) in records.iter().enumerate() {
        assert_eq!(
            serde_json::from_slice::<usize>(&item.payload_json).unwrap(),
            seq
        );
    }
}

#[tokio::test]
async fn v3_stalled_conflatable_observer_keeps_only_the_latest_pending_record() {
    let (records, dropped) = stalled_observations("latest", 4096).await;
    assert_eq!(records.len(), 1);
    assert_eq!(dropped, 0);
    assert_eq!(
        serde_json::from_slice::<usize>(&records[0].payload_json).unwrap(),
        4095
    );
}

#[tokio::test]
async fn installed_permission_mode_uses_the_bound_native_hook_dispatcher() {
    use crate::app::bundle_config::BundleConfigResolver;
    use crate::app::installed_bundle_refresh::{InstalledBundleRefresh, compose};
    let f = Fixture::new(vec![], None).await;
    let refresh = InstalledBundleRefresh::new(f._dir.path().join("registry.sqlite3"));
    let resolver = BundleConfigResolver::new(f._dir.path().join("config.toml"), BTreeMap::new());
    let composition = compose(
        &[],
        &[prepared()],
        &Default::default(),
        &resolver,
        refresh.source_cache(),
        None,
        Some(&f.host),
    )
    .await
    .unwrap();
    let registry = f.engine.runtime_registry();
    registry
        .refresh(|candidate| candidate.upsert_sources(composition.runtime_sources()))
        .unwrap();
    let binding = registry.bind_turn(f._dir.path()).unwrap();
    let approver = binding.permission_mode_hooks(ID, "careful").unwrap();
    assert!(approver.entries().iter().any(|entry| {
        binding
            .native_hooks()
            .any(|native| Arc::ptr_eq(entry.hook(), native.hook()))
    }));
    assert!(approver.handles(HookPoint::PermissionApprove));
    assert!(!approver.handles(HookPoint::EventObserve));
    f.loaded.shutdown().await;
}

async fn tool_batch_fixture(
    prepared: &PreparedCatalog,
    inputs: Vec<Value>,
) -> anyhow::Result<(
    Arc<LoadedV3>,
    Arc<SessionEngine>,
    AgentSpec,
    SessionId,
    tempfile::TempDir,
)> {
    let mut step = inputs
        .into_iter()
        .map(|input| FakeStep::ToolCall {
            name: "v3_probe".into(),
            input,
        })
        .collect::<Vec<_>>();
    step.push(FakeStep::Finish(
        hya_native_v3_wire::domain::FinishReason::ToolCalls,
    ));
    let providers = Arc::new(
        ProviderRouter::new().with(Arc::new(FakeProvider::scripted_turns(vec![
            step,
            vec![FakeStep::Finish(
                hya_native_v3_wire::domain::FinishReason::Stop,
            )],
        ]))),
    );
    let dir = tempfile::tempdir()?;
    let store = SessionStore::connect_memory().await?;
    let agent = AgentSpec {
        name: "build".into(),
        model: "fake".into(),
        workdir: dir.path().into(),
        system_prompt: String::new(),
        reasoning: None,
    };
    let host = Arc::new(AppHostRuntime::new(
        store.clone(),
        OwnerRunId::new(),
        dir.path().join("config.toml"),
        providers.clone(),
        agent.clone(),
        Default::default(),
    ));
    let bundle = &prepared.bundles()[0];
    let (loaded, _, _) = super::load(bundle, &host)?;
    let tools = crate::core::kernel::tools::standard_registry();
    crate::tool_loader::register_v3_tools(&tools, bundle, &loaded).map_err(anyhow::Error::msg)?;
    let catalog = BundleCatalog::from_verified_catalogs(&[prepared])?;
    let runtime = Arc::new(RuntimeRegistry::new(
        tools,
        Arc::new(AgentCatalog::new(Arc::new(catalog))?),
    ));
    let permission = PermissionPlane::new(PermissionRules::new(vec![
        Rule::new(Action::Tool, "*", Mode::Allow),
        Rule::new(Action::Edit, "*", Mode::Allow),
    ]))
    .0;
    let engine = Arc::new(SessionEngine::new(
        store,
        providers,
        runtime,
        permission,
        EventBus::default(),
    ));
    host.attach_engine(&engine);
    let mut policy = crate::engine::StreamGovernorPolicy {
        session_tools: 128,
        ..Default::default()
    };
    policy.depths[0].tools = 128;
    engine.configure_stream_governor(policy)?;
    let session = engine
        .create(CreateSession {
            parent: None,
            agent: "build".into(),
            model: "fake".into(),
            workdir: dir.path().to_string_lossy().into_owned(),
            project: None,
            kind: SessionKind::Project,
        })
        .await?;
    engine
        .admit_user_prompt(session, "Run the tool step".into())
        .await?;
    Ok((loaded, engine, agent, session, dir))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v3_tool_step_batches_2560_calls() -> anyhow::Result<()> {
    const CALLS: usize = 2560;
    let prepared = super::conformance::prepare_tool_batch();
    let repetitions = if cfg!(debug_assertions) { 3 } else { 5 };
    for repetition in 1..=repetitions {
        let inputs = (0..CALLS).map(|index| json!({"n": index})).collect();
        let (loaded, engine, agent, session, _dir) = tool_batch_fixture(&prepared, inputs).await?;
        let started = std::time::Instant::now();
        let finish = tokio::time::timeout(
            Duration::from_secs(15),
            engine.run_turn(session, &agent, CancellationToken::new()),
        )
        .await??;
        let wall = started.elapsed();
        assert_eq!(finish, hya_native_v3_wire::domain::FinishReason::Stop);
        let events = engine.replay(session).await?;
        let dispatch = events
            .iter()
            .rev()
            .find(|row| {
                matches!(
                    row.event,
                    hya_native_v3_wire::domain::Event::ToolCallRequested { .. }
                )
            })
            .unwrap()
            .ts_millis;
        let mut seen = vec![false; CALLS];
        let mut last = dispatch;
        for row in &events {
            if let hya_native_v3_wire::domain::Event::ToolResult { output, .. } = &row.event {
                let index = output["arg"]["n"].as_u64().unwrap() as usize;
                assert!(!std::mem::replace(&mut seen[index], true));
                last = row.ts_millis;
            }
        }
        assert!(seen.into_iter().all(|done| done));
        let metrics = loaded.client().tool_batch_metrics();
        println!(
            "v3_tool_step repetition={repetition} calls={CALLS} dispatch_to_last_ms={} wall_ms={} {metrics:?}",
            last - dispatch,
            wall.as_millis()
        );
        assert_eq!(metrics.effects, 20);
        // A 2,560-call step should use fewer crossings than one native
        // submission per default eight-call host scheduler wave.
        assert!(metrics.submits <= (CALLS / 8) as u64, "{metrics:?}");
        assert_eq!(metrics.submits, metrics.drains);
        assert_eq!(metrics.argument_encodes, 0);
        loaded.shutdown().await;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v3_tool_cancel_batch_gets_terminal_records() -> anyhow::Result<()> {
    let prepared = super::conformance::prepare_tool_batch();
    let (loaded, engine, agent, session, _dir) =
        tool_batch_fixture(&prepared, vec![json!({"park": true}); 256]).await?;
    let client = loaded.client();
    let cancel = CancellationToken::new();
    let run = engine.run_turn(session, &agent, cancel.clone());
    let stop = async {
        while client.tool_batch_metrics().submits == 0 {
            tokio::task::yield_now().await;
        }
        cancel.cancel();
    };
    let (result, ()) =
        tokio::time::timeout(Duration::from_secs(15), async { tokio::join!(run, stop) }).await?;
    assert!(matches!(
        result,
        Ok(hya_native_v3_wire::domain::FinishReason::Cancelled)
            | Err(crate::core::CoreError::Cancelled)
    ));
    let metrics = client.tool_batch_metrics();
    assert!(metrics.submits > 0, "no batches submitted");
    assert!(metrics.cancels > 0, "no batches cancelled");
    assert!(metrics.drains > 0, "no terminal records drained");
    let events = engine.replay(session).await?;
    let mut pending = std::collections::HashSet::new();
    let mut errors = 0;
    for row in &events {
        match &row.event {
            hya_native_v3_wire::domain::Event::ToolCallRequested { call, .. } => {
                assert!(pending.insert(*call))
            }
            hya_native_v3_wire::domain::Event::ToolError { call, .. } => {
                assert!(pending.remove(call), "unexpected terminal error for {call}");
                errors += 1;
            }
            _ => {}
        }
    }
    assert_eq!(errors, 256);
    assert!(pending.is_empty());
    assert_eq!(engine.stream_governor_metrics()[0].tools.active, 0);
    assert_eq!(loaded.shutdown().await.finish_status, Some(STATUS_OK));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v3_tool_effects_resolve_static_and_secondary_symlinks() -> anyhow::Result<()> {
    let prepared = super::conformance::prepare_tool_batch();
    let (loaded, engine, agent, session, dir) = tool_batch_fixture(
        &prepared,
        vec![
            json!({"static": true, "n": 0}),
            json!({"static": true, "n": 1}),
        ],
    )
    .await?;
    std::fs::write(dir.path().join("real.txt"), "original")?;
    std::os::unix::fs::symlink("real.txt", dir.path().join("alias.txt"))?;
    let finish = tokio::time::timeout(
        Duration::from_secs(15),
        engine.run_turn(session, &agent, CancellationToken::new()),
    )
    .await??;
    assert_eq!(finish, hya_native_v3_wire::domain::FinishReason::Stop);
    let events = engine.replay(session).await?;
    let conduits: Vec<_> = events
        .iter()
        .filter_map(|row| match &row.event {
            hya_native_v3_wire::domain::Event::ToolResult { output, .. } => {
                output["conduit"].as_u64()
            }
            _ => None,
        })
        .collect();
    assert_eq!(conduits.len(), 2);
    assert_ne!(conduits[0], conduits[1]);
    loaded.shutdown().await;

    let (loaded, engine, agent, session, dir) =
        tool_batch_fixture(&prepared, vec![json!({"late": true})]).await?;
    std::fs::write(dir.path().join("real.txt"), "original")?;
    std::os::unix::fs::symlink("real.txt", dir.path().join("alias.txt"))?;
    let finish = tokio::time::timeout(
        Duration::from_secs(15),
        engine.run_turn(session, &agent, CancellationToken::new()),
    )
    .await??;
    assert_eq!(finish, hya_native_v3_wire::domain::FinishReason::Stop);
    let events = engine.replay(session).await?;
    assert!(
        events.iter().any(|row| matches!(
            row.event,
            hya_native_v3_wire::domain::Event::FilesChanged { .. }
        )),
        "{:?}",
        events
            .iter()
            .filter_map(|row| match &row.event {
                hya_native_v3_wire::domain::Event::ToolError { message_text, .. } =>
                    Some(message_text),
                _ => None,
            })
            .collect::<Vec<_>>()
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("real.txt"))?,
        "written through secondary reservation"
    );
    assert_eq!(engine.stream_governor_metrics()[0].tools.active, 0);
    loaded.shutdown().await;
    Ok(())
}
