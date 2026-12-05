//! Immutable reducer state generations and lease management.
use hya_native_v3_wire::handles::HandleTable;

use crate::conversion::{decode_body, decode_envelope, json, parse};
use crate::dispatch::bundle::reducer;
use crate::wire::{self as w, bundle as b};
use crate::*;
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

pub_struct! { Fold<S> { state: Option<S>, tool_output_overrides: Vec<ToolOutputOverride> }; }

/// A managed generation-local reducer interface.
pub struct Reducers<T: Reducer>(T, HandleTable<(u64, Arc<T::State>)>);

impl<T: Reducer> Reducers<T> {
    /// Create a reducer interface with an initially empty lease table.
    pub fn new(implementation: T) -> Self {
        Self(implementation, HandleTable::new(0))
    }
    /// Attach this reducer handler to the generation's router.
    pub fn register<B: 'static>(router: &mut Router<B>, f: fn(&B) -> &Self) {
        crate::register_interface!(@field router, reducer, f);
    }
    fn export(&self, exp: u64, s: T::State, watermark: u64) -> Res<StateHandle> {
        let retained_bytes = self.0.retained_bytes(&s);
        let h = self.1.insert((exp, Arc::new(s))).ok_or(EXHAUSTED)?;
        Ok(StateHandle {
            id: h.handle_id,
            retained_bytes,
            watermark,
        })
    }
    fn state(&self, exp: u64, id: u64) -> Res<Arc<T::State>> {
        let hit = self.1.get(id).filter(|(h, _)| *h == exp);
        hit.map(|(_, s)| s).ok_or(NOT_FOUND.into())
    }
}

rpc_impl!(reducer, Reducers<T>, T: Reducer {
    init(self, _, r: b::InitRequest, o: b::InitResponse) => {
        let m = &r.message;
        let (sess, snap) = (parse(&m.session)?, decode_body(&r, &m.snapshot)?);
        let s = self.0.init(m.handle, sess, snap)?;
        o.message.state = Some(self.export(m.handle, s, m.watermark)?);
    };
    apply(self, _, r: b::ApplyRequest, o: b::ApplyResponse) => {
        let mut r = r;
        let (h, id, seq) = (r.message.handle, r.message.state_id, r.message.through_seq);
        let base = self.state(h, id)?;
        let raw = std::mem::take(&mut r.message.events);
        let evs: Vec<_> = raw.into_iter().map(|e| decode_envelope(&r, e)).collect::<Res<_>>()?;
        let fold = self.0.apply(h, Arc::clone(&base), &evs)?;
        o.message.dirty = fold.state.is_some();
        o.message.tool_output_overrides = fold.tool_output_overrides;
        o.message.state = Some(match fold.state {
            Some(s) => self.export(h, s, seq)?,
            None => StateHandle {
                id,
                retained_bytes: self.0.retained_bytes(&base),
                watermark: seq,
            },
        });
    };
    read(self, _, r: b::ReducerReadRequest, o: b::ReducerReadResponse) => {
        let s = self.state(r.message.handle, r.message.state_id)?;
        let v = self.0.read(&s, r.message.field_mask.as_ref())?;
        o.message.view = Some(json(&mut o, &v)?);
    };
    release(self, _, r: b::ReleaseRequest, _o: w::Empty) => {
        let (h, id, mut ids) = (r.message.handle, r.message.state_id, r.message.state_ids);
        if id != 0 { ids.push(id); }
        let drop_me = self.1.with_entries(|m| {
            let take = |i| m.get(&i).is_some_and(|(x, _)| *x == h).then(|| m.remove(&i)).flatten();
            ids.into_iter().filter_map(take).collect::<Vec<_>>()
        });
        drop(drop_me);
    };
});
