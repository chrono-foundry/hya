use super::*;
use crate::conduit::*;

pub(super) struct Queue {
    config: ConduitConfig,
    lanes: BTreeMap<u64, ConduitBatch>,
    cursor: u64,
}

impl Queue {
    fn fits(&self, lane: u64, item: &ConduitRecord, replace: Option<&ConduitRecord>) -> bool {
        let byte_charge = |record: &ConduitRecord| -> u64 {
            (size_of::<ffi::ConduitRecordHeader>() + record.payload.len()) as u64
        };
        let bytes = byte_charge(item);
        let saved = replace.map_or(0, byte_charge);
        let record_charge = usize::from(replace.is_none());
        let batch_bytes = |batch: &ConduitBatch| batch.iter().map(byte_charge).sum::<u64>();
        let stream = self.lanes.get(&lane);
        let local_bytes = stream.map_or(0, batch_bytes);
        let global_bytes: u64 = self.lanes.values().map(batch_bytes).sum();
        let local_count = stream.map_or(0, VecDeque::len);
        let global_count: usize = self.lanes.values().map(VecDeque::len).sum();
        local_bytes + bytes - saved <= self.config.session_byte_cap
            && global_bytes + bytes - saved <= self.config.global_byte_cap
            && local_count + record_charge <= self.config.session_record_cap
            && global_count + record_charge <= self.config.global_record_cap
    }

    fn push(&mut self, batch: &mut ConduitBatch) -> Result<ConduitPushBatchResult> {
        if batch.iter().any(|item| {
            item.session_id == 0
                || item.kind == 0
                || (item.payload.len() + size_of::<ffi::ConduitRecordHeader>()) as u64
                    > self.config.session_byte_cap
        }) {
            return Err(ffi::STATUS_INVALID_ARGUMENT.into());
        }
        let mut result = ConduitPushBatchResult::default();
        while let Some(item) = batch.front() {
            let lane = item.session_id;
            let replacement = (self.config.delivery_class == DELIVERY_CONFLATABLE)
                .then(|| {
                    self.lanes
                        .get(&lane)?
                        .iter()
                        .position(|old| old.conflation_key == item.conflation_key)
                })
                .flatten();
            let replace = replacement.and_then(|index| self.lanes.get(&lane)?.get(index));
            let fits = self.fits(lane, item, replace);
            if !fits && self.config.delivery_class != DELIVERY_DROPPABLE {
                break;
            }
            let Some(item) = batch.pop_front() else { break };
            result.consumed += 1;
            if fits {
                let queue = self.lanes.entry(lane).or_default();
                if let Some(index) = replacement {
                    queue.remove(index);
                    result.conflated += 1;
                }
                queue.push_back(item);
            } else {
                result.dropped += 1;
            }
        }
        Ok(result)
    }

    fn read(&mut self, session: u64, cap: usize) -> ConduitBatch {
        use std::ops::Bound::{Excluded, Unbounded};
        let mut output = ConduitBatch::new();
        while output.len() < cap {
            let id = if session != 0 {
                Some(session)
            } else {
                self.lanes
                    .range((Excluded(self.cursor), Unbounded))
                    .next()
                    .or_else(|| self.lanes.first_key_value())
                    .map(|(&id, _)| id)
            };
            let Some(id) = id else { break };
            let Some(lane) = self.lanes.get_mut(&id) else {
                break;
            };
            if let Some(item) = lane.pop_front() {
                output.push_back(item);
            }
            if lane.is_empty() {
                self.lanes.remove(&id);
            }
            self.cursor = id;
        }
        output
    }
}

