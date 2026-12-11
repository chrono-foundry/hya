//! Native ABI v3 CLI driver and Global and Session BundleApi endpoints.

use hya_bundle_sdk::conversion::{decode_body, json as attach_json};
use hya_bundle_sdk::dispatch::bundle::{bundle_api, driver, service};
use hya_bundle_sdk::serde_json::{Value, json};
use hya_bundle_sdk::status::{STATUS_INTERNAL, STATUS_INVALID_ARGUMENT, STATUS_NOT_FOUND};
use hya_bundle_sdk::wire::{
    self as w, bundle as b,
    handshake::{
        Concurrency, DescribeResponse, Export, InterfaceRequirement, Registration, registration,
    },
};
use hya_bundle_sdk::{AttachmentData, BundleAuthor, CallContext, CallError, Packet, Router};

type Reply<M> = Result<Packet<M, AttachmentData>, CallError>;

struct Example;

impl BundleAuthor for Example {
    fn new() -> Self {
        if let Some(path) = std::env::var_os("HYA_TEST_BUNDLE_LOAD_MARKER") {
            std::fs::write(path, b"loaded")
                .unwrap_or_else(|e| panic!("write bundle load marker: {e}"));
        }
        Self
    }

    fn describe(&self) -> DescribeResponse {
        DescribeResponse {
            concurrency: Concurrency::Concurrent as i32,
            exports: vec![
                Export {
                    interface: "hya.native.v3.bundle.Driver".into(),
                    interface_id: driver::ID,
                    revision: driver::REVISION,
                    handle: 1,
                    name: "echo".into(),
                    ..Default::default()
                },
                Export {
                    interface: "hya.native.v3.bundle.Service".into(),
                    interface_id: service::ID,
                    revision: service::REVISION,
                    handle: 3,
                    name: "probe".into(),
                    ..Default::default()
                },
            ],
            optional: vec![InterfaceRequirement {
                interface: "hya.native.v3.host.CatalogReader".into(),
                min_revision: 2,
                ..Default::default()
            }],
            registrations: vec![Registration {
                handle: 2,
                interface_id: bundle_api::ID,
                descriptor: Some(registration::Descriptor::Api(b::ApiRegistration {
                    endpoints: vec![
                        b::Endpoint {
                            id: "status".into(),
                            method: w::HttpMethod::Post as i32,
                            scope: b::ApiScope::Global as i32,
                            path: "/status".into(),
                            description: "Report the example bundle's status.".into(),
                        },
                        b::Endpoint {
                            id: "session".into(),
                            method: w::HttpMethod::Post as i32,
                            scope: b::ApiScope::Session as i32,
                            path: "/session".into(),
                            description: "Report the session the call is bound to.".into(),
                        },
                    ],
                })),
            }],
            ..Default::default()
        }
    }

    fn route(router: &mut Router<Self>) {
        hya_bundle_sdk::register_interface!(router, driver);
        hya_bundle_sdk::register_interface!(router, bundle_api);
        hya_bundle_sdk::register_interface!(router, service);
    }
}

impl service::Handler<CallContext<'_>, AttachmentData> for Example {
    async fn start(
        &self,
        ctx: &CallContext<'_>,
        _: Packet<b::ExportRef, AttachmentData>,
    ) -> Reply<w::Empty> {
        if let Some(path) = std::env::var_os("HYA_TEST_BUNDLE_SERVICE_MARKER") {
            let context = runtime_context_json(ctx).await?;
            std::fs::write(path, context).map_err(|_| STATUS_INTERNAL)?;
        }
        Ok(Packet::default())
    }

    async fn stop(
        &self,
        _: &CallContext<'_>,
        _: Packet<b::StopRequest, AttachmentData>,
    ) -> Reply<w::Empty> {
        Ok(Packet::default())
    }

    async fn health(
        &self,
        _: &CallContext<'_>,
        _: Packet<b::ExportRef, AttachmentData>,
    ) -> Reply<b::HealthResponse> {
        Ok(Packet::new(b::HealthResponse {
            healthy: true,
            ..Default::default()
        }))
    }
}

impl driver::Handler<CallContext<'_>, AttachmentData> for Example {
    async fn run(
        &self,
        ctx: &CallContext<'_>,
        request: Packet<b::RunRequest, AttachmentData>,
    ) -> Reply<b::RunResponse> {
        let args: Value = decode_body(&request, &request.message.args)?.unwrap_or_default();
        if args["runtime_context"].as_bool() == Some(true) {
            return Ok(Packet::new(b::RunResponse {
                stdout: runtime_context_json(ctx).await?,
                ..Default::default()
            }));
        }
        let text = args["text"].as_str().ok_or_else(|| CallError {
            code: STATUS_INVALID_ARGUMENT,
            message: "`text` is required".into(),
            detail: Vec::new(),
        })?;
        let text = if args["loud"].as_bool() == Some(true) {
            text.to_uppercase()
        } else {
            text.to_owned()
        };
        let mut stdout = String::new();
        for _ in 0..args["times"].as_u64().unwrap_or(1) {
            stdout.push_str(&text);
            stdout.push('\n');
        }
        Ok(Packet::new(b::RunResponse {
            stdout,
            ..Default::default()
        }))
    }
}

impl bundle_api::Handler<CallContext<'_>, AttachmentData> for Example {
    async fn handle(
        &self,
        ctx: &CallContext<'_>,
        request: Packet<b::HandleRequest, AttachmentData>,
    ) -> Reply<w::BundleApiResult> {
        let body: Value = decode_body(&request, &request.message.body)?.unwrap_or_default();
        let args = &body["args"];
        let stdout = match request.message.api.as_str() {
            "session" => {
                // Exercise a routed call beyond the ordinary client request timeout.
                let delay = args["delay_ms"].as_u64().unwrap_or(0);
                std::thread::sleep(std::time::Duration::from_millis(delay));
                let session = request.message.session.as_deref().unwrap_or_default();
                let cwd = body["cwd"].as_str().unwrap_or_default();
                format!("session {session}\ncwd {cwd}\n")
            }
            "status" if args["runtime_context"].as_bool() == Some(true) => {
                runtime_context_json(ctx).await?
            }
            "status" => {
                let name = args["name"].as_str().unwrap_or("example");
                format!("{name}: ok\n")
            }
            _ => return Err(STATUS_NOT_FOUND.into()),
        };
        let mut reply = Packet::new(w::BundleApiResult {
            status: 200,
            ..Default::default()
        });
        reply.message.body = Some(attach_json(
            &mut reply,
            &json!({ "stdout": stdout, "stderr": "", "exit_code": 0 }),
        )?);
        Ok(reply)
    }
}

async fn runtime_context_json(ctx: &CallContext<'_>) -> Result<String, CallError> {
    let context = ctx.host().runtime_context().await?;
    Ok(json!({
        "profile": context.profile,
        "config_file": context.config_file,
        "config_dir": context.config_dir,
        "state_dir": context.state_dir,
        "profile_state_dir": context.profile_state_dir,
        "process_kind": context.process_kind().as_str_name(),
    })
    .to_string())
}

hya_bundle_sdk::export_native_bundle_v3!(Example, id = "hya/cli-driver-example", version = "1.0.0");
