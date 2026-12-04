use std::sync::{Arc, Mutex, OnceLock, Weak};

use hya_native_v3_wire::domain::{Envelope, Event, SessionId};
use tokio::sync::broadcast;

/// Default live-broadcast capacity. Raised well above the original 1024 so bursts
/// from 100+ concurrently-streaming subagents do not immediately lag SSE/WebSocket
/// subscribers into a resync. The production runtime can override this from config/env.
pub(crate) const DEFAULT_BUS_CAPACITY: usize = 8192;

/// Lossless, session-scoped input for the host's live busy indexes.
#[derive(Clone, Copy, Debug)]
pub(crate) enum SessionActivity {
    /// A turn lease was acquired or released.
    Turn(SessionId, bool),
    /// A turn boundary or extension may have started native service work.
    ServiceProbe(SessionId),
    /// First or last push lease for a session.
    ServiceLease(SessionId, bool),
}

/// Observer called inline to enqueue an activity update without blocking.
pub(crate) type SessionActivityObserver = dyn Fn(SessionActivity) + Send + Sync;

/// Host-side selection for a native event subscriber.
pub(crate) type EventInterest = dyn Fn(&Envelope) -> bool + Send + Sync;

type FilteredFeed = (Arc<EventInterest>, broadcast::Sender<Envelope>);

/// Separate fan-out for host observers and ordered client streams.
///
/// Publishers call [`EventBus::publish`]; observers hold a
/// [`broadcast::Receiver`] from [`EventBus::subscribe`]. Slow subscribers lag
/// after `capacity` buffered envelopes. Streaming clients resync from the store.
#[derive(Clone)]
pub struct EventBus {
    inner: Arc<EventBusInner>,
}

struct EventBusInner {
    tx: OnceLock<broadcast::Sender<Envelope>>,
    stream: OnceLock<broadcast::Sender<Envelope>>,
    activities: OnceLock<Mutex<Vec<Weak<SessionActivityObserver>>>>,
    filtered: OnceLock<Mutex<Vec<FilteredFeed>>>,
    capacity: usize,
}

impl EventBus {
    /// Create a bus with the given buffer capacity (clamped to at least 1).
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        Self {
            inner: Arc::new(EventBusInner {
                tx: OnceLock::new(),
                stream: OnceLock::new(),
                activities: OnceLock::new(),
                filtered: OnceLock::new(),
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

    /// Publish to clients and, except for transient deltas, host observers.
    pub fn publish(&self, envelope: Envelope) {
        let activity = match envelope.event {
            Event::MessageStarted { session, .. }
            | Event::MessageFinished { session, .. }
            | Event::SessionTitled { session, .. }
            | Event::Extension { session, .. } => SessionActivity::ServiceProbe(session),
            _ => return self.publish_frame(envelope),
        };
        self.publish_activity(activity);
        self.publish_frame(envelope);
    }

    fn publish_frame(&self, envelope: Envelope) {
        let live_delta = envelope.seq.0 == 0
            && matches!(
                envelope.event,
                Event::TextDelta { .. }
                    | Event::ReasoningDelta { .. }
                    | Event::ToolInputDelta { .. }
            );
        if let Some(subscribers) = self.inner.filtered.get() {
            subscribers
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .retain(|(interest, sender)| {
                    if sender.receiver_count() == 0 {
                        return false;
                    }
                    if interest(&envelope) {
                        let _ = sender.send(envelope.clone());
                    }
                    true
                });
        }
        let observers = self.inner.tx.get().filter(|_| !live_delta);
        let clients = self.inner.stream.get();
        match (observers, clients) {
            (Some(observers), Some(clients)) => {
                let _ = observers.send(envelope.clone());
                let _ = clients.send(envelope);
            }
            (Some(tx), None) | (None, Some(tx)) => {
                let _ = tx.send(envelope);
            }
            (None, None) => {}
        }
    }

    pub(crate) fn observe_activity(&self, observer: &Arc<SessionActivityObserver>) {
        self.inner
            .activities
            .get_or_init(Mutex::default)
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(Arc::downgrade(observer));
    }

    pub(crate) fn publish_activity(&self, activity: SessionActivity) {
        let Some(observers) = self.inner.activities.get() else {
            return;
        };
        observers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|observer| {
                let Some(observer) = observer.upgrade() else {
                    return false;
                };
                observer(activity);
                true
            });
    }

    /// Subscribe to durable events and transient non-delta notifications.
    #[must_use]
    pub fn subscribe(&self) -> broadcast::Receiver<Envelope> {
        self.inner
            .tx
            .get_or_init(|| broadcast::channel(self.capacity()).0)
            .subscribe()
    }

    /// Subscribe to events selected before they enter the subscriber's buffer.
    pub(crate) fn subscribe_filtered(
        &self,
        interest: Arc<EventInterest>,
    ) -> broadcast::Receiver<Envelope> {
        let (sender, receiver) = broadcast::channel(self.capacity());
        let mut subscribers = self
            .inner
            .filtered
            .get_or_init(Mutex::default)
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        subscribers.retain(|(_, sender)| sender.receiver_count() != 0);
        subscribers.push((interest, sender));
        receiver
    }

    /// Subscribe to the client feed, including transient deltas. All client
    /// events use one ring to preserve part starts, deltas and snapshots in
    /// publication order. Lag requires resync from the durable log.
    #[must_use]
    pub fn subscribe_stream(&self) -> broadcast::Receiver<Envelope> {
        self.inner
            .stream
            .get_or_init(|| broadcast::channel(self.capacity()).0)
            .subscribe()
    }

    /// Number of active host observers.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn receiver_count(&self) -> usize {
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
        use hya_native_v3_wire::domain::{Event, EventSeq};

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
