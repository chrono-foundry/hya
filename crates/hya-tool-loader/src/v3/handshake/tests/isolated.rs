use hya_native_v3_wire::bundle_runtime::{self, Config, Request, Response};
use hya_tool::deadline;
use prost::Message as _;
use wire::host::{
    DeadlineStage, MarkNotifiedRequest, RegisterJobRequest, RegisterJobResponse, TakeNoticeResponse,
};

use super::*;
use crate::{Attachment, CallOptions, Payload, Reply, Slab};

const ID: &str = "acme/isolated";
const VERSION: &str = "1.0.0";

unsafe extern "C" fn isolated_entry(
    host: *const ffi::HostTable,
    output: *mut ffi::BundleTable,
) -> ffi::StatusCode {
    unsafe {
        bundle_runtime::enter(ID, host, output, || Config {
            concurrency: wire::handshake::Concurrency::Concurrent,
            bootstrap_encoding: ffi::ENCODING_PROTOBUF,
            dispatch: Box::new(|request| Box::pin(serve(request))),
        })
    }
}

async fn serve(mut request: Request<'_>) -> Response {
    assert_eq!(std::thread::current().name(), Some("hya-v3:acme/isolated"));
    assert_eq!(tokio::runtime::Handle::current().metrics().num_workers(), 2);
    match (request.interface, request.method) {
        (dispatch::INTERFACE_HANDSHAKE, dispatch::HANDSHAKE_DESCRIBE) => Response::ok(
            DescribeResponse {
                bundle_id: ID.into(),
                bundle_version: VERSION.into(),
                encodings: vec![ffi::ENCODING_PROTOBUF as i32],
                concurrency: wire::handshake::Concurrency::Concurrent as i32,
                requires: control::INTERFACES
                    .iter()
                    .map(|(name, _, rev)| wire::handshake::InterfaceRequirement {
                        interface: (*name).into(),
                        min_revision: *rev,
                        ..Default::default()
                    })
                    .collect(),
                optional: vec![wire::handshake::InterfaceRequirement {
                    interface: "hya.native.v3.host.SessionStore".into(),
                    min_revision: 1,
                    ..Default::default()
                }],
                ..Default::default()
            }
            .encode_to_vec(),
        ),
        (dispatch::INTERFACE_HANDSHAKE, dispatch::HANDSHAKE_NEGOTIATE) => Response::ok(vec![]),
        (dispatch::INTERFACE_BUNDLE_API, 1) => {
            request.frame(1, b"frame").await.unwrap();
            panic!("bundle stream");
        }
        (dispatch::INTERFACE_BUNDLE_API, 2) => {
            request.frame(1, b"frame").await.unwrap();
            request.cancelled().await;
            Response::status(ffi::STATUS_CANCELLED)
        }
        (dispatch::INTERFACE_BUNDLE_API, 3 | 4) => {
            let mode = request.method;
            let register = request.call_host(
                dispatch::INTERFACE_BACKGROUND_JOBS,
                dispatch::BACKGROUND_JOBS_REGISTER,
                request.payload.clone(),
            );
            if mode == 3 {
                // Admit on the C table, then abandon the reverse result.
                let mut register = std::pin::pin!(register);
                let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
                let _ = std::future::Future::poll(register.as_mut(), &mut cx);
                return Response::ok(vec![]);
            }
            let reply = register.await;
            assert_eq!(reply.code, ffi::STATUS_OK);
            assert_ne!(
                RegisterJobResponse::decode(reply.payload.as_slice())
                    .unwrap()
                    .pid,
                0
            );
            panic!("after Register");
        }
        (dispatch::INTERFACE_SERVICE, dispatch::SERVICE_HEALTH) => {
            if request.payload == b"panic" {
                panic!("bundle service");
            }
            Response::ok(vec![])
        }
        (dispatch::INTERFACE_DRIVER, dispatch::DRIVER_RUN) => echo_clock(&request, 0),
        (dispatch::INTERFACE_TOOL, dispatch::TOOL_SUBMIT_BATCH)
        | (dispatch::INTERFACE_HOOK, dispatch::HOOK_INTERCEPT) => {
            assert_eq!(
                request.attachments.first().map(|a| a.bytes.as_slice()),
                (request.payload == b"panic").then_some(b"clean up".as_slice())
            );
            if request.payload == b"panic" {
                panic!("bundle tool or hook");
            }
            if request.payload == b"reverse panic" {
                return request
                    .call_host(dispatch::INTERFACE_SESSION_STORE, 1, vec![])
                    .await;
            }
            let (method, payload) = if request.payload == b"mark final" {
                (
                    dispatch::DEADLINE_SERVICE_MARK_NOTIFIED,
                    MarkNotifiedRequest {
                        stage: DeadlineStage::Final as i32,
                    }
                    .encode_to_vec(),
                )
            } else {
                (dispatch::DEADLINE_SERVICE_TAKE_NOTICE, vec![])
            };
            let reply = request
                .call_host(dispatch::INTERFACE_DEADLINE_SERVICE, method, payload)
                .await;
            if reply.code != ffi::STATUS_OK {
                return reply;
            }
            let notice = TakeNoticeResponse::decode(reply.payload.as_slice())
                .unwrap()
                .stage;
            echo_clock(&request, notice)
        }
        _ => Response::status(ffi::STATUS_UNIMPLEMENTED),
    }
}

