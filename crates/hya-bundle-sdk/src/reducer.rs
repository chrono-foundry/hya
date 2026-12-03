//! Immutable reducer state generations and lease management.

use std::sync::Arc;

use hya_native_v3_wire::{ffi, handles::HandleTable};
use serde_json::Value;

use crate::conversion::{decode_body, decode_envelope, json, parse};
use crate::dispatch::bundle::reducer;
use crate::entry::Result;
use crate::wire::{self as w, bundle as b};
use crate::{AttachmentData, CallContext, Envelope, Packet, Router, SessionId};

pub use b::{StateHandle, ToolOutputOverride};

/// A deterministic fold over one immutable state lease and an ordered event batch.
pub trait Reducer: Send + Sync + 'static {
    /// Immutable state associated with a lease.
    type State: Send + Sync + 'static;

    /// Restore a checkpoint or create an empty state.
    fn init(&self, handle: u64, session: SessionId, snapshot: Option<Value>)
    -> Result<Self::State>;

    /// Return a new state only if the view changed. Share unchanged allocations
    /// with the base via its `Arc` or internal copy-on-write fields.
    fn apply(
        &self,
        handle: u64,
        base: Arc<Self::State>,
        events: &[Envelope],
    ) -> Result<Fold<Self::State>>;

    /// Report memory attributed to this lease when retained by the host.
    fn retained_bytes(&self, state: &Self::State) -> u64;

    /// Materialize JSON. An unset field mask requests the complete checkpoint.
    fn read(&self, state: &Self::State, fields: Option<&w::FieldMask>) -> Result<Value>;
}

/// Result of a batch fold.
pub struct Fold<S> {
    /// New immutable state, or `None` to keep the previous lease and view.
    pub state: Option<S>,
    /// New tool output text to fold into the host transcript.
    pub tool_output_overrides: Vec<ToolOutputOverride>,
}

struct Lease<S> {
    export: u64,
    state: Arc<S>,
}

/// A managed generation-local reducer interface.
pub struct Reducers<R: Reducer> {
    implementation: R,
    leases: HandleTable<Arc<Lease<R::State>>>,
}

impl<R: Reducer> Reducers<R> {
    /// Create a reducer interface with an initially empty lease table.
    pub fn new(implementation: R) -> Self {
        Self {
            implementation,
            leases: HandleTable::new(0),
        }
    }

    /// Attach this reducer handler to the generation's router.
    pub fn register<B: 'static>(router: &mut Router<B>, reducer: fn(&B) -> &Self) {
        router.register(reducer::ID, move |bundle, context, request, packet| {
            let method = request.method;
            let encoding = request.context.encoding;
            Box::pin(reducer::dispatch(
                reducer(bundle),
                context,
                reducer::REVISION,
                method,
                encoding,
                packet,
            ))
        });
    }

    fn export(&self, handle: u64, state: R::State, watermark: u64) -> Result<StateHandle> {
        let retained_bytes = self.implementation.retained_bytes(&state);
        let lease = self
            .leases
            .insert(Arc::new(Lease {
                export: handle,
                state: Arc::new(state),
            }))
            .ok_or(ffi::STATUS_RESOURCE_EXHAUSTED)?;
        Ok(StateHandle {
            id: lease.handle_id,
            retained_bytes,
            watermark,
        })
    }

    fn state(&self, handle: u64, state_id: u64) -> Result<Arc<R::State>> {
        self.leases
            .get(state_id)
            .filter(|lease| lease.export == handle)
            .map(|lease| Arc::clone(&lease.state))
            .ok_or_else(|| ffi::STATUS_NOT_FOUND.into())
    }
}

impl<R: Reducer> reducer::Handler<CallContext<'_>, AttachmentData> for Reducers<R> {
    async fn init(
        &self,
        _: &CallContext<'_>,
        request: Packet<b::InitRequest, AttachmentData>,
    ) -> Result<Packet<b::InitResponse, AttachmentData>> {
        let b::InitRequest {
            handle,
            ref session,
            watermark,
            ref snapshot,
        } = request.message;
        let state =
            self.implementation
                .init(handle, parse(session)?, decode_body(&request, snapshot)?)?;
        Ok(Packet::new(b::InitResponse {
            state: Some(self.export(handle, state, watermark)?),
        }))
    }

    async fn apply(
        &self,
        _: &CallContext<'_>,
        mut request: Packet<b::ApplyRequest, AttachmentData>,
    ) -> Result<Packet<b::ApplyResponse, AttachmentData>> {
        let b::ApplyRequest {
            handle,
            state_id,
            through_seq,
            ..
        } = request.message;
        let base = self.state(handle, state_id)?;
        let events = std::mem::take(&mut request.message.events)
            .into_iter()
            .map(|event| decode_envelope(&request, event))
            .collect::<Result<Vec<_>>>()?;
        let fold = self
            .implementation
            .apply(handle, Arc::clone(&base), &events)?;
        let dirty = fold.state.is_some();
        let state = match fold.state {
            Some(state) => self.export(handle, state, through_seq)?,
            None => StateHandle {
                id: state_id,
                retained_bytes: self.implementation.retained_bytes(&base),
                watermark: through_seq,
            },
        };
        Ok(Packet::new(b::ApplyResponse {
            state: Some(state),
            dirty,
            tool_output_overrides: fold.tool_output_overrides,
        }))
    }

    async fn read(
        &self,
        _: &CallContext<'_>,
        request: Packet<b::ReducerReadRequest, AttachmentData>,
    ) -> Result<Packet<b::ReducerReadResponse, AttachmentData>> {
        let msg = request.message;
        let state = self.state(msg.handle, msg.state_id)?;
        let view = self.implementation.read(&state, msg.field_mask.as_ref())?;
        let mut reply = Packet::<b::ReducerReadResponse, _>::default();
        reply.message.view = Some(json(&mut reply, &view)?);
        Ok(reply)
    }

    async fn release(
        &self,
        _: &CallContext<'_>,
        request: Packet<b::ReleaseRequest, AttachmentData>,
    ) -> Result<Packet<w::Empty, AttachmentData>> {
        let b::ReleaseRequest {
            handle,
            state_id,
            mut state_ids,
        } = request.message;
        if state_id != 0 {
            state_ids.push(state_id);
        }
        let removed = self.leases.with_entries(|leases| {
            state_ids
                .into_iter()
                .filter_map(|id| {
                    if leases.get(&id).is_some_and(|lease| lease.export == handle) {
                        leases.remove(&id)
                    } else {
                        None
                    }
                })
                .collect::<Vec<_>>()
        });
        drop(removed);
        Ok(Packet::default())
    }
}