impl TestHost {
    /// Allocate a memory conduit. For a scripted stream, seed it with
    /// `send_stream` and return its ID in a typed generated host reply.
    pub fn open_conduit(&self, config: ConduitConfig) -> Result<Conduit<'_>> {
        if !matches!(config.direction, BUNDLE_TO_HOST | HOST_TO_BUNDLE)
            || !matches!(
                config.delivery_class,
                DELIVERY_LOSSLESS_ORDERED | DELIVERY_CONFLATABLE | DELIVERY_DROPPABLE
            )
            || config.record_kind == 0
            || config.session_byte_cap < size_of::<ffi::ConduitRecordHeader>() as u64
            || config.session_byte_cap > config.global_byte_cap / 2
            || config.session_record_cap == 0
            || config.session_record_cap > config.global_record_cap / 2
        {
            return Err(ffi::STATUS_INVALID_ARGUMENT.into());
        }
        let mut state = lock(&self.state);
        let id = state.id();
        state.conduits.insert(
            id,
            Queue {
                config,
                lanes: BTreeMap::new(),
                cursor: 0,
            },
        );
        Ok(Conduit::memory(id, self))
    }

    pub(crate) fn conduit(&self, id: u64) -> Result<Conduit<'_>> {
        if !lock(&self.state).conduits.contains_key(&id) {
            return Err(ffi::STATUS_CLOSED.into());
        }
        Ok(Conduit::memory(id, self))
    }

    /// Feed the host side of a scripted stream.
    pub async fn send_stream(
        &self,
        id: u64,
        records: &mut ConduitBatch,
    ) -> Result<ConduitPushBatchResult> {
        self.push(id, records, HOST_TO_BUNDLE).await
    }

    /// Drain the host side of a bundle-to-host conduit.
    pub async fn receive_stream(
        &self,
        id: u64,
        session: u64,
        capacity: usize,
    ) -> Result<ConduitBatch> {
        self.read(id, session, capacity, BUNDLE_TO_HOST).await
    }

    pub(crate) async fn push_conduit(
        &self,
        id: u64,
        records: &mut ConduitBatch,
    ) -> Result<ConduitPushBatchResult> {
        self.push(id, records, BUNDLE_TO_HOST).await
    }

    async fn push(
        &self,
        id: u64,
        records: &mut ConduitBatch,
        direction: u32,
    ) -> Result<ConduitPushBatchResult> {
        let mut total = ConduitPushBatchResult::default();
        while !records.is_empty() {
            let changed = self.changed.notified();
            let result = {
                let mut state = lock(&self.state);
                let queue = state.conduits.get_mut(&id).ok_or(ffi::STATUS_CLOSED)?;
                if queue.config.direction != direction {
                    return Err(ffi::STATUS_FAILED_PRECONDITION.into());
                }
                queue.push(records)?
            };

            total.consumed += result.consumed;
            total.conflated += result.conflated;
            total.dropped += result.dropped;
            if result.consumed != 0 {
                self.changed.notify_waiters();
                continue;
            }
            if !records.is_empty() {
                changed.await;
            }
        }
        Ok(total)
    }

    pub(crate) async fn read_conduit(
        &self,
        id: u64,
        session: u64,
        capacity: usize,
    ) -> Result<ConduitBatch> {
        self.read(id, session, capacity, HOST_TO_BUNDLE).await
    }

    async fn read(
        &self,
        id: u64,
        session: u64,
        capacity: usize,
        direction: u32,
    ) -> Result<ConduitBatch> {
        if capacity == 0 {
            return Err(ffi::STATUS_INVALID_ARGUMENT.into());
        }
        loop {
            let changed = self.changed.notified();
            let output = {
                let mut state = lock(&self.state);
                let queue = state.conduits.get_mut(&id).ok_or(ffi::STATUS_CLOSED)?;
                if queue.config.direction != direction {
                    return Err(ffi::STATUS_FAILED_PRECONDITION.into());
                }
                queue.read(session, capacity)
            };
            if !output.is_empty() {
                self.changed.notify_waiters();
                return Ok(output);
            }
            changed.await;
        }
    }

    pub(crate) fn close_conduit(&self, id: u64) -> Result<u64> {
        let queue = lock(&self.state)
            .conduits
            .remove(&id)
            .ok_or(ffi::STATUS_CLOSED)?;
        self.changed.notify_waiters();
        Ok(
            if queue.config.delivery_class == DELIVERY_LOSSLESS_ORDERED {
                queue
                    .lanes
                    .values()
                    .map(|records| records.len() as u64)
                    .sum()
            } else {
                0
            },
        )
    }
}
