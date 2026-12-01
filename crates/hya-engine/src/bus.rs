use std::sync::{Arc, OnceLock};

use hya_proto::Envelope;
use tokio::sync::broadcast;

/// Default live-broadcast capacity. Raised well above the original 1024 so bursts
/// from 100+ concurrently-streaming subagents do not immediately lag SSE/WebSocket
/// subscribers into a resync. The production runtime can override this from config/env.
pub const DEFAULT_BUS_CAPACITY: usize = 8192;

/// In-process fan-out of persisted (or live) event envelopes.
///
/// Publishers call [`EventBus::publish`]; observers hold a
/// [`broadcast::Receiver`] from [`EventBus::subscribe`]. Slow subscribers lag
/// after `capacity` buffered envelopes (SSE then resyncs from the store).
#[derive(Clone)]
pub struct EventBus {
    inner: Arc<EventBusInner>,
}

struct EventBusInner {
    tx: OnceLock<broadcast::Sender<Envelope>>,
    capacity: usize,
}

impl EventBus {
    /// Create a bus with the given buffer capacity (clamped to at least 1).
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        Self {
            inner: Arc::new(EventBusInner {
                tx: OnceLock::new(),
                capacity: capacity.max(1),
            }),
        }
    }

    /// The configured live-broadcast capacity (buffered envelopes before a slow
    /// subscriber lags).
    #[must_use]
    pub fn capacity(&self) -> usize {
        self.inner.capacity
    }

    /// Broadcast `envelope` to all current subscribers (errors if none are listening are ignored).
    pub fn publish(&self, envelope: Envelope) {
        if let Some(tx) = self.inner.tx.get() {
            let _ = tx.send(envelope);
        }
    }

    /// Subscribe for subsequent envelopes (does not replay history).
    #[must_use]
    pub fn subscribe(&self) -> broadcast::Receiver<Envelope> {
        self.inner
            .tx
            .get_or_init(|| broadcast::channel(self.capacity()).0)
            .subscribe()
    }

    /// Number of active live-broadcast receivers currently attached to this bus.
    #[must_use]
    pub fn receiver_count(&self) -> usize {
        self.inner
            .tx
            .get()
            .map_or(0, broadcast::Sender::receiver_count)
    }
}

impl Default for EventBus {
    fn default() -> Self {
        Self::new(DEFAULT_BUS_CAPACITY)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capacity_is_configurable_and_default_is_raised() {
        assert_eq!(EventBus::new(4096).capacity(), 4096);
        assert_eq!(EventBus::default().capacity(), DEFAULT_BUS_CAPACITY);
        assert_eq!(DEFAULT_BUS_CAPACITY, 8192);
        // Zero is clamped rather than panicking.
        assert_eq!(EventBus::new(0).capacity(), 1);
    }

    #[test]
    fn cloned_bus_delivers_only_events_published_after_subscribe() {
        use hya_proto::{Event, EventSeq};

        let bus = EventBus::new(2);
        let publisher = bus.clone();
        let mut envelope = Envelope {
            seq: EventSeq(1),
            ts_millis: 0,
            event: Event::Error {
                session: None,
                code: String::new(),
                message: String::new(),
                failed_message: None,
            },
        };
        publisher.publish(envelope.clone());
        assert_eq!(bus.receiver_count(), 0);
        let mut receiver = bus.subscribe();
        assert_eq!(publisher.receiver_count(), 1);
        assert!(matches!(
            receiver.try_recv(),
            Err(broadcast::error::TryRecvError::Empty)
        ));
        envelope.seq = EventSeq(2);
        publisher.publish(envelope.clone());
        assert_eq!(receiver.try_recv().ok(), Some(envelope));
    }
}