fn echo_clock(request: &Request, notice: i32) -> Response {
    let mut response = request.context.deadline_mono_ns.to_le_bytes().to_vec();
    response.extend(request.context.budget_ns.to_le_bytes());
    response.extend(notice.to_le_bytes());
    Response::ok(response)
}

fn load_isolated(rpc: HostRpc) -> LoadedV3 {
    load_entry(isolated_entry, ID, VERSION, false, rpc, BOOTSTRAP_TIMEOUT).unwrap()
}

fn options(interface_id: u32, method_id: u32) -> CallOptions {
    CallOptions {
        interface_id,
        method_id,
        encoding: ffi::ENCODING_PROTOBUF,
        deadline_mono_ns: 0,
        budget_ns: 0,
        context_token: 0,
    }
}

#[tokio::test]
async fn bundle_and_host_panics_are_call_local() {
    let loaded = load_isolated(HostRpc {
        interfaces: vec![(
            "hya.native.v3.host.SessionStore",
            dispatch::INTERFACE_SESSION_STORE,
            1,
        )],
        dispatch: Some(Arc::new(|call, _| {
            Box::pin(async move {
                assert_eq!(std::thread::current().name(), Some("hya-native-v3"));
                call.export_handle(Arc::new(42)).unwrap();
                tokio::task::yield_now().await;
                panic!("host dispatch");
            })
        })),
    });
    let client = loaded.client();
    let good = options(dispatch::INTERFACE_SERVICE, dispatch::SERVICE_HEALTH);
    let tool = options(dispatch::INTERFACE_TOOL, dispatch::TOOL_SUBMIT_BATCH);
    let hook = options(dispatch::INTERFACE_HOOK, dispatch::HOOK_INTERCEPT);

    let tested = async {
        let mut calls = Vec::new();
        for options in [tool, hook, good] {
            let attachments = if options.interface_id == dispatch::INTERFACE_SERVICE {
                vec![]
            } else {
                vec![Attachment::Slab(Slab::new(
                    ffi::MEDIA_OPAQUE,
                    Box::from(&b"clean up"[..]),
                ))]
            };
            calls.push(
                client
                    .invoke(
                        options,
                        Payload {
                            message: b"panic".to_vec(),
                            attachments,
                        },
                        None,
                    )
                    .unwrap(),
            );
        }
        calls.push(
            client
                .invoke(
                    tool,
                    Payload {
                        message: b"reverse panic".to_vec(),
                        ..Payload::default()
                    },
                    None,
                )
                .unwrap(),
        );
        let stream = client
            .invoke(
                options(dispatch::INTERFACE_BUNDLE_API, 1),
                Payload::default(),
                Some(Box::new(|_| {})),
            )
            .unwrap();
        assert_eq!(client.grant(stream.id(), 1), ffi::STATUS_OK);
        calls.push(stream);
        let panicking_consumer = client
            .invoke(
                options(dispatch::INTERFACE_BUNDLE_API, 2),
                Payload::default(),
                Some(Box::new(|_| panic!("host frame consumer"))),
            )
            .unwrap();
        assert_eq!(client.grant(panicking_consumer.id(), 1), ffi::STATUS_OK);
        calls.push(panicking_consumer);

        let good_call = client.invoke(good, Payload::default(), None).unwrap();
        assert_eq!(good_call.wait().await.code, ffi::STATUS_OK);
        let payloads = [
            "bundle tool or hook",
            "bundle tool or hook",
            "bundle service",
            "host dispatch",
            "bundle stream",
            "host frame consumer",
        ];
        for (call, panic) in calls.into_iter().zip(payloads) {
            let reply = call.wait().await;
            assert_eq!(reply.code, ffi::STATUS_INTERNAL, "{reply:?}");
            assert_eq!(reply.message, format!("panic in bundle {ID}: {panic}"));
        }
        assert_eq!(
            client
                .invoke(good, Payload::default(), None)
                .unwrap()
                .wait()
                .await
                .code,
            ffi::STATUS_OK
        );
        let report = loaded.shutdown().await;
        assert_eq!(report.finish_status, Some(ffi::STATUS_OK));
        assert_eq!((report.leaked_handles, report.leaked_slabs), (0, 0));
    };
    tokio::time::timeout(Duration::from_secs(10), tested)
        .await
        .unwrap();
}

