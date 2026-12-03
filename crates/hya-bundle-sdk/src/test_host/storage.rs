use super::*;

type Value = serde_json::Value;

#[derive(Default)]
pub(super) struct Storage {
    entries: HashMap<(String, String, String), Entry>,
    transient: HashMap<(String, String, String), Value>,
}

struct Entry {
    value: Value,
    version: u64,
    updated_at_millis: i64,
}

impl Entry {
    fn encode<M>(
        &self,
        reply: &mut Packet<M, AttachmentData>,
        key: h::StateKey,
    ) -> Result<h::StateEntry> {
        Ok(h::StateEntry {
            key: Some(key),
            value: Some(json(reply, &self.value)?),
            version: self.version,
            updated_at_millis: self.updated_at_millis,
        })
    }
}

impl bundle_storage::Handler<CallContext<'_>, AttachmentData> for TestHost {
    async fn acquire_claim(
        &self,
        _: &CallContext<'_>,
        req: Packet<h::ClaimRequest, AttachmentData>,
    ) -> Reply<h::ClaimLease> {
        self.claim(req)
    }

    async fn renew_claim(
        &self,
        _: &CallContext<'_>,
        req: Packet<h::RenewClaimRequest, AttachmentData>,
    ) -> Reply<h::ClaimLease> {
        self.renew(req)
    }

    async fn release_claim(
        &self,
        _: &CallContext<'_>,
        req: Packet<h::ClaimLease, AttachmentData>,
    ) -> Reply<w::Empty> {
        self.release_claim(req)
    }

    async fn read_claim(
        &self,
        _: &CallContext<'_>,
        req: Packet<h::ReadClaimRequest, AttachmentData>,
    ) -> Reply<h::ReadClaimResponse> {
        self.read_claim(req.message)
    }

    async fn list_claims(
        &self,
        _: &CallContext<'_>,
        req: Packet<h::ListClaimsRequest, AttachmentData>,
    ) -> Reply<h::ListClaimsResponse> {
        self.list_claims(req.message)
    }

    async fn get_state(
        &self,
        _: &CallContext<'_>,
        req: Packet<h::StateKey, AttachmentData>,
    ) -> Reply<h::GetStateResponse> {
        let key = req.message;
        let lookup = (key.bundle.clone(), key.scope.clone(), key.key.clone());
        let state = lock(&self.state);
        let mut reply = Packet::<h::GetStateResponse, _>::default();
        reply.message.entry = state
            .storage
            .entries
            .get(&lookup)
            .map(|entry| entry.encode(&mut reply, key))
            .transpose()?;
        Ok(reply)
    }

    async fn put_state(
        &self,
        _: &CallContext<'_>,
        req: Packet<h::PutStateRequest, AttachmentData>,
    ) -> Reply<h::PutStateResponse> {
        let key = required(req.message.key.clone(), "state key")?;
        if key.bundle != self.bundle {
            return Err(ffi::STATUS_PERMISSION_DENIED.into());
        }
        let lookup = (key.bundle.clone(), key.scope.clone(), key.key.clone());
        let value = decode_body(&req, &req.message.value)?.unwrap_or(Value::Null);
        let mut state = lock(&self.state);
        let current = state.storage.entries.get(&lookup).map_or(0, |e| e.version);
        if req
            .message
            .expected_version
            .is_some_and(|expected| expected != current)
        {
            return Err(ffi::STATUS_ABORTED.into());
        }
        let entry = Entry {
            value,
            version: current + 1,
            updated_at_millis: state.now,
        };
        let mut reply = Packet::<h::PutStateResponse, _>::default();
        reply.message.entry = Some(entry.encode(&mut reply, key)?);
        state.storage.entries.insert(lookup, entry);
        Ok(reply)
    }

    async fn get_transient_state(
        &self,
        _: &CallContext<'_>,
        req: Packet<h::TransientStateKey, AttachmentData>,
    ) -> Reply<h::GetTransientStateResponse> {
        let key = req.message;
        let mut reply = Packet::<h::GetTransientStateResponse, _>::default();
        reply.message.value = lock(&self.state)
            .storage
            .transient
            .get(&(key.bundle, key.session, key.key))
            .map(|value| json(&mut reply, value))
            .transpose()?;
        Ok(reply)
    }

    async fn set_transient_state(
        &self,
        _: &CallContext<'_>,
        req: Packet<h::SetTransientStateRequest, AttachmentData>,
    ) -> Reply<w::Empty> {
        let key = required(req.message.key.clone(), "transient state key")?;
        if key.bundle != self.bundle {
            return Err(ffi::STATUS_PERMISSION_DENIED.into());
        }
        let value = decode_body(&req, &req.message.value)?;
        let mut state = lock(&self.state);
        let lookup = (key.bundle, key.session, key.key);
        match value {
            Some(value) => {
                state.storage.transient.insert(lookup, value);
            }
            None => {
                state.storage.transient.remove(&lookup);
            }
        }
        Ok(Packet::default())
    }
}
