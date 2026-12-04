use super::*;
use abi::HostBundleStorage as _;
use hya_native_v3_wire::domain::{ActorClaim, ActorEpoch, SESSION_FENCE_CLAIMS};
use hya_native_v3_wire::wire::stream;

const FENCE_NAMESPACE: &str = "hya.session.turn_fence";

fn claim_namespace(bundle: &str) -> &str {
    if bundle == FENCE_NAMESPACE {
        SESSION_FENCE_CLAIMS
    } else {
        bundle
    }
}

impl Services {
    pub(super) fn check_claim_request(&self, request: &abi::BundleClaimRequest) -> Result<()> {
        self.check_claim_namespace(&request.bundle, &request.metadata)?;
        if request.bundle == SESSION_FENCE_CLAIMS {
            let _: hya_native_v3_wire::domain::SessionId = parse(&request.resource_key)?;
            let _: hya_native_v3_wire::domain::OwnerRunId = decode_owner(&request.owner_id)?;
        }
        Ok(())
    }

    fn check_claim_namespace(&self, bundle: &str, metadata: &Value) -> Result<()> {
        let allowed = if bundle == SESSION_FENCE_CLAIMS {
            metadata.get("holder").and_then(Value::as_str) == Some(&self.bundle)
        } else {
            bundle == self.bundle
        };
        if !allowed {
            return Err(error(
                STATUS_PERMISSION_DENIED,
                format!("bundle {} cannot mutate claims in {bundle}", self.bundle),
            ));
        }
        Ok(())
    }

    pub(super) async fn check_claim_lease(&self, lease: &abi::BundleClaimLease) -> Result<()> {
        self.check_claim_namespace(&lease.bundle, &lease.metadata)?;
        if lease.bundle == SESSION_FENCE_CLAIMS {
            self.check_stored_holder(&lease.resource_key).await?;
        }
        Ok(())
    }

    async fn check_stored_holder(&self, key: &str) -> Result<abi::BundleClaimLease> {
        let lease = self
            .host
            .bundle_storage()
            .read_claim(SESSION_FENCE_CLAIMS, key)
            .await
            .map_err(host_error)?
            .ok_or_else(|| {
                error(
                    STATUS_FAILED_PRECONDITION,
                    "session fence is no longer active",
                )
            })?;
        self.check_claim_namespace(&lease.bundle, &lease.metadata)?;
        Ok(lease)
    }

    pub(super) async fn fence(
        &self,
        fence: Option<&w::SessionFence>,
    ) -> Result<Option<ActorClaim>> {
        let Some(fence) = fence else {
            return Ok(None);
        };
        if fence.holder_bundle != self.bundle {
            return Err(error(
                STATUS_PERMISSION_DENIED,
                "session fence holder does not match the caller",
            ));
        }
        // The ABI v2 store keys fences by the actor's session ID.
        let actor_id: hya_native_v3_wire::domain::SessionId = parse(if fence.actor.is_empty() {
            &fence.session
        } else {
            &fence.actor
        })?;
        if !fence.session.is_empty()
            && parse::<hya_native_v3_wire::domain::SessionId>(&fence.session)? != actor_id
        {
            return Err(invalid("fence session and actor differ"));
        }
        let live = self.check_stored_holder(&actor_id.to_string()).await?;
        let owner_run_id = decode_owner(&fence.owner_run_id)?;
        if live.epoch != fence.epoch || live.owner_id != owner_run_id.as_uuid().to_string() {
            return Err(error(STATUS_FAILED_PRECONDITION, "stale session fence"));
        }
        Ok(Some(ActorClaim {
            actor_id,
            epoch: ActorEpoch::from_storage(fence.epoch),
            owner_run_id,
        }))
    }
}

fn decode_owner(value: &str) -> Result<hya_native_v3_wire::domain::OwnerRunId> {
    serde_json::from_value(Value::String(value.to_owned())).map_err(|err| invalid(err.to_string()))
}