#[tokio::test]
async fn tool_hook_and_driver_receive_clock_and_share_session_notices() {
    let run =
        deadline::install_scoped_with_elapsed(Duration::from_secs(1000), Duration::from_secs(660));
    let loaded = load_isolated(HostRpc::default());
    let client = loaded.client();
    let session = hya_proto::SessionId::new();
    let other = hya_proto::SessionId::new();
    let tool = options(dispatch::INTERFACE_TOOL, dispatch::TOOL_SUBMIT_BATCH);
    let hook = options(dispatch::INTERFACE_HOOK, dispatch::HOOK_INTERCEPT);
    let driver = options(dispatch::INTERFACE_DRIVER, dispatch::DRIVER_RUN);
    let call = |session, options, message: &[u8]| {
        client
            .invoke_for_session(
                session,
                options,
                Payload {
                    message: message.into(),
                    ..Payload::default()
                },
                None,
            )
            .unwrap()
    };
    // Each invocation has a fresh call scope, as it would in a later turn.
    let one = call(session, tool, b"").wait().await;
    assert_eq!(run.take_notice(session), None);
    let two = call(session, hook, b"").wait().await;
    let clock = |reply: Reply| {
        assert_eq!(reply.code, ffi::STATUS_OK, "{reply:?}");
        let deadline = u64::from_le_bytes(reply.payload.message[..8].try_into().unwrap());
        let budget = u64::from_le_bytes(reply.payload.message[8..16].try_into().unwrap());
        assert!(deadline > 0);
        assert_eq!(budget, 1_000_000_000_000);
        (
            deadline,
            DeadlineStage::try_from(i32::from_le_bytes(
                reply.payload.message[16..].try_into().unwrap(),
            ))
            .unwrap(),
        )
    };
    let (first_deadline, first_notice) = clock(one);
    let (second_deadline, second_notice) = clock(two);
    assert!(first_deadline.abs_diff(second_deadline) < 1_000_000_000);
    assert_eq!(first_notice, DeadlineStage::WrapUp);
    assert_eq!(second_notice, DeadlineStage::Unspecified);
    assert_eq!(
        clock(call(session, driver, b"").wait().await).1,
        DeadlineStage::Unspecified
    );
    assert_eq!(
        clock(call(other, hook, b"").wait().await).1,
        DeadlineStage::WrapUp
    );
    assert_eq!(
        clock(call(other, tool, b"mark final").wait().await).1,
        DeadlineStage::Unspecified
    );

    run.advance_clock(Duration::from_secs(250));
    assert_eq!(run.take_notice(other), None);
    assert_eq!(
        clock(call(session, hook, b"").wait().await).1,
        DeadlineStage::Final
    );
    assert_eq!(
        clock(call(session, tool, b"").wait().await).1,
        DeadlineStage::Unspecified
    );
    assert_eq!(
        clock(call(other, hook, b"").wait().await).1,
        DeadlineStage::Unspecified
    );
    assert_eq!(
        client
            .invoke(hook, Payload::default(), None)
            .unwrap()
            .wait()
            .await
            .code,
        ffi::STATUS_PERMISSION_DENIED
    );
    assert_eq!(loaded.shutdown().await.finish_status, Some(ffi::STATUS_OK));
}

