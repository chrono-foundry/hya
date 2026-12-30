//! Allocation and throughput regression tests for `HookChain` steady-state dispatch.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::Instant;

use futures::future::BoxFuture;
use hya_bundle_catalog::bundle::BundleCatalog;
use hya_domain::domain::{Envelope, Event, EventSeq, MessageId, PartId, SessionId};
use hya_runtime_catalog::hooks::{HookChain, HookEntry, HookPoint, NativeHook, ScopedHook};
use hya_runtime_catalog::mount_table::{ExecutionMode, MountNode, MountTopology, ScopeTier};
use hya_runtime_catalog::{
    AgentCatalog, BARE_AGENT_ID, RuntimeRegistry, RuntimeSource, RuntimeSourceId,
};
use hya_tool_runtime::tool::ToolRegistry;
use hya_tool_runtime::tool::host_runtime::HostError;
use serde_json::Value;

struct CountingAlloc;

static COUNTING_ENABLED: AtomicBool = AtomicBool::new(false);
static ALLOC_CALLS: AtomicU64 = AtomicU64::new(0);
static ALLOC_BYTES: AtomicU64 = AtomicU64::new(0);

unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if COUNTING_ENABLED.load(Ordering::Relaxed) {
            ALLOC_CALLS.fetch_add(1, Ordering::Relaxed);
            ALLOC_BYTES.fetch_add(layout.size() as u64, Ordering::Relaxed);
        }
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        if COUNTING_ENABLED.load(Ordering::Relaxed) {
            ALLOC_CALLS.fetch_add(1, Ordering::Relaxed);
            ALLOC_BYTES.fetch_add(new_size as u64, Ordering::Relaxed);
        }
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc;

fn measure_allocs<R>(f: impl FnOnce() -> R) -> (R, u64, u64) {
    ALLOC_CALLS.store(0, Ordering::SeqCst);
    ALLOC_BYTES.store(0, Ordering::SeqCst);
    COUNTING_ENABLED.store(true, Ordering::SeqCst);
    let result = f();
    COUNTING_ENABLED.store(false, Ordering::SeqCst);
    let calls = ALLOC_CALLS.load(Ordering::SeqCst);
    let bytes = ALLOC_BYTES.load(Ordering::SeqCst);
    (result, calls, bytes)
}

struct CountingNativeHook {
    id: String,
    points: Vec<HookPoint>,
    declared: Vec<String>,
    events_seen: Arc<AtomicUsize>,
}

impl NativeHook for CountingNativeHook {
    fn id(&self) -> &str {
        &self.id
    }

    fn hook_points(&self) -> &[HookPoint] {
        &self.points
    }

    fn declared_points(&self) -> &[String] {
        &self.declared
    }

    fn on_event(&self, _envelope: &Envelope) {
        self.events_seen.fetch_add(1, Ordering::Relaxed);
    }
}

struct CountingScopedHook {
    events_seen: Arc<AtomicUsize>,
}

impl ScopedHook for CountingScopedHook {
    fn observes(&self, admits: &dyn Fn(&str) -> bool) -> bool {
        ["event", "session.idle", "session.error"]
            .into_iter()
            .any(admits)
    }

    fn observe(&self, _envelope: &Envelope, admits: &dyn Fn(&str) -> bool) {
        if admits("event") {
            self.events_seen.fetch_add(1, Ordering::Relaxed);
        }
        if admits("session.idle") {
            self.events_seen.fetch_add(1, Ordering::Relaxed);
        }
        if admits("session.error") {
            self.events_seen.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn invoke_declared<'a>(
        &'a self,
        _session: Option<SessionId>,
        _point: &'a str,
        _input: Value,
    ) -> BoxFuture<'a, Result<Option<Value>, HostError>> {
        Box::pin(async { Ok(None) })
    }
}

