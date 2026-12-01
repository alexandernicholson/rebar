//! Per-runtime timer service behind [`send_after`](super::send_after).
//!
//! A pending timer is an entry in its runtime's deadline heap rather than a
//! task of its own: one driver task per runtime routes due messages, and
//! cancelling a timer is a single atomic store. Cancelled entries are dropped
//! lazily, when they reach the front of the heap or in a sweep once they may
//! make up half of it, so they cannot pile up until their deadline.

use std::cell::RefCell;
use std::cmp::Ordering as CmpOrdering;
use std::collections::binary_heap::PeekMut;
use std::collections::{BinaryHeap, VecDeque};
use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Duration;

use tokio::runtime::{Handle, Id};
use tokio::sync::Notify;
use tokio::time::Instant;

use crate::process::ProcessId;
use crate::router::MessageRouter;

const PENDING: u8 = 0;
const FIRING: u8 = 1;
const FINISHED: u8 = 2;

/// Cancellations below which no sweep is attempted.
const MIN_SWEEP: usize = 64;

/// Heap (and due-batch) capacity kept however few timers are queued.
const MIN_CAPACITY: usize = 1024;

/// State of one scheduled timer, shared with its `TimerRef`.
pub struct TimerState {
    state: AtomicU8,
    service: Weak<TimerService>,
}

impl TimerState {
    /// Cancel the timer unless it already started firing.
    pub fn cancel(&self) {
        let cancelled = self
            .state
            .compare_exchange(PENDING, FINISHED, Ordering::AcqRel, Ordering::Acquire)
            .is_ok();
        if cancelled && let Some(service) = self.service.upgrade() {
            service.note_cancelled();
        }
    }

    /// Whether the timer fired or was cancelled.
    pub fn is_finished(&self) -> bool {
        self.state.load(Ordering::Acquire) == FINISHED
    }

    fn is_pending(&self) -> bool {
        self.state.load(Ordering::Acquire) == PENDING
    }

