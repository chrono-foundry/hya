use hya_native_v3_wire::domain::{Envelope, Event, SessionId};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, Weak};
use tokio::sync::broadcast;

pub const DEFAULT_BUS_CAPACITY: usize = 8192;
#[derive(Clone, Copy, Debug)]
pub enum SessionActivity {
    Turn(SessionId, bool),
    ServiceLease(SessionId, bool),
}
pub type SessionActivityObserver = dyn Fn(SessionActivity) + Send + Sync;
pub(crate) type EventInterest = dyn Fn(&Envelope) -> bool + Send + Sync;
type FilteredFeed = (Arc<EventInterest>, broadcast::Sender<Envelope>);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Clone)]
pub struct EventBus {
    inner: Arc<EventBusInner>,
}
#[derive(Default)]
struct EventBusInner {
    tx: OnceLock<broadcast::Sender<Envelope>>,
    stream: OnceLock<broadcast::Sender<Envelope>>,
    activities: OnceLock<Mutex<Vec<Weak<SessionActivityObserver>>>>,
    filtered: OnceLock<Mutex<Vec<FilteredFeed>>>,
    capacity: usize,
}
impl EventBus {
    pub fn new(capacity: usize) -> Self {
        Self {
            inner: Arc::new(EventBusInner {
                capacity: capacity.max(1),
                ..Default::default()
            }),
        }
    }
    pub fn capacity(&self) -> usize {
        self.inner.capacity
    }
    fn sub(&self, slot: &OnceLock<broadcast::Sender<Envelope>>) -> broadcast::Receiver<Envelope> {
        slot.get_or_init(|| broadcast::channel(self.inner.capacity).0)
            .subscribe()
    }
    pub fn publish(&self, env: Envelope) {
        let live_delta = env.seq.0 == 0
            && matches!(
                env.event,
                Event::TextDelta { .. }
                    | Event::ReasoningDelta { .. }
                    | Event::ToolInputDelta { .. }
            );
        if let Some(subs) = self.inner.filtered.get() {
            lock(subs).retain(|(interest, tx)| {
                if tx.receiver_count() == 0 {
                    return false;
                }
                if interest(&env) {
                    let _ = tx.send(env.clone());
                }
                true
            });
        }
        match (
            self.inner.tx.get().filter(|_| !live_delta),
            self.inner.stream.get(),
        ) {
            (Some(a), Some(b)) => {
                let _ = a.send(env.clone());
                let _ = b.send(env);
            }
            (Some(tx), None) | (None, Some(tx)) => {
                let _ = tx.send(env);
            }
            (None, None) => {}
        }
    }
    pub(crate) fn observe_activity(&self, o: &Arc<SessionActivityObserver>) {
        lock(self.inner.activities.get_or_init(Mutex::default)).push(Arc::downgrade(o));
    }
    pub(crate) fn publish_activity(&self, act: SessionActivity) {
        if let Some(obs) = self.inner.activities.get() {
            lock(obs).retain(|w| {
                w.upgrade().is_some_and(|o| {
                    o(act);
                    true
                })
            });
        }
    }
    pub fn subscribe(&self) -> broadcast::Receiver<Envelope> {
        self.sub(&self.inner.tx)
    }
    pub fn subscribe_filtered(
        &self,
        interest: Arc<EventInterest>,
    ) -> broadcast::Receiver<Envelope> {
        let (tx, rx) = broadcast::channel(self.inner.capacity);
        let mut subs = lock(self.inner.filtered.get_or_init(Mutex::default));
        subs.retain(|(_, s)| s.receiver_count() != 0);
        subs.push((interest, tx));
        rx
    }
    pub fn subscribe_stream(&self) -> broadcast::Receiver<Envelope> {
        self.sub(&self.inner.stream)
    }
    #[cfg(test)]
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
    use hya_native_v3_wire::domain::EventSeq;

    #[test]
    fn bus_capacity_clamping_and_post_subscribe_delivery() {
        assert_eq!(
            (
                EventBus::new(4096).capacity(),
                EventBus::default().capacity(),
                DEFAULT_BUS_CAPACITY,
                EventBus::new(0).capacity()
            ),
            (4096, 8192, 8192, 1)
        );
        let (bus, mut env) = (
            EventBus::new(2),
            Envelope {
                seq: EventSeq(1),
                ts_millis: 0,
                event: Event::Error {
                    session: None,
                    code: String::new(),
                    message: String::new(),
                    failed_message: None,
                },
            },
        );
        let pub_bus = bus.clone();
        pub_bus.publish(env.clone());
        assert_eq!(bus.receiver_count(), 0);
        let mut rx = bus.subscribe();
        assert_eq!(pub_bus.receiver_count(), 1);
        assert!(matches!(
            rx.try_recv(),
            Err(broadcast::error::TryRecvError::Empty)
        ));
        env.seq = EventSeq(2);
        pub_bus.publish(env.clone());
        assert_eq!(rx.try_recv().ok(), Some(env));
    }
}
