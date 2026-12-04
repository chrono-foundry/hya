use super::*;
use hya_native_v3_wire::domain::{MessageId, SessionId};
use hya_native_v3_wire::{
    dispatch::bundle::{admission, commit_observer},
    wire::bundle,
};
use tokio_util::sync::CancellationToken;

pub(super) async fn cancellable<T>(
    call: &Incoming,
    run: impl AsyncFnOnce(CancellationToken) -> std::result::Result<T, abi::HostError>,
) -> Result<T> {
    let cancel = CancellationToken::new();
    let _cancel_on_drop = cancel.clone().drop_guard();
    let future = run(cancel.clone());
    tokio::pin!(future);
    tokio::select! {
        result = &mut future => result.map_err(host_error),
        _ = call.cancelled() => {
            cancel.cancel();
            let _ = future.await;
            Err(STATUS_CANCELLED.into())
        }
    }
}

struct Admission {
    call: Incoming,
    request: bundle::AdmitRequest,
    session: SessionId,
}

#[async_trait::async_trait]
impl abi::TurnAdmission for Admission {
    async fn admit(&self) -> std::result::Result<Option<MessageId>, abi::HostError> {
        let response = async {
            let peer = self.call.peer(admission::ID, self.request.handle)?;
            let (outbound, running) = peer.invoke(
                admission::ADMIT,
                self.call.options,
                Packet::new(self.request.clone()),
                Some(self.session),
            )?;
            let id = running.id();
            let reply = tokio::select! {
                reply = running.wait() => reply,
                _ = self.call.cancelled() => {
                    outbound.cancel(id);
                    return Err(STATUS_CANCELLED.into());
                }
            };
            bounded(Result::<Encoded<Attachment>>::from(reply)?)?
                .decode::<bundle::AdmitResponse>(self.call.options.encoding)?
                .message
                .message_id
                .as_deref()
                .map(parse)
                .transpose()
        }
        .await;
        response.map_err(|err: CallError| match err.code {
            STATUS_CANCELLED => abi::HostError::Cancelled,
            STATUS_INVALID_ARGUMENT => abi::HostError::InvalidInput(err.to_string()),
            STATUS_ABORTED => abi::HostError::Conflict(err.to_string()),
            STATUS_PERMISSION_DENIED => abi::HostError::PermissionDenied(err.to_string()),
            _ => abi::HostError::Unavailable(err.to_string()),
        })
    }
}

impl Incoming {
    pub(super) fn commit_receipt(
        &self,
        receipt_id: u64,
        staging_token: u64,
    ) -> Result<Box<dyn FnOnce() + Send>> {
        let peer = self.peer(commit_observer::ID, receipt_id)?.clone();
        let options = super::super::CallOptions {
            context_token: 0,
            ..self.options
        };
        Ok(Box::new(move || {
            let request = Packet::new(bundle::CommitNotice {
                receipt_id,
                staging_token,
            });
            let result = peer.invoke(commit_observer::COMMITTED, options, request, None);
            match result {
                Ok((_, running)) => {
                    peer.runtime.spawn(async move {
                        let reply = running.wait().await;
                        if reply.code != STATUS_OK {
                            tracing::warn!(
                                receipt_id,
                                status = reply.code,
                                "commit observer failed"
                            );
                        }
                    });
                }
                Err(err) => tracing::warn!(receipt_id, %err, "commit observer unavailable"),
            }
        }))
    }
}

impl Services {
    async fn turn(
        &self,
        input: &h::TurnStartInput,
        metadata: Option<Value>,
    ) -> Result<abi::TurnStartRequest> {
        let session = parse(&input.session)?;
        let actor_claim = self.fence(input.actor_claim.as_ref()).await?;
        if actor_claim.is_some_and(|claim| claim.actor_id != session) {
            return Err(invalid("fence belongs to a different turn session"));
        }
        Ok(abi::TurnStartRequest {
            session,
            actor_claim,
            prompt: input.prompt.clone(),
            agent: input.agent.clone().map(Into::into),
            model: input.model.as_ref().map(model_ref),
            system_override: input.system_override.clone(),
            metadata,
            guidance: input.guidance.clone(),
            route: input.route.as_ref().map(decode_route).transpose()?,
            start: match h::TurnStart::try_from(input.start) {
                Ok(h::TurnStart::Always | h::TurnStart::Unspecified) => abi::TurnStart::Always,
                Ok(h::TurnStart::IfIdle) => abi::TurnStart::IfIdle,
                _ => return Err(invalid("invalid turn start mode")),
            },
        })
    }
}