    /// Claim the timer for firing; fails if it was cancelled.
    fn claim(&self) -> bool {
        self.state
            .compare_exchange(PENDING, FIRING, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    fn finish(&self) {
        self.state.store(FINISHED, Ordering::Release);
    }
}

/// A message to route once its deadline passes.
struct Scheduled {
    deadline: Instant,
    /// Creation order, so timers with equal deadlines fire in that order.
    seq: u64,
    state: Arc<TimerState>,
    router: Arc<dyn MessageRouter>,
    from: ProcessId,
    dest: ProcessId,
    payload: rmpv::Value,
}

impl Scheduled {
    fn fire(self) {
        let Self {
            state,
            router,
            from,
            dest,
            payload,
            ..
        } = self;
        if state.claim() {
            // A panicking router must not take the driver, and with it every
            // other timer of the runtime, down.
            let _ =
                std::panic::catch_unwind(AssertUnwindSafe(|| router.route(from, dest, payload)));
            state.finish();
        }
    }
}

// `BinaryHeap` is a max-heap: order by reversed `(deadline, seq)` so the
// earliest deadline is on top.
impl Ord for Scheduled {
    fn cmp(&self, other: &Self) -> CmpOrdering {
        (other.deadline, other.seq).cmp(&(self.deadline, self.seq))
    }
}

impl PartialOrd for Scheduled {
    fn partial_cmp(&self, other: &Self) -> Option<CmpOrdering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for Scheduled {
    fn eq(&self, other: &Self) -> bool {
        self.seq == other.seq
    }
}

impl Eq for Scheduled {}

#[derive(Default)]
struct Queue {
    heap: BinaryHeap<Scheduled>,
    next_seq: u64,
    /// Deadline the driver sleeps until; `None` while it waits for any timer.
    armed: Option<Instant>,
}

impl Queue {
    /// Release capacity left over from a burst of timers.
    fn trim(&mut self) {
        let len = self.heap.len();
        if self.heap.capacity() > MIN_CAPACITY.max(4 * len) {
            self.heap.shrink_to(MIN_CAPACITY.max(2 * len));
        }
    }
}

/// The timer service of one tokio runtime.
#[derive(Default)]
struct TimerService {
    queue: Mutex<Queue>,
    /// Wakes the driver when a timer becomes the earliest one.
    wake: Notify,
    /// Cancellations since the last sweep. An overestimate: the driver drops
    /// cancelled entries without counting them down.
    cancelled: AtomicUsize,
    /// Mirror of the heap length, so cancellations can check the sweep
    /// threshold without taking the lock.
    queued: AtomicUsize,
    /// The driver is gone (runtime shutdown): nothing fires any more.
    closed: AtomicBool,
}

thread_local! {
    /// The service of the runtime this thread last scheduled a timer on.
    static CURRENT: RefCell<Option<(Id, Weak<TimerService>)>> = const { RefCell::new(None) };
}

/// Services of the runtimes with a running driver.
static SERVICES: Mutex<Vec<(Id, Weak<TimerService>)>> = Mutex::new(Vec::new());

/// Route `payload` from `from` to `dest` once `delay` has passed, driven by
/// the current runtime's service.
///
/// # Panics
///
/// Panics outside a tokio runtime, like `tokio::spawn`.
pub fn send_after(
    router: Arc<dyn MessageRouter>,
    from: ProcessId,
    dest: ProcessId,
    payload: rmpv::Value,
    delay: Duration,
) -> Arc<TimerState> {
    let service = TimerService::current();
    let state = Arc::new(TimerState {
        state: AtomicU8::new(PENDING),
        service: Arc::downgrade(&service),
    });
    let deadline = Instant::now() + delay;
    let mut queue = service.lock();
    if service.closed.load(Ordering::Acquire) {
        state.finish();
        return state;
    }
    let seq = queue.next_seq;
    queue.next_seq += 1;
    queue.heap.push(Scheduled {
        deadline,
        seq,
        state: Arc::clone(&state),
        router,
        from,
        dest,
        payload,
    });
    service.queued.store(queue.heap.len(), Ordering::Relaxed);
    let earliest = queue.armed.is_none_or(|armed| deadline < armed);
    if earliest {
        queue.armed = Some(deadline);
    }
    drop(queue);
    if earliest {
        service.wake.notify_one();
    }
    state
}

impl TimerService {
    /// The service of the current runtime, started on first use.
    fn current() -> Arc<Self> {
        let handle = Handle::current();
        let id = handle.id();
        let cached = CURRENT
            .try_with(|current| {
                current
                    .borrow()
                    .as_ref()
                    .filter(|(runtime, _)| *runtime == id)
                    .and_then(|(_, service)| service.upgrade())
            })
            .ok()
            .flatten()
            .filter(|service| service.is_open());
        if let Some(service) = cached {
            return service;
        }
        let service = Self::start(&handle, id);
        let _ = CURRENT.try_with(|current| {
            *current.borrow_mut() = Some((id, Arc::downgrade(&service)));
        });
        service
    }

    /// Find the service of runtime `id`, or start one on `handle`.
    fn start(handle: &Handle, id: Id) -> Arc<Self> {
        let mut services = SERVICES.lock().unwrap_or_else(PoisonError::into_inner);
        services.retain(|(_, service)| service.upgrade().is_some_and(|s| s.is_open()));
        if let Some(service) = services
            .iter()
            .find(|(runtime, _)| *runtime == id)
            .and_then(|(_, service)| service.upgrade())
        {
            return service;
        }
        let service = Arc::new(Self::default());
        handle.spawn(
            Driver {
                service: Arc::clone(&service),
            }
            .run(),
        );
        services.push((id, Arc::downgrade(&service)));
        service
    }

    fn is_open(&self) -> bool {
        !self.closed.load(Ordering::Acquire)
    }

    fn lock(&self) -> MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Count a cancellation and sweep cancelled entries once they may make up
    /// half of the heap.
    fn note_cancelled(&self) {
        let cancelled = self.cancelled.fetch_add(1, Ordering::Relaxed) + 1;
        if cancelled < MIN_SWEEP || cancelled * 2 < self.queued.load(Ordering::Relaxed) {
            return;
        }
        let mut queue = self.lock();
        // Re-check: another cancellation may have swept while this one waited.
        if self.cancelled.load(Ordering::Relaxed) * 2 < queue.heap.len() {
            return;
        }
        queue.heap.retain(|timer| timer.state.is_pending());
        queue.trim();
        self.cancelled.store(0, Ordering::Relaxed);
        self.queued.store(queue.heap.len(), Ordering::Relaxed);
    }

    /// Move every due timer into `due` and return the next deadline.
    fn take_due(&self, now: Instant, due: &mut VecDeque<Scheduled>) -> Option<Instant> {
        let mut queue = self.lock();
        while let Some(top) = queue.heap.peek_mut() {
            if !top.state.is_pending() {
                PeekMut::pop(top);
            } else if top.deadline <= now {
                due.push_back(PeekMut::pop(top));
            } else {
                break;
            }
        }
        queue.trim();
        self.queued.store(queue.heap.len(), Ordering::Relaxed);
        queue.armed = queue.heap.peek().map(|top| top.deadline);
        queue.armed
    }

    /// Mark the service closed and every pending timer finished.
    fn close(&self) {
        let mut queue = self.lock();
        self.closed.store(true, Ordering::Release);
        self.queued.store(0, Ordering::Relaxed);
        for timer in queue.heap.drain() {
            timer.state.finish();
        }
    }
}

/// The task that fires a service's timers. Dropping it, when its runtime
/// shuts down, closes the service.
struct Driver {
    service: Arc<TimerService>,
}

impl Driver {
    async fn run(self) {
        let mut due = VecDeque::new();
        let sleep = tokio::time::sleep_until(Instant::now());
        tokio::pin!(sleep);
        loop {
            let next = self.service.take_due(Instant::now(), &mut due);
            while let Some(timer) = due.pop_front() {
                timer.fire();
            }
            due.shrink_to(MIN_CAPACITY);
            if let Some(deadline) = next {
                sleep.as_mut().reset(deadline);
                tokio::select! {
                    () = &mut sleep => {}
                    () = self.service.wake.notified() => {}
                }
            } else {
                self.service.wake.notified().await;
            }
        }
    }
}

impl Drop for Driver {
    fn drop(&mut self) {
        self.service.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::process::SendError;
    use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};

    /// Records the destination of every routed message.
    struct Recorder(UnboundedSender<ProcessId>);

    impl MessageRouter for Recorder {
        fn route(&self, _: ProcessId, to: ProcessId, _: rmpv::Value) -> Result<(), SendError> {
            let _ = self.0.send(to);
            Ok(())
        }
    }

    /// Panics on its first route, then records like [`Recorder`].
    struct PanicsOnce(AtomicBool, Recorder);

    impl MessageRouter for PanicsOnce {
        fn route(
            &self,
            from: ProcessId,
            to: ProcessId,
            payload: rmpv::Value,
        ) -> Result<(), SendError> {
            assert!(self.0.swap(true, Ordering::SeqCst), "first route panics");
            self.1.route(from, to, payload)
        }
    }

    fn pid(id: u64) -> ProcessId {
        ProcessId::new(1, id)
    }

    #[tokio::test]
    async fn panicking_router_does_not_stop_other_timers() {
        let (tx, mut rx) = unbounded_channel();
        let router: Arc<dyn MessageRouter> =
            Arc::new(PanicsOnce(AtomicBool::new(false), Recorder(tx)));
        let first = send_after(
            Arc::clone(&router),
            pid(0),
            pid(1),
            rmpv::Value::Nil,
            Duration::from_millis(1),
        );
        let second = send_after(
            router,
            pid(0),
            pid(2),
            rmpv::Value::Nil,
            Duration::from_millis(5),
        );
        let delivered = tokio::time::timeout(Duration::from_secs(1), rx.recv())
            .await
            .unwrap();
        assert_eq!(delivered, Some(pid(2)));
        assert!(first.is_finished());
        assert!(second.is_finished());
    }

    #[tokio::test]
    async fn equal_deadlines_fire_in_creation_order() {
        let (tx, mut rx) = unbounded_channel();
        let router: Arc<dyn MessageRouter> = Arc::new(Recorder(tx));
        tokio::time::pause();
        for id in 1..=3 {
            let _ = send_after(
                Arc::clone(&router),
                pid(0),
                pid(id),
                rmpv::Value::Nil,
                Duration::ZERO,
            );
        }
        for id in 1..=3 {
            assert_eq!(rx.recv().await, Some(pid(id)));
        }
    }

    #[test]
    fn each_runtime_drives_its_own_timers() {
        let build = || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
        };
        let (first, second) = (build(), build());
        let (tx, mut rx) = unbounded_channel();
        let router: Arc<dyn MessageRouter> = Arc::new(Recorder(tx));
        // Both runtimes stay alive; this thread drives one at a time, so a
        // timer queued on the idle runtime would never fire.
        for (rt, dest) in [(&first, pid(1)), (&second, pid(2)), (&first, pid(3))] {
            rt.block_on(async {
                let _ = send_after(
                    Arc::clone(&router),
                    pid(0),
                    dest,
                    rmpv::Value::Nil,
                    Duration::from_millis(1),
                );
                let delivered = tokio::time::timeout(Duration::from_secs(1), rx.recv()).await;
                assert_eq!(delivered.unwrap(), Some(dest));
            });
        }
    }

    #[test]
    fn runtime_shutdown_finishes_pending_timers() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (tx, _rx) = unbounded_channel();
        let router: Arc<dyn MessageRouter> = Arc::new(Recorder(tx));
        let timer = rt.block_on(async {
            send_after(
                router,
                pid(0),
                pid(1),
                rmpv::Value::Nil,
                Duration::from_secs(3600),
            )
        });
        assert!(!timer.is_finished());
        drop(rt);
        assert!(timer.is_finished());
    }

    #[tokio::test]
    async fn cancelled_timers_are_swept() {
        let (tx, _rx) = unbounded_channel();
        let router: Arc<dyn MessageRouter> = Arc::new(Recorder(tx));
        let timers: Vec<_> = (0..1000)
            .map(|_| {
                send_after(
                    Arc::clone(&router),
                    pid(0),
                    pid(1),
                    rmpv::Value::Nil,
                    Duration::from_secs(3600),
                )
            })
            .collect();
        let service = TimerService::current();
        assert_eq!(service.lock().heap.len(), 1000);
        for timer in &timers {
            timer.cancel();
        }
        let queued = service.lock().heap.len();
        assert!(queued <= MIN_SWEEP, "cancelled timers linger: {queued}");
    }
}