pub(super) fn decode_claim<M>(
    req: &Request<M>,
    claim: &h::ClaimRequest,
) -> Result<abi::BundleClaimRequest> {
    Ok(abi::BundleClaimRequest {
        bundle: claim_namespace(&claim.bundle).to_owned(),
        resource_key: claim.resource_key.clone(),
        owner_id: claim.owner_id.clone(),
        ttl_millis: claim.ttl_millis,
        metadata: body(req, &claim.metadata)?,
    })
}

pub(super) fn decode_lease<M>(
    req: &Request<M>,
    lease: &h::ClaimLease,
) -> Result<abi::BundleClaimLease> {
    Ok(abi::BundleClaimLease {
        bundle: claim_namespace(&lease.bundle).to_owned(),
        resource_key: lease.resource_key.clone(),
        owner_id: lease.owner_id.clone(),
        epoch: lease.epoch,
        expires_at_millis: lease.expires_at_millis,
        metadata: body(req, &lease.metadata)?,
    })
}

pub(super) fn encode_lease<M>(
    out: &mut Request<M>,
    lease: abi::BundleClaimLease,
) -> Result<h::ClaimLease> {
    Ok(h::ClaimLease {
        bundle: if lease.bundle == SESSION_FENCE_CLAIMS {
            FENCE_NAMESPACE.into()
        } else {
            lease.bundle
        },
        resource_key: lease.resource_key,
        owner_id: lease.owner_id,
        epoch: lease.epoch,
        expires_at_millis: lease.expires_at_millis,
        metadata: Some(json(out, &lease.metadata)?),
    })
}

fn encode_entry<M>(out: &mut Request<M>, entry: abi::BundleStateEntry) -> Result<h::StateEntry> {
    Ok(h::StateEntry {
        key: Some(h::StateKey {
            bundle: entry.bundle,
            scope: entry.scope,
            key: entry.key,
        }),
        value: Some(json(out, &entry.value)?),
        version: entry.version,
        updated_at_millis: entry.updated_at_millis,
    })
}

impl bundle_storage::Handler<Incoming, Attachment> for Services {
    async fn get_transient_state(
        &self,
        _: &Incoming,
        req: Request<h::TransientStateKey>,
    ) -> Response<h::GetTransientStateResponse> {
        let h::TransientStateKey {
            bundle,
            session,
            key,
        } = req.message;
        let value = self
            .scoped
            .get_transient_state(&bundle, parse(&session)?, &key)
            .map_err(host_error)?;
        let mut reply = Packet::<h::GetTransientStateResponse, _>::default();
        reply.message.value = value
            .as_ref()
            .map(|value| json(&mut reply, value))
            .transpose()?;
        Ok(reply)
    }

    async fn set_transient_state(
        &self,
        _: &Incoming,
        req: Request<h::SetTransientStateRequest>,
    ) -> Response<w::Empty> {
        let key = required(req.message.key.as_ref(), "transient state key")?;
        self.scoped
            .set_transient_state(
                &key.bundle,
                parse(&key.session)?,
                &key.key,
                decode_body(&req, &req.message.value)?,
            )
            .map_err(host_error)?;
        Ok(Packet::default())
    }

    async fn subscribe_transient_state(
        &self,
        call: &Incoming,
        req: Request<h::TransientStateKey>,
    ) -> Response<h::SubscribeTransientStateResponse> {
        call.require_counted()?;
        let h::TransientStateKey {
            bundle,
            session,
            key,
        } = req.message;
        let mut receiver = self
            .scoped
            .subscribe_transient_state(&bundle, parse(&session)?, &key)
            .map_err(host_error)?;
        let mut revision = 0;
        loop {
            call.wait_for_frame_credit().await?;
            let value = receiver.borrow_and_update().clone();
            let mut reply = Packet::new(stream::TransientState {
                bundle: bundle.clone(),
                session: session.clone(),
                key: key.clone(),
                value: None,
                revision,
            });
            reply.message.value = value
                .as_ref()
                .map(|value| json(&mut reply, value))
                .transpose()?;
            frame(call, reply).await?;
            tokio::select! {
                _ = call.cancelled() => return Err(STATUS_CANCELLED.into()),
                change = receiver.changed() => if change.is_err() { return Ok(Packet::default()); },
            }
            revision += 1;
        }
    }

