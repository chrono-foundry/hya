//! Synchronous store adapter for a native reducer exported over the C ABI.

use std::sync::{Arc, Mutex};

use hya_domain::{Envelope, SessionId};
use hya_native_v3_wire::{
    dispatch::bundle::reducer,
    ffi::MEDIA_JSON,
    rpc::{Method, Packet, WireMessage},
    wire::{bundle as b, handshake::registration::Descriptor},
};
use hya_store::{ReducerBatch, ReducerState, StateHandle, StatefulReducer, StoreError};
use serde_json::value::RawValue;

use super::{Attachment, CallOptions, LoadedV3, V3Client, generation::executor, rpc::lock};

impl LoadedV3 {
    /// Bind this generation's reducer descriptor to the store interface.
    pub fn stateful_reducer(&self) -> Result<Option<Arc<dyn StatefulReducer>>, StoreError> {
        let Some((handle, descriptor)) = parse_reducer_descriptor(&self.description)? else {
            return Ok(None);
        };
        Ok(Some(Arc::new(NativeReducer {
            descriptor,
            target: ReducerTarget::Eager(Arc::new(Calls {
                client: self.client(),
                bundle: self.description.bundle_id.clone(),
                handle,
                encoding: self.encoding as u32,
                pending_releases: Mutex::default(),
            })),
        })))
    }
}

/// Bind a reducer descriptor lazily from a cached [`DescribeResponse`],
/// deferring `dlopen` + handshake until the first session replay needs it.
///
/// # Errors
/// Returns `StoreError::Reducer` if the cached reducer descriptor is invalid.
pub fn stateful_reducer_lazy(
    description: &hya_native_v3_wire::wire::handshake::DescribeResponse,
    loader: Arc<dyn super::LazyV3Loader>,
) -> Result<Option<Arc<dyn StatefulReducer>>, StoreError> {
    let Some((handle, descriptor)) = parse_reducer_descriptor(description)? else {
        return Ok(None);
    };
    Ok(Some(Arc::new(NativeReducer {
        descriptor,
        target: ReducerTarget::Lazy {
            loader,
            bundle: description.bundle_id.clone(),
            handle,
            resolved: std::sync::OnceLock::new(),
        },
    })))
}

fn parse_reducer_descriptor(
    description: &hya_native_v3_wire::wire::handshake::DescribeResponse,
) -> Result<Option<(u64, b::ReducerRegistration)>, StoreError> {
    let mut reducers = description.registrations.iter().filter_map(|entry| {
        if let Some(Descriptor::Reducer(descriptor)) = &entry.descriptor {
            Some((entry.handle, descriptor))
        } else {
            None
        }
    });
    let Some((handle, descriptor)) = reducers.next() else {
        return Ok(None);
    };
    let bundle = &description.bundle_id;
    if reducers.next().is_some()
        || descriptor.owner_bundle != *bundle
        || descriptor.schema_version == 0
        || descriptor.observed_bundles.iter().any(String::is_empty)
    {
        return Err(StoreError::Reducer(format!(
            "{bundle}: invalid reducer registration"
        )));
    }
    Ok(Some((handle, descriptor.clone())))
}

enum ReducerTarget {
    Eager(Arc<Calls>),
    Lazy {
        loader: Arc<dyn super::LazyV3Loader>,
        bundle: String,
        handle: u64,
        resolved: std::sync::OnceLock<Result<Arc<Calls>, String>>,
    },
}

impl ReducerTarget {
    fn resolve(&self) -> Result<&Arc<Calls>, StoreError> {
        match self {
            Self::Eager(calls) => Ok(calls),
            Self::Lazy {
                loader,
                bundle,
                handle,
                resolved,
            } => resolved
                .get_or_init(|| {
                    let loaded = loader.load_v3()?;
                    Ok(Arc::new(Calls {
                        client: loaded.client(),
                        bundle: bundle.clone(),
                        handle: *handle,
                        encoding: loaded.encoding as u32,
                        pending_releases: Mutex::default(),
                    }))
                })
                .as_ref()
                .map_err(|error| StoreError::Reducer(format!("{bundle}: {error}"))),
        }
    }

    fn get_if_loaded(&self) -> Option<&Arc<Calls>> {
        match self {
            Self::Eager(calls) => Some(calls),
            Self::Lazy { resolved, .. } => resolved.get().and_then(|res| res.as_ref().ok()),
        }
    }
}

struct NativeReducer {
    descriptor: b::ReducerRegistration,
    target: ReducerTarget,
}

struct Calls {
    client: V3Client,
    bundle: String,
    handle: u64,
    encoding: u32,
    pending_releases: Mutex<Vec<u64>>,
}

impl Calls {
    fn error(&self, error: impl std::fmt::Display) -> StoreError {
        StoreError::Reducer(format!("{}: {error}", self.bundle))
    }

    async fn call<I: WireMessage, O: WireMessage>(
        &self,
        method: Method<I, O>,
        request: Packet<I, Attachment>,
    ) -> Result<Packet<O, Attachment>, StoreError> {
        self.client
            .call(
                method,
                CallOptions {
                    interface_id: 0,
                    method_id: 0,
                    encoding: self.encoding,
                    deadline_mono_ns: 0,
                    budget_ns: 0,
                    context_token: 0,
                },
                request,
            )
            .await
            .map_err(|error| self.error(error))
    }