#[tokio::test]
async fn abandoned_registration_and_panic_cannot_orphan_a_child() {
    for (method, status) in [(3, ffi::STATUS_OK), (4, ffi::STATUS_INTERNAL)] {
        let loaded = load_isolated(HostRpc::default());
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("pid");
        let reply = loaded
            .client()
            .invoke(
                options(dispatch::INTERFACE_BUNDLE_API, method),
                Payload {
                    message: RegisterJobRequest {
                        program: "sh".into(),
                        args: vec![
                            "-c".into(),
                            r#"printf '%s\n' "$$" > "$1"; exec sleep 15"#.into(),
                            "test-child".into(),
                            pid_file.display().to_string(),
                        ],
                    }
                    .encode_to_vec(),
                    ..Payload::default()
                },
                None,
            )
            .unwrap()
            .wait()
            .await;
        assert_eq!(reply.code, status);
        let pid: i32 = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(pid) = std::fs::read_to_string(&pid_file)
                    .ok()
                    .and_then(|value| value.trim().parse().ok())
                {
                    break pid;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        struct KillChild(i32);
        impl Drop for KillChild {
            fn drop(&mut self) {
                unsafe {
                    libc::kill(self.0, libc::SIGKILL);
                }
            }
        }
        let guard = KillChild(pid);
        assert_eq!(unsafe { libc::kill(pid, 0) }, 0);
        let report = tokio::time::timeout(Duration::from_secs(5), loaded.shutdown())
            .await
            .unwrap();
        assert_eq!(report.finish_status, Some(ffi::STATUS_OK));
        assert_eq!(unsafe { libc::kill(pid, 0) }, -1);
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ESRCH)
        );
        std::mem::forget(guard);
    }
}

#[tokio::test]
async fn dynamically_loaded_cpp_exception_is_reported_without_unwinding() {
    let dir = tempfile::tempdir().unwrap();
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let library = dir
        .path()
        .join(format!("exception{}", std::env::consts::DLL_SUFFIX));
    let result = std::process::Command::new("c++")
        .args([
            "-std=c++17",
            "-shared",
            "-fPIC",
            "-Wall",
            "-Wextra",
            "-Werror",
            "-I",
        ])
        .arg(root.join("../hya-native-v3-wire/include"))
        .arg(root.join("tests/fixtures/v3_exception.cc"))
        .arg("-o")
        .arg(&library)
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let image = std::fs::read(library).unwrap();
    let loaded = load(
        &image,
        &digest(&image),
        "acme/cpp",
        VERSION,
        false,
        HostRpc::default(),
    )
    .unwrap();
    let client = loaded.client();
    let mut tool = options(dispatch::INTERFACE_TOOL, dispatch::TOOL_SUBMIT_BATCH);
    tool.encoding = ffi::ENCODING_PROTOJSON;
    let failed = client
        .invoke(
            tool,
            Payload {
                message: b"{}".to_vec(),
                ..Payload::default()
            },
            None,
        )
        .unwrap();
    let fine = client.invoke(tool, Payload::default(), None).unwrap();
    let reply = failed.wait().await;
    assert_eq!(reply.code, ffi::STATUS_INTERNAL);
    assert_eq!(reply.message, "panic in bundle acme/cpp: C++ exception");
    assert_eq!(fine.wait().await.code, ffi::STATUS_OK);
    assert_eq!(loaded.shutdown().await.finish_status, Some(ffi::STATUS_OK));
}
