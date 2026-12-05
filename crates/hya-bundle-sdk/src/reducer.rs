//! Immutable reducer state generations and lease management.
use std::sync::Arc;

use hya_native_v3_wire::handles::HandleTable;
use serde_json::Value;

use crate::conversion::{decode_body, decode_envelope, json, parse};
use crate::dispatch::bundle::reducer;
use crate::status::{STATUS_NOT_FOUND, STATUS_RESOURCE_EXHAUSTED};
use crate::wire::{self as w, bundle as b};
use crate::{AttachmentData, CallContext as C, Envelope, P, Packet, R, Res, Router, SessionId};
pub use b::{StateHandle, ToolOutputOverride};

/// A deterministic fold over one immutable state lease and an ordered event batch.
pub trait Reducer: Send + Sync + 'static {
    /// Immutable state associated with a lease.
    type State: Send + Sync + 'static;
    /// Restore a checkpoint or create an empty state.
    fn init(&self, handle: u64, session: SessionId, snapshot: Option<Value>) -> Res<Self::State>;
    /// Return a new state only if the view changed, sharing unchanged allocations.
    fn apply(&self, h: u64, base: Arc<Self::State>, evs: &[Envelope]) -> Res<Fold<Self::State>>;
    /// Report memory attributed to this lease when retained by the host.
    fn retained_bytes(&self, state: &Self::State) -> u64;
    /// Materialize JSON. An unset field mask requests the complete checkpoint.
    fn read(&self, state: &Self::State, fields: Option<&w::FieldMask>) -> Res<Value>;
}

/// Result of a batch fold.
pub struct Fold<S> {
    /// New immutable state, or `None` to keep the previous lease and view.
    pub state: Option<S>,
    /// New tool output text to fold into the host transcript.
    pub tool_output_overrides: Vec<ToolOutputOverride>,
}

/// A managed generation-local reducer interface.
pub struct Reducers<T: Reducer>(T, HandleTable<(u64, Arc<T::State>)>);

impl<T: Reducer> Reducers<T> {
    /// Create a reducer interface with an initially empty lease table.
    pub fn new(implementation: T) -> Self {
        Self(implementation, HandleTable::new(0))
    }
    /// Attach this reducer handler to the generation's router.
    pub fn register<B: 'static>(router: &mut Router<B>, f: fn(&B) -> &Self) {
        crate::reg_field!(router, reducer, f);
    }
    fn export(&self, export: u64, s: T::State, watermark: u64) -> Res<StateHandle> {
        let retained_bytes = self.0.retained_bytes(&s);
        let h = self
            .1
            .insert((export, Arc::new(s)))
            .ok_or(STATUS_RESOURCE_EXHAUSTED)?;
        Ok(StateHandle {
            id: h.handle_id,
            retained_bytes,
            watermark,
        })
    }
    fn state(&self, export: u64, id: u64) -> Res<Arc<T::State>> {
        let hit = self.1.get(id).filter(|(h, _)| *h == export);
        hit.map(|(_, s)| s).ok_or(STATUS_NOT_FOUND.into())
    }
}

impl<T: Reducer> reducer::Handler<C<'_>, AttachmentData> for Reducers<T> {
    async fn init(&self, _: &C<'_>, r: P<b::InitRequest>) -> R<b::InitResponse> {
        let m = &r.message;
        let (sess, snap) = (parse(&m.session)?, decode_body(&r, &m.snapshot)?);
        let s = self.0.init(m.handle, sess, snap)?;
        let state = Some(self.export(m.handle, s, m.watermark)?);
        Ok(Packet::new(b::InitResponse { state }))
    }
    async fn apply(&self, _: &C<'_>, mut r: P<b::ApplyRequest>) -> R<b::ApplyResponse> {
        let (h, id, seq) = (r.message.handle, r.message.state_id, r.message.through_seq);
        let base = self.state(h, id)?;
        let raw = std::mem::take(&mut r.message.events);
        let mut evs = Vec::with_capacity(raw.len());
        for e in raw {
            evs.push(decode_envelope(&r, e)?);
        }
        let fold = self.0.apply(h, Arc::clone(&base), &evs)?;
        let dirty = fold.state.is_some();
        let state = match fold.state {
            Some(s) => self.export(h, s, seq)?,
            None => StateHandle {
                id,
                retained_bytes: self.0.retained_bytes(&base),
                watermark: seq,
            },
        };
        let tool_output_overrides = fold.tool_output_overrides;
        Ok(Packet::new(b::ApplyResponse {
            state: Some(state),
            dirty,
            tool_output_overrides,
        }))
    }
    async fn read(&self, _: &C<'_>, r: P<b::ReducerReadRequest>) -> R<b::ReducerReadResponse> {
        let s = self.state(r.message.handle, r.message.state_id)?;
        let v = self.0.read(&s, r.message.field_mask.as_ref())?;
        let mut out = P::<b::ReducerReadResponse>::default();
        out.message.view = Some(json(&mut out, &v)?);
        Ok(out)
    }
    async fn release(&self, _: &C<'_>, r: P<b::ReleaseRequest>) -> R<w::Empty> {
        let (h, id, mut ids) = (r.message.handle, r.message.state_id, r.message.state_ids);
        if id != 0 {
            ids.push(id);
        }
        let drop_me = self.1.with_entries(|m| {
            let mut out = Vec::new();
            for id in ids {
                if m.get(&id).is_some_and(|(x, _)| *x == h)
                    && let Some(v) = m.remove(&id)
                {
                    out.push(v);
                }
            }
            out
        });
        drop(drop_me);
        Ok(Packet::default())
    }
}