fn turn_outcome(value: abi::TurnOutcome) -> Response<h::TurnOutcome> {
    use abi::TurnRouteFailureClass as Failure;
    let mut reply = Packet::<h::TurnOutcome, _>::default();
    let (output_text, output_body) = text(&mut reply, &value.output_text)?;
    reply.message = h::TurnOutcome {
        session: value.session.to_string(),
        message_id: value.message_id.map(|id| id.to_string()),
        finish_reason: value.finish_reason.map_or(0, finish),
        output_text,
        output_body,
        error: value.error,
        route_outcomes: value
            .route_outcomes
            .into_iter()
            .map(|outcome| h::RouteOutcome {
                step: outcome.step,
                candidate_index: outcome.candidate_index,
                model: Some(model(&outcome.model)),
                reasoning: outcome.reasoning,
                failure_class: (match outcome.failure_class {
                    Failure::None => h::RouteFailureClass::None,
                    Failure::Transport => h::RouteFailureClass::Transport,
                    Failure::RateLimited => h::RouteFailureClass::RateLimited,
                    Failure::Server => h::RouteFailureClass::Server,
                    Failure::UnknownModel => h::RouteFailureClass::UnknownModel,
                    Failure::Auth => h::RouteFailureClass::Auth,
                    Failure::Incompatible => h::RouteFailureClass::Incompatible,
                    Failure::Http => h::RouteFailureClass::Http,
                    Failure::Decode => h::RouteFailureClass::Decode,
                    Failure::Internal => h::RouteFailureClass::Internal,
                    Failure::Aborted => h::RouteFailureClass::Aborted,
                    Failure::Cancelled => h::RouteFailureClass::Cancelled,
                }) as i32,
            })
            .collect(),
    };
    Ok(reply)
}

pub(super) fn encode_route(route: abi::ResolvedModelRoute) -> h::ResolvedModelRoute {
    h::ResolvedModelRoute {
        selected_index: route.selected_index as u64,
        candidates: route
            .candidates
            .into_iter()
            .map(|entry| h::ModelRouteEntry {
                model: Some(model(&entry.model)),
                reasoning: Some(entry.reasoning),
            })
            .collect(),
    }
}

fn decode_route(route: &h::ResolvedModelRoute) -> Result<abi::ResolvedModelRoute> {
    let selected_index =
        usize::try_from(route.selected_index).map_err(|_| invalid("invalid route index"))?;
    if selected_index >= route.candidates.len() {
        return Err(invalid("invalid route index"));
    }
    Ok(abi::ResolvedModelRoute {
        selected_index,
        candidates: route
            .candidates
            .iter()
            .map(|entry| {
                Ok(abi::ResolvedModelRouteCandidate {
                    model: model_ref(required(entry.model.as_ref(), "model")?),
                    reasoning: required(entry.reasoning.clone(), "resolved reasoning")?,
                })
            })
            .collect::<Result<_>>()?,
    })
}

impl turn_runner::Handler<Incoming, Attachment> for Services {
    async fn run_turn(
        &self,
        call: &Incoming,
        req: Request<h::TurnStartInput>,
    ) -> Response<h::TurnOutcome> {
        let request = self
            .turn(&req.message, decode_body(&req, &req.message.metadata)?)
            .await?;
        turn_outcome(
            cancellable(call, |cancel| {
                self.host.turn_runner().run_turn(request, cancel)
            })
            .await?,
        )
    }

