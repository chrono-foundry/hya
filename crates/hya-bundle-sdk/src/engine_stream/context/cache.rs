//! Instance-local storage. Take the previous entry out of circulation
//! before reading the suffix. In-flight inputs are owned by their workers.
use super::view::{Input, Outcome, Part, Prompt};
use crate::engine::context::build_request::Tool;
use crate::{CallContext, CallError, ServiceTask};
use std::{
    collections::VecDeque,
    mem::{size_of, size_of_val},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{sync::Notify, time::Instant};

const IDLE: Duration = Duration::from_secs(60);
const ARC_HEADER: usize = 2 * size_of::<usize>();

pub(super) struct Snapshot {
    pub prompt: Arc<Prompt>,
    pub messages: Vec<Arc<[Part]>>,
}

impl Snapshot {
    // Charge allocations by capacity, including fragmented large bodies.
    // No payload reads, JSON encoding or traversal of private model state.
    fn bytes(&self) -> usize {
        let mut size = size_of::<Entry>()
            + ARC_HEADER
            + size_of::<Prompt>()
            + self.prompt.system.capacity()
            + self.prompt.tools.capacity() * size_of::<Tool>()
            + self.messages.capacity() * size_of::<Arc<[Part]>>();
        for tool in &self.prompt.tools {
            size += tool.name.capacity()
                + tool.description.capacity()
                + tool.input_schema_json.capacity()
                + tool.output_schema_json.as_ref().map_or(0, Vec::capacity);
        }
        for parts in &self.messages {
            size += ARC_HEADER + size_of_val(parts.as_ref());
            for part in parts.iter() {
                size += match part {
                    Part::Text(s) | Part::Reasoning(s) => s.capacity(),
                    Part::Media(m, s) => {
                        m.media_type.capacity()
                            + m.filename.as_ref().map_or(0, String::capacity)
                            + s.capacity()
                    }
                    Part::Tool(c, outcome) => {
                        c.name.capacity()
                            + c.input_json.capacity()
                            + c.error_value_json.as_ref().map_or(0, Vec::capacity)
                            + match outcome {
                                Outcome::Text(s) | Outcome::Error(s) => s.capacity(),
                                Outcome::Json(v) => v.capacity(),
                                Outcome::Pending => 0,
                            }
                    }
                };
            }
        }
        size
    }
}

struct Entry {
    id: [u8; 16],
    until: Instant,
    bytes: usize,
    snapshot: Snapshot,
}

#[derive(Default)]
struct Store {
    entries: VecDeque<Entry>,
    bytes: usize,
}

impl Store {
    fn evict(&mut self) {
        if let Some(entry) = self.entries.pop_front() {
            self.bytes -= entry.bytes;
        }
    }

    fn expire(&mut self) -> Option<Instant> {
        let now = Instant::now();
        while let Some(entry) = self.entries.front() {
            if entry.until > now {
                return Some(entry.until);
            }
            self.evict();
        }
        None
    }
}

/// Create once per service instance and share among its stream workers.
#[derive(Clone)]
pub struct Cache {
    store: Arc<Mutex<Store>>,
    wake: Arc<Notify>,
}

impl Cache {
    /// Start idle expiration alongside the service. Stop the returned task
    /// with the other workers before unloading the instance.
    pub fn start(ctx: &CallContext<'_>) -> Result<(Self, ServiceTask), CallError> {
        let cache = Self {
            store: Arc::default(),
            wake: Arc::default(),
        };
        let owner = cache.clone();
        let task = ctx.spawn_service(move |ctx| {
            Box::pin(async move {
                loop {
                    let until = owner.lock().expire();
                    tokio::select! {
                        () = ctx.cancellation().cancelled() => return Ok(()),
                        () = async {
                            match until {
                                Some(until) => tokio::time::sleep_until(until).await,
                                None => owner.wake.notified().await,
                            }
                        } => {}
                    }
                }
            })
        })?;
        Ok((cache, task))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Store> {
        self.store
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(super) fn take(&self, id: &[u8]) -> Option<Snapshot> {
        let mut store = self.lock();
        store.expire();
        let index = store.entries.iter().rposition(|e| e.id == id)?;
        let entry = store.entries.remove(index)?;
        store.bytes -= entry.bytes;
        Some(entry.snapshot)
    }

    pub(super) fn retain(&self, id: [u8; 16], input: Input, limit: u64) -> bool {
        if limit == 0 {
            return false;
        }
        let mut messages = Vec::with_capacity(input.begin.message_count as usize);
        for unit in input.units {
            messages.extend(unit.messages.into_iter().map(|m| m.parts));
        }
        let snapshot = Snapshot {
            prompt: input.prompt,
            messages,
        };
        let bytes = snapshot.bytes();
        if bytes as u64 > limit {
            return false;
        }
        let mut store = self.lock();
        while store.bytes as u64 > limit - bytes as u64 {
            store.evict();
        }
        let wake = store.entries.is_empty();
        store.entries.push_back(Entry {
            id,
            until: Instant::now() + IDLE,
            bytes,
            snapshot,
        });
        store.bytes += bytes;
        if wake {
            self.wake.notify_one();
        }
        true
    }
}
