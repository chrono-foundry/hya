//! Shared bounded workers for cooperative filesystem scans.

use std::collections::VecDeque;
use std::sync::{Condvar, LazyLock, Mutex, OnceLock};
use std::task::Poll;
use std::thread;

use tokio::sync::oneshot;

const MAX_WORKERS: usize = 8;

type Job = Box<dyn FnMut() -> bool + Send>;

struct Queue {
    jobs: Mutex<VecDeque<Job>>,
    ready: Condvar,
}

impl Queue {
    fn push(&self, job: Job) {
        self.jobs
            .lock()
            .unwrap_or_else(|_| unreachable!("scan queue poisoned"))
            .push_back(job);
        self.ready.notify_one();
    }

    fn work(&self) {
        loop {
            let mut job = {
                let guard = self
                    .jobs
                    .lock()
                    .unwrap_or_else(|_| unreachable!("scan queue poisoned"));
                self.ready
                    .wait_while(guard, |jobs| jobs.is_empty())
                    .unwrap_or_else(|_| unreachable!("scan queue poisoned"))
                    .pop_front()
                    .unwrap_or_else(|| unreachable!("scan queue was ready"))
            };
            // A tool panic drops its reply sender without taking a worker away
            // from any other scan.
            if matches!(
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(&mut job)),
                Ok(true)
            ) {
                self.push(job);
            }
        }
    }
}

/// Number of workers shared by all scans in this process.
#[must_use]
pub(crate) fn worker_count() -> usize {
    static COUNT: OnceLock<usize> = OnceLock::new();
    *COUNT.get_or_init(|| {
        thread::available_parallelism()
            .map_or(1, usize::from)
            .min(MAX_WORKERS)
    })
}

/// Run one bounded step of a scan at a time. A pending step goes to the back
/// of the queue so workers can serve other callers. Dropping the returned
/// receiver stops the scan at the next step boundary.
pub(crate) fn schedule<T: Send + 'static>(
    mut step: impl FnMut() -> Poll<T> + Send + 'static,
) -> oneshot::Receiver<T> {
    static QUEUE: Queue = Queue {
        jobs: Mutex::new(VecDeque::new()),
        ready: Condvar::new(),
    };
    static START: LazyLock<()> = LazyLock::new(|| {
        for _ in 0..worker_count() {
            thread::Builder::new()
                .name("hya-scan".into())
                .spawn(|| QUEUE.work())
                .unwrap_or_else(|error| panic!("start filesystem scan worker: {error}"));
        }
    });
    LazyLock::force(&START);
    let (reply, receiver) = oneshot::channel();
    let mut reply = Some(reply);
    QUEUE.push(Box::new(move || {
        if reply
            .as_ref()
            .unwrap_or_else(|| unreachable!("completed scan was rescheduled"))
            .is_closed()
        {
            return false;
        }
        match step() {
            Poll::Pending => true,
            Poll::Ready(value) => {
                let _ = reply
                    .take()
                    .unwrap_or_else(|| unreachable!("completed scan was rescheduled"))
                    .send(value);
                false
            }
        }
    }));
    receiver
}