    async fn run_turn_with_admission(
        &self,
        call: &Incoming,
        req: Request<h::RunTurnWithAdmissionRequest>,
    ) -> Response<h::TurnOutcome> {
        let handle = req.message.admission_handle;
        call.peer(admission::ID, handle)?;
        let input = required(req.message.turn.as_ref(), "turn")?;
        let request = self
            .turn(input, decode_body(&req, &input.metadata)?)
            .await?;
        let admission = Arc::new(Admission {
            call: call.clone(),
            session: request.session,
            request: bundle::AdmitRequest {
                handle,
                session: input.session.clone(),
                fence: input.actor_claim.clone(),
            },
        });
        turn_outcome(
            cancellable(call, |cancel| {
                self.host
                    .turn_runner()
                    .run_turn_with_admission(request, admission, cancel)
            })
            .await?,
        )
    }

    async fn stop_fenced_sidecar(
        &self,
        _: &Incoming,
        req: Request<w::SessionFence>,
    ) -> Response<w::Empty> {
        let claim = required(self.fence(Some(&req.message)).await?, "session fence")?;
        self.host
            .turn_runner()
            .stop_fenced_sidecar(claim)
            .await
            .map_err(host_error)?;
        Ok(Packet::default())
    }

    async fn spawn_session_and_run(
        &self,
        call: &Incoming,
        req: Request<h::SpawnSessionAndRunRequest>,
    ) -> Response<h::TurnOutcome> {
        let input = &req.message;
        let request = abi::TurnSpawnRequest {
            parent: input.parent.as_deref().map(parse).transpose()?,
            agent: input.agent.clone().into(),
            model: input.model.as_ref().map(model_ref),
            workdir: input.workdir.clone().map(path),
            title: input.title.clone(),
            prompt: input.prompt.clone(),
            metadata: decode_body(&req, &input.metadata)?,
        };
        turn_outcome(
            cancellable(call, |cancel| {
                self.host
                    .turn_runner()
                    .spawn_session_and_run(request, cancel)
            })
            .await?,
        )
    }

    async fn cancel_turn(
        &self,
        _: &Incoming,
        req: Request<h::CancelTurnRequest>,
    ) -> Response<h::CancelTurnResponse> {
        let signalled = self
            .host
            .turn_runner()
            .cancel_turn(parse(&req.message.session)?, req.message.reason)
            .await
            .map_err(host_error)?;
        Ok(Packet::new(h::CancelTurnResponse { signalled }))
    }

    async fn turn_status(
        &self,
        _: &Incoming,
        req: Request<w::SessionRef>,
    ) -> Response<h::TurnStatusResponse> {
        let status = self
            .host
            .turn_runner()
            .turn_status(parse(&req.message.session)?)
            .await
            .map_err(host_error)?;
        let (state, diagnostic) = match status {
            abi::TurnStatus::Idle => (h::TurnState::Idle, None),
            abi::TurnStatus::Running => (h::TurnState::Running, None),
            abi::TurnStatus::Completed => (h::TurnState::Completed, None),
            abi::TurnStatus::Cancelled => (h::TurnState::Cancelled, None),
            abi::TurnStatus::Failed(err) => (h::TurnState::Failed, Some(err)),
        };
        Ok(Packet::new(h::TurnStatusResponse {
            state: state as i32,
            diagnostic,
        }))
    }

    async fn user_text(
        &self,
        _: &Incoming,
        req: Request<h::UserTextRequest>,
    ) -> Response<h::UserTextResponse> {
        let value = self
            .host
            .turn_runner()
            .user_text(parse(&req.message.session)?, req.message.text)
            .await
            .map_err(host_error)?;
        let mut reply = Packet::<h::UserTextResponse, _>::default();
        (reply.message.text, reply.message.text_body) = text(&mut reply, &value)?;
        Ok(reply)
    }

    async fn drain_cause(
        &self,
        _: &Incoming,
        _: Request<w::Empty>,
    ) -> Response<h::DrainCauseResponse> {
        Ok(Packet::new(h::DrainCauseResponse {
            cause: self.host.turn_runner().drain_cause().map(cause),
        }))
    }
}