    fn state(
        &self,
        state: Option<b::StateHandle>,
        watermark: u64,
    ) -> Result<ReducerState, StoreError> {
        let state = state.ok_or_else(|| self.error("missing state generation"))?;
        if state.id == 0 || state.watermark != watermark {
            return Err(self.error(format!("invalid state generation at watermark {watermark}")));
        }
        Ok(ReducerState {
            handle: StateHandle(state.id),
            retained_bytes: state
                .retained_bytes
                .try_into()
                .map_err(|error| self.error(error))?,
        })
    }

    fn init(
        &self,
        session: SessionId,
        seq: u64,
        snapshot: Option<&[u8]>,
    ) -> Result<ReducerState, StoreError> {
        let mut packet = Packet::new(b::InitRequest {
            handle: self.handle,
            session: session.to_string(),
            watermark: seq,
            snapshot: None,
        });
        if let Some(snapshot) = snapshot {
            packet.message.snapshot = Some(
                packet
                    .attach(Attachment::Bytes {
                        media: MEDIA_JSON,
                        data: snapshot.to_vec(),
                    })
                    .map_err(|error| self.error(error))?,
            );
        }
        let reply = futures::executor::block_on(self.call(reducer::INIT, packet))?;
        self.state(reply.message.state, seq)
    }
}

impl StatefulReducer for NativeReducer {
    fn bundle_id(&self) -> &str {
        &self.descriptor.owner_bundle
    }

    fn schema_version(&self) -> u32 {
        self.descriptor.schema_version
    }

    fn observed_bundles(&self) -> &[String] {
        &self.descriptor.observed_bundles
    }

    fn create_initial(&self, session: SessionId) -> Result<ReducerState, StoreError> {
        self.target.resolve()?.init(session, 0, None)
    }

    fn restore_snapshot(
        &self,
        session: SessionId,
        seq: u64,
        json: &[u8],
    ) -> Result<ReducerState, StoreError> {
        self.target.resolve()?.init(session, seq, Some(json))
    }

    fn apply_batch(
        &self,
        base: StateHandle,
        events: &[&Envelope],
    ) -> Result<ReducerBatch, StoreError> {
        let calls = self.target.resolve()?;
        let through_seq = events[events.len() - 1].seq.0;
        let mut packet = Packet::new(b::ApplyRequest {
            handle: calls.handle,
            state_id: base.0,
            events: Vec::with_capacity(events.len()),
            through_seq,
        });
        for event in events {
            let envelope = super::host_services::bounded_envelope(&mut packet, event)
                .map_err(|error| calls.error(error))?;
            packet.message.events.push(envelope);
        }
        let reply = futures::executor::block_on(calls.call(reducer::APPLY, packet))?.message;
        let state = calls.state(reply.state, through_seq)?;
        let overrides = reply
            .tool_output_overrides
            .into_iter()
            .map(|row| {
                Ok((
                    row.part_id.parse().map_err(|error| calls.error(error))?,
                    row.output,
                ))
            })
            .collect::<Result<Vec<_>, StoreError>>();
        match overrides {
            Ok(tool_output_overrides) => Ok(ReducerBatch {
                state,
                dirty: reply.dirty,
                tool_output_overrides,
            }),
            Err(error) => {
                if state.handle != base {
                    self.release_states(&[state.handle]);
                }
                Err(error)
            }
        }
    }

    fn snapshot(&self, handle: StateHandle) -> Result<Arc<RawValue>, StoreError> {
        let calls = self.target.resolve()?;
        let reply = futures::executor::block_on(calls.call(
            reducer::READ,
            Packet::new(b::ReducerReadRequest {
                handle: calls.handle,
                state_id: handle.0,
                field_mask: None,
            }),
        ))?;
        let reference = reply
            .message
            .view
            .as_ref()
            .ok_or_else(|| calls.error("missing reducer view"))?;
        let (media, bytes) = super::host_services::attachment(&reply, reference)
            .map_err(|error| calls.error(error))?;
        if media != MEDIA_JSON {
            return Err(calls.error("reducer view must be JSON"));
        }
        Ok(Arc::from(serde_json::from_slice::<Box<RawValue>>(bytes)?))
    }

    fn release_states(&self, handles: &[StateHandle]) {
        let Some(calls) = self.target.get_if_loaded() else {
            return;
        };
        let mut pending = lock(&calls.pending_releases);
        let start = pending.is_empty();
        pending.extend(handles.iter().map(|handle| handle.0));
        drop(pending);
        if !start {
            return;
        }
        let calls = calls.clone();
        // A V3Client can only exist after the executor was initialized.
        if let Ok(runtime) = executor() {
            runtime.spawn(async move {
                let ids = std::mem::take(&mut *lock(&calls.pending_releases));
                for ids in ids.chunks(1024) {
                    let request = b::ReleaseRequest {
                        handle: calls.handle,
                        state_id: 0,
                        state_ids: ids.to_vec(),
                    };
                    if let Err(error) = calls.call(reducer::RELEASE, Packet::new(request)).await {
                        tracing::debug!(%error, "native reducer state release failed");
                    }
                }
            });
        }
    }
}