    async fn get_state(
        &self,
        _: &Incoming,
        req: Request<h::StateKey>,
    ) -> Response<h::GetStateResponse> {
        let h::StateKey { bundle, scope, key } = req.message;
        let entry = self
            .scoped
            .get_state(&bundle, &scope, &key)
            .await
            .map_err(host_error)?;
        let mut reply = Packet::<h::GetStateResponse, _>::default();
        reply.message.entry = entry
            .map(|entry| encode_entry(&mut reply, entry))
            .transpose()?;
        Ok(reply)
    }

    async fn put_state(
        &self,
        _: &Incoming,
        req: Request<h::PutStateRequest>,
    ) -> Response<h::PutStateResponse> {
        let key = required(req.message.key.as_ref(), "state key")?;
        let entry = self
            .scoped
            .put_state(
                &key.bundle,
                &key.scope,
                &key.key,
                body(&req, &req.message.value)?,
                req.message.expected_version,
            )
            .await
            .map_err(host_error)?;
        let mut reply = Packet::<h::PutStateResponse, _>::default();
        reply.message.entry = Some(encode_entry(&mut reply, entry)?);
        Ok(reply)
    }

    async fn acquire_claim(
        &self,
        _: &Incoming,
        req: Request<h::ClaimRequest>,
    ) -> Response<h::ClaimLease> {
        let claim = decode_claim(&req, &req.message)?;
        self.check_claim_request(&claim)?;
        let lease = self
            .host
            .bundle_storage()
            .acquire_claim(claim)
            .await
            .map_err(host_error)?;
        let mut reply = Packet::default();
        reply.message = encode_lease(&mut reply, lease)?;
        Ok(reply)
    }

    async fn renew_claim(
        &self,
        _: &Incoming,
        req: Request<h::RenewClaimRequest>,
    ) -> Response<h::ClaimLease> {
        let lease = decode_lease(&req, required(req.message.lease.as_ref(), "lease")?)?;
        self.check_claim_lease(&lease).await?;
        let result = self
            .host
            .bundle_storage()
            .renew_claim(&lease, req.message.ttl_millis)
            .await
            .map_err(host_error)?;
        let mut reply = Packet::default();
        reply.message = encode_lease(&mut reply, result)?;
        Ok(reply)
    }

    async fn release_claim(&self, _: &Incoming, req: Request<h::ClaimLease>) -> Response<w::Empty> {
        let lease = decode_lease(&req, &req.message)?;
        self.check_claim_lease(&lease).await?;
        self.host
            .bundle_storage()
            .release_claim(&lease)
            .await
            .map_err(host_error)?;
        Ok(Packet::default())
    }

    async fn read_claim(
        &self,
        _: &Incoming,
        req: Request<h::ReadClaimRequest>,
    ) -> Response<h::ReadClaimResponse> {
        let lease = self
            .host
            .bundle_storage()
            .read_claim(
                claim_namespace(&req.message.bundle),
                &req.message.resource_key,
            )
            .await
            .map_err(host_error)?;
        let mut reply = Packet::<h::ReadClaimResponse, _>::default();
        reply.message.lease = lease
            .map(|lease| encode_lease(&mut reply, lease))
            .transpose()?;
        Ok(reply)
    }

    async fn list_claims(
        &self,
        _: &Incoming,
        req: Request<h::ListClaimsRequest>,
    ) -> Response<h::ListClaimsResponse> {
        let bundle = claim_namespace(&req.message.bundle);
        let mut leases = self
            .host
            .bundle_storage()
            .list_claims(bundle)
            .await
            .map_err(host_error)?;
        leases.sort_unstable_by(|a, b| a.resource_key.cmp(&b.resource_key));
        let (offset, max, key) = cursor(req.message.page.as_ref(), &(&self.bundle, bundle))?;
        let mut reply = Packet::new(h::ListClaimsResponse {
            leases: Vec::new(),
            next_cursor: next_cursor(key, offset.saturating_add(max), leases.len()),
        });
        for lease in leases.into_iter().skip(offset).take(max) {
            let wire = encode_lease(&mut reply, lease)?;
            reply.message.leases.push(wire);
        }
        Ok(reply)
    }
}