fn build_mounted_chain(count: usize) -> (HookChain, Arc<AtomicUsize>, Arc<AtomicUsize>) {
    let legacy_seen = Arc::new(AtomicUsize::new(0));
    let scoped_seen = Arc::new(AtomicUsize::new(0));
    let mut sources = Vec::with_capacity(count);
    for i in 0..count {
        let provider_id = format!("acme/perf-bundle-{i:02}");
        let mut mount_nodes = vec![
            MountNode::new(
                "hya.hook/event",
                &provider_id,
                MountTopology::FanOut,
                ExecutionMode::Scoped,
                ScopeTier::Global,
            ),
            MountNode::new(
                "hya.hook/session.idle",
                &provider_id,
                MountTopology::FanOut,
                ExecutionMode::Scoped,
                ScopeTier::Global,
            ),
            MountNode::new(
                "hya.hook/session.error",
                &provider_id,
                MountTopology::FanOut,
                ExecutionMode::Scoped,
                ScopeTier::Global,
            ),
            MountNode::new(
                "hya.hook/tool.execute.before",
                &provider_id,
                MountTopology::OrderedPipeline,
                ExecutionMode::Scoped,
                ScopeTier::Global,
            ),
            MountNode::new(
                "hya.hook/acme/perf:custom",
                &provider_id,
                MountTopology::OrderedPipeline,
                ExecutionMode::Scoped,
                ScopeTier::Global,
            ),
        ];
        if i > 0 {
            let prev = format!("acme/perf-bundle-{:02}", i - 1);
            mount_nodes[3].after.push(prev.clone());
            mount_nodes[4].after.push(prev);
        }
        let native: Arc<dyn NativeHook> = Arc::new(CountingNativeHook {
            id: provider_id.clone(),
            points: vec![
                HookPoint::EventObserve,
                HookPoint::ToolExecuteBefore,
                HookPoint::ChatParams,
            ],
            declared: vec!["acme/perf:custom".into()],
            events_seen: Arc::clone(&legacy_seen),
        });
        let mut entry = HookEntry::new(native);
        if i % 2 == 0 {
            entry = entry.with_scoped_hook(Arc::new(CountingScopedHook {
                events_seen: Arc::clone(&scoped_seen),
            }));
        }
        let source = RuntimeSource::new(
            RuntimeSourceId::bundle(&provider_id),
            [i as u8; 32],
            Arc::new(()),
            Vec::new(),
        )
        .with_mount_nodes(mount_nodes)
        .with_native_integrations(vec![entry], Vec::new(), Vec::new(), Vec::new());
        sources.push(source);
    }

    let catalog =
        Arc::new(AgentCatalog::new(Arc::new(BundleCatalog::default())).expect("agent catalog"));
    let registry = RuntimeRegistry::new(ToolRegistry::default(), catalog);
    registry
        .refresh(|c| c.upsert_sources(sources))
        .expect("refresh mounted perf sources");
    let binding = registry.bind_turn(Path::new(".")).expect("bind turn");
    let chain = HookChain::new(binding.bundle_hooks_for_agent(BARE_AGENT_ID));
    (chain, legacy_seen, scoped_seen)
}

#[test]
fn steady_state_dispatch_zero_allocations_with_16_mounted_hooks() {
    let (chain, legacy_seen, scoped_seen) = build_mounted_chain(16);
    assert_eq!(chain.entries().len(), 16);

    let committed_env = Envelope {
        seq: EventSeq(1),
        ts_millis: 0,
        event: Event::TextDelta {
            session: SessionId::new(),
            message: MessageId::new(),
            part: PartId::new(),
            delta: "tok".into(),
        },
    };
    let live_env = Envelope {
        seq: EventSeq(0),
        ts_millis: 0,
        event: Event::TextDelta {
            session: SessionId::new(),
            message: MessageId::new(),
            part: PartId::new(),
            delta: "tok".into(),
        },
    };

    const ITERS: usize = 2_000;
    let started = Instant::now();
    let ((obs_committed, obs_live, has_legacy, handles_before, declares_custom), allocs, bytes) =
        measure_allocs(|| {
            let mut obs_committed = false;
            let mut obs_live = false;
            let mut has_legacy = false;
            let mut handles_before = false;
            let mut declares_custom = false;
            for _ in 0..ITERS {
                obs_committed = chain.observes(false);
                obs_live = chain.observes(true);
                has_legacy = chain.enqueue_scoped_events(&committed_env);
                let _ = chain.enqueue_scoped_events(&live_env);
                chain.dispatch_legacy_event(&committed_env);
                chain.dispatch_legacy_event(&live_env);
                handles_before = chain.handles(HookPoint::ToolExecuteBefore);
                declares_custom = chain.declares("acme/perf:custom");
            }
            (
                obs_committed,
                obs_live,
                has_legacy,
                handles_before,
                declares_custom,
            )
        });
    let elapsed = started.elapsed();

    assert!(obs_committed);
    assert!(!obs_live);
    assert!(has_legacy);
    assert!(handles_before);
    assert!(declares_custom);
    assert_eq!(legacy_seen.load(Ordering::Relaxed), ITERS * 8);
    assert_eq!(scoped_seen.load(Ordering::Relaxed), ITERS * 8 * 3);

    eprintln!(
        "hook_chain_dispatch_perf: iters={ITERS} elapsed_us={} ns_per_iter={:.0} allocs={} bytes={}",
        elapsed.as_micros(),
        elapsed.as_nanos() as f64 / ITERS as f64,
        allocs,
        bytes,
    );
    assert_eq!(
        allocs, 0,
        "steady-state HookChain dispatch must not allocate on the heap (saw {allocs} allocs, {bytes} bytes)"
    );
}
