//! Engine decision provider compiled solely against the public Bus SDK.
use hya_bus::bus::{self, ExecuteCapabilityRequest, ExecuteCapabilityResponse, provider};
use hya_bus::engine::{
    Message,
    retry::{
        FailureClass, FailurePhase, RetryRequest, RetryResponse,
        retry_response::{Decision, RetryAfter, Stop},
    },
    retry_decide,
    tools::ToolSelectionInput,
};
use hya_bus::status::*;
use hya_bus::wire::handshake::DescribeResponse;
use hya_bus::{AttachmentData, BundleAuthor, CallContext, CallError, Packet, Router};

use hya_bus::bus::{AcceptBusStreamRequest, AcceptBusStreamResponse};
use hya_bus::dispatch::bundle::service;

mod continuation;
mod decision_streams;
mod fold_planner;
mod reasoning;
mod routing;
mod tool_selection;
use decision_streams::Decisions;

impl BundleAuthor for Decisions {
    fn new() -> Self {
        Self::default()
    }

    fn describe(&self) -> DescribeResponse {
        let mut desc = DescribeResponse::default();
        bus::offer(&mut desc, 1, "retry", false, [retry_decide()]);
        bus::offer(
            &mut desc,
            4,
            "compaction",
            false,
            [hya_bus::engine::compaction_decide()],
        );
        bus::offer(
            &mut desc,
            6,
            "model",
            false,
            [hya_bus::engine::model_select()],
        );
        bus::offer(
            &mut desc,
            7,
            "fallback",
            false,
            [hya_bus::engine::fallback_select()],
        );
        bus::offer(
            &mut desc,
            8,
            "reasoning",
            false,
            [hya_bus::engine::reasoning_resolve()],
        );
        bus::offer(
            &mut desc,
            10,
            "continuation",
            false,
            [
                hya_bus::engine::continuation_after_round(),
                hya_bus::engine::continuation_after_turn(),
            ],
        );
        decision_streams::describe(&mut desc);
        desc
    }

    fn route(router: &mut Router<Self>) {
        hya_bus::register_interface!(router, provider);
        hya_bus::register_interface!(router, service);
    }
}

fn decide(bytes: &[u8]) -> Result<Vec<u8>, CallError> {
    let req = RetryRequest::decode(bytes).map_err(|_| STATUS_INVALID_ARGUMENT)?;
    // A field outside this operation's allowlist must fail the conformance case.
    if req.encode_to_vec() != bytes
        || req.retries_used >= req.max_retries
        || req.max_delay_ms != 60_000
        || req.failure_class() == FailureClass::Unspecified
        || req.failure_phase() == FailurePhase::Unspecified
    {
        return Err(STATUS_INVALID_ARGUMENT.into());
    }
    let delay = |delay_ms| Some(Decision::RetryAfter(RetryAfter { delay_ms }));
    let decision = match req.http_status {
        None if req.failure_class() == FailureClass::InterruptedBody
            && req.failure_phase() == FailurePhase::InStream
            && req.retries_used == 0 =>
        {
            delay(Some(0))
        }
        Some(429) if req.retry_after_ms == Some(15_000) && req.remaining_budget_ms.is_none() => {
            delay(Some(0))
        }
        Some(500) => None,
        Some(501) => delay(None),
        Some(502) => return Err(STATUS_PERMISSION_DENIED.into()),
        Some(503) => return Err(STATUS_INTERNAL.into()),
        Some(504) => delay(Some(req.max_delay_ms + 1)),
        None if req.retry_after_ms == Some(0) && req.remaining_budget_ms == Some(2000) => {
            delay(Some(1))
        }
        _ => Some(Decision::Stop(Stop {})),
    };
    Ok(RetryResponse { decision }.encode_to_vec())
}

impl provider::Handler<CallContext<'_>, AttachmentData> for Decisions {
    async fn open_stream(
        &self,
        _: &CallContext<'_>,
        req: Packet<AcceptBusStreamRequest, AttachmentData>,
    ) -> Result<Packet<AcceptBusStreamResponse, AttachmentData>, CallError> {
        let exact = if req.message.handle == decision_streams::BAD_ECHO {
            Some(hya_bus::engine::compaction_plan())
        } else {
            let exact = req.message.exact.clone();
            self.accept(req.message)?;
            exact
        };
        Ok(Packet::new(AcceptBusStreamResponse {
            accepted: true,
            exact,
        }))
    }

    async fn execute(
        &self,
        _: &CallContext<'_>,
        req: Packet<ExecuteCapabilityRequest, AttachmentData>,
    ) -> Result<Packet<ExecuteCapabilityResponse, AttachmentData>, CallError> {
        let msg = req.message;
        if msg.mount_point.is_some() || !req.attachments.is_empty() {
            return Err(STATUS_INVALID_ARGUMENT.into());
        }
        let payload = match msg.handle {
            1 if msg.exact == Some(retry_decide()) => decide(&msg.payload)?,
            6 if msg.exact == Some(hya_bus::engine::model_select()) => {
                routing::model(&msg.payload)?
            }
            7 if msg.exact == Some(hya_bus::engine::fallback_select()) => {
                routing::fallback(&msg.payload)?
            }
            9 if msg.exact == Some(hya_bus::engine::tools_select()) => {
                let input = ToolSelectionInput::decode(msg.payload.as_slice())
                    .map_err(|_| STATUS_INVALID_ARGUMENT)?;
                tool_selection::select(input, false)?.encode_to_vec()
            }
            8 if msg.exact == Some(hya_bus::engine::reasoning_resolve()) => {
                reasoning::resolve(&msg.payload)?
            }
            10 if msg.exact == Some(hya_bus::engine::continuation_after_round()) => {
                continuation::round(&msg.payload)?
            }
            10 if msg.exact == Some(hya_bus::engine::continuation_after_turn()) => {
                continuation::turn(&msg.payload)?
            }
            4 if msg.exact == Some(hya_bus::engine::compaction_decide()) => {
                fold_planner::decide(&msg.payload)?
            }
            _ => return Err(STATUS_INVALID_ARGUMENT.into()),
        };
        Ok(Packet::new(ExecuteCapabilityResponse {
            exact: msg.exact,
            payload,
            ..Default::default()
        }))
    }
}

hya_bus::export_native_bundle_v3!(Decisions, id = "test/bus-engine", version = "1.0.0");
