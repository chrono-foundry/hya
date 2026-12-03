use super::*;

const FENCE: &str = "hya.session.turn_fence";

#[derive(Clone, Default)]
pub(super) struct Claims(BTreeMap<(String, String), Claim>);

#[derive(Clone)]
struct Claim {
    lease: h::ClaimLease,
    metadata: serde_json::Value,
    released: bool,
}

fn namespace(name: &str) -> &str {
    if name == crate::SESSION_FENCE_CLAIMS {
        FENCE
    } else {
        name
    }
}

fn expiry(now: i64, ttl: u64) -> i64 {
    if ttl == 0 {
        i64::MAX
    } else {
        now.saturating_add(i64::try_from(ttl).unwrap_or(i64::MAX))
    }
}

fn owner(value: &str) -> Result<String> {
    Ok(parse::<uuid::Uuid>(value)?.to_string())
}

fn holder(metadata: &serde_json::Value) -> Option<&str> {
    metadata.get("holder").and_then(serde_json::Value::as_str)
}

fn check_scope(bundle: &str, namespace: &str, metadata: &serde_json::Value) -> Result<()> {
    let allowed = if namespace == FENCE {
        holder(metadata) == Some(bundle)
    } else {
        namespace == bundle
    };
    if !allowed {
        return Err(ffi::STATUS_PERMISSION_DENIED.into());
    }
    Ok(())
}

impl Claim {
    fn live(&self, now: i64) -> bool {
        !self.released
            && (self.lease.expires_at_millis == i64::MAX || self.lease.expires_at_millis > now)
    }

    fn encode<M>(&self, reply: &mut Packet<M, AttachmentData>) -> Result<h::ClaimLease> {
        let mut lease = self.lease.clone();
        lease.metadata = Some(json(reply, &self.metadata)?);
        Ok(lease)
    }

    fn matches(&self, lease: &h::ClaimLease) -> bool {
        self.lease.owner_id == lease.owner_id && self.lease.epoch == lease.epoch
    }
}

impl Claims {
    fn acquire(
        &mut self,
        bundle: &str,
        mut request: h::ClaimRequest,
        metadata: serde_json::Value,
        now: i64,
    ) -> Result<Claim> {
        request.bundle = namespace(&request.bundle).to_owned();
        check_scope(bundle, &request.bundle, &metadata)?;
        if request.resource_key.is_empty() || request.owner_id.trim().is_empty() {
            return Err(ffi::STATUS_INVALID_ARGUMENT.into());
        }
        if request.bundle == FENCE {
            let session: SessionId = parse(&request.resource_key)?;
            request.resource_key = session.to_string();
            request.owner_id = owner(&request.owner_id)?;
        }
        let key = (request.bundle.clone(), request.resource_key.clone());
        let epoch = match self.0.get(&key) {
            Some(claim) if claim.live(now) => return Err(ffi::STATUS_ABORTED.into()),
            Some(claim) => claim.lease.epoch + 1,
            None => 1,
        };
        let claim = Claim {
            lease: h::ClaimLease {
                bundle: request.bundle,
                resource_key: request.resource_key,
                owner_id: request.owner_id,
                epoch,
                expires_at_millis: expiry(now, request.ttl_millis),
                metadata: None,
            },
            metadata,
            released: false,
        };
        self.0.insert(key, claim.clone());
        Ok(claim)
    }

    fn validate_lease(
        &self,
        bundle: &str,
        lease: &h::ClaimLease,
        metadata: &serde_json::Value,
        now: i64,
    ) -> Result<()> {
        let space = namespace(&lease.bundle);
        check_scope(bundle, space, metadata)?;
        if space == FENCE {
            let claim = self
                .0
                .get(&(space.into(), lease.resource_key.clone()))
                .filter(|c| c.live(now))
                .ok_or(ffi::STATUS_FAILED_PRECONDITION)?;
            check_scope(bundle, space, &claim.metadata)?;
        }
        Ok(())
    }

    fn release(&mut self, lease: &h::ClaimLease) -> Result<()> {
        let claim = self
            .0
            .get_mut(&(namespace(&lease.bundle).into(), lease.resource_key.clone()))
            .filter(|stored| stored.matches(lease))
            .ok_or(ffi::STATUS_FAILED_PRECONDITION)?;
        claim.released = true;
        Ok(())
    }

    pub(super) fn check_fence(
        &self,
        bundle: &str,
        fence: Option<&w::SessionFence>,
        now: i64,
    ) -> Result<()> {
        let Some(fence) = fence else { return Ok(()) };
        if fence.holder_bundle != bundle {
            return Err(ffi::STATUS_PERMISSION_DENIED.into());
        }
        let actor = if fence.actor.is_empty() {
            &fence.session
        } else {
            &fence.actor
        };
        let actor: SessionId = parse(actor)?;
        if !fence.session.is_empty() && parse::<SessionId>(&fence.session)? != actor {
            return Err(ffi::STATUS_INVALID_ARGUMENT.into());
        }
        let claim = self
            .0
            .get(&(FENCE.into(), actor.to_string()))
            .filter(|claim| claim.live(now))
            .ok_or(ffi::STATUS_FAILED_PRECONDITION)?;
        check_scope(bundle, FENCE, &claim.metadata)?;
        if claim.lease.epoch != fence.epoch || claim.lease.owner_id != owner(&fence.owner_run_id)? {
            return Err(ffi::STATUS_FAILED_PRECONDITION.into());
        }
        Ok(())
    }

    pub(super) fn validate_batch(
        &self,
        bundle: &str,
        req: &Packet<h::AppendBatchRequest, AttachmentData>,
        now: i64,
    ) -> Result<()> {
        self.check_fence(bundle, req.message.fence.as_ref(), now)?;
        for claim in &req.message.acquire {
            let metadata = decode_body(req, &claim.metadata)?.unwrap_or(serde_json::Value::Null);
            check_scope(bundle, namespace(&claim.bundle), &metadata)?;
        }
        for lease in &req.message.release {
            let metadata = decode_body(req, &lease.metadata)?.unwrap_or(serde_json::Value::Null);
            self.validate_lease(bundle, lease, &metadata, now)?;
        }
        Ok(())
    }

    pub(super) fn prepare_batch(
        &self,
        bundle: &str,
        req: &Packet<h::AppendBatchRequest, AttachmentData>,
        now: i64,
        reply: &mut Packet<h::AppendBatchResponse, AttachmentData>,
    ) -> Result<Self> {
        let mut claims = self.clone();
        for claim in &req.message.acquire {
            let metadata = decode_body(req, &claim.metadata)?.unwrap_or(serde_json::Value::Null);
            let acquired = claims
                .acquire(bundle, claim.clone(), metadata, now)?
                .encode(reply)?;
            reply.message.acquired.push(acquired);
        }
        for release in &req.message.release {
            claims.release(release)?;
        }
        Ok(claims)
    }
}

impl TestHost {
    pub(super) fn claim(
        &self,
        req: Packet<h::ClaimRequest, AttachmentData>,
    ) -> Reply<h::ClaimLease> {
        let metadata = decode_body(&req, &req.message.metadata)?.unwrap_or(serde_json::Value::Null);
        let mut state = lock(&self.state);
        let now = state.now;
        let claim = state
            .claims
            .acquire(&self.bundle, req.message, metadata, now)?;
        let mut reply = Packet::default();
        reply.message = claim.encode(&mut reply)?;
        Ok(reply)
    }

    pub(super) fn renew(
        &self,
        req: Packet<h::RenewClaimRequest, AttachmentData>,
    ) -> Reply<h::ClaimLease> {
        let lease = required(req.message.lease.as_ref(), "claim lease")?;
        let metadata = decode_body(&req, &lease.metadata)?.unwrap_or(serde_json::Value::Null);
        let mut state = lock(&self.state);
        let now = state.now;
        state
            .claims
            .validate_lease(&self.bundle, lease, &metadata, now)?;
        let key = (namespace(&lease.bundle).into(), lease.resource_key.clone());
        let claim = state
            .claims
            .0
            .get_mut(&key)
            .filter(|claim| claim.matches(lease) && claim.live(now))
            .ok_or(ffi::STATUS_FAILED_PRECONDITION)?;
        claim.lease.expires_at_millis = expiry(now, req.message.ttl_millis);
        let mut reply = Packet::default();
        reply.message = claim.encode(&mut reply)?;
        Ok(reply)
    }

    pub(super) fn release_claim(
        &self,
        req: Packet<h::ClaimLease, AttachmentData>,
    ) -> Reply<w::Empty> {
        let lease = &req.message;
        let metadata = decode_body(&req, &lease.metadata)?.unwrap_or(serde_json::Value::Null);
        let mut state = lock(&self.state);
        state
            .claims
            .validate_lease(&self.bundle, lease, &metadata, state.now)?;
        state.claims.release(lease)?;
        Ok(Packet::default())
    }

    pub(super) fn read_claim(&self, key: h::ReadClaimRequest) -> Reply<h::ReadClaimResponse> {
        let state = lock(&self.state);
        let mut reply = Packet::<h::ReadClaimResponse, _>::default();
        reply.message.lease = state
            .claims
            .0
            .get(&(namespace(&key.bundle).into(), key.resource_key))
            .filter(|claim| claim.live(state.now))
            .map(|claim| claim.encode(&mut reply))
            .transpose()?;
        Ok(reply)
    }
    pub(super) fn list_claims(
        &self,
        request: h::ListClaimsRequest,
    ) -> Reply<h::ListClaimsResponse> {
        let prefix = namespace(&request.bundle);
        let page = request.page.unwrap_or_default();
        let limit = if page.limit == 0 {
            32
        } else {
            page.limit.min(32)
        } as usize;
        let offset = if page.cursor.is_empty() {
            0
        } else {
            let cursor =
                std::str::from_utf8(&page.cursor).map_err(|_| ffi::STATUS_INVALID_ARGUMENT)?;
            let (space, offset) = cursor
                .rsplit_once('@')
                .ok_or(ffi::STATUS_INVALID_ARGUMENT)?;
            if space != prefix {
                return Err(ffi::STATUS_INVALID_ARGUMENT.into());
            }
            parse(offset)?
        };
        let state = lock(&self.state);
        let mut reply = Packet::<h::ListClaimsResponse, _>::default();
        let mut claims = state
            .claims
            .0
            .values()
            .filter(|claim| claim.lease.bundle == prefix && claim.live(state.now))
            .skip(offset);
        for claim in claims.by_ref().take(limit) {
            let lease = claim.encode(&mut reply)?;
            reply.message.leases.push(lease);
        }
        if claims.next().is_some() {
            reply.message.next_cursor = format!("{prefix}@{}", offset + limit).into_bytes();
        }
        Ok(reply)
    }
}
