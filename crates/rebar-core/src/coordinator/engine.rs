use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use tokio::sync::{mpsc, oneshot};

use crate::process::mailbox::{Mailbox, MailboxRx};
use crate::process::table::{ProcessHandle, ProcessTable};
use crate::process::{Message, ProcessId};
use crate::runtime::Runtime;

use super::{CoordinatorError, CoordinatorSpec, WorkerId, WorkerInfo};

/// Ceiling for a worker's stored average response time (microseconds).
/// Clamping keeps the load score `(in_flight + 1) * avg` well within `u64`
/// even for a degenerate worker, so scheduling math never overflows.
/// ~1 hour is far longer than any sane task and leaves enormous headroom.
const MAX_AVG_RESPONSE_US: u64 = 3_600_000_000;

/// Upper bound on concurrent in-flight submits from [`CoordinatorHandle::submit_many`].
/// Caps how many reply PIDs land in the global process table at once.
const SUBMIT_MANY_MAX_CONCURRENCY: usize = 64;

// ---------------------------------------------------------------------------
// Internal messages
// ---------------------------------------------------------------------------

enum CoordMsg {
    Register {
        pid: ProcessId,
        metadata: rmpv::Value,
        reply: oneshot::Sender<Result<WorkerId, CoordinatorError>>,
    },
    Unregister {
        id: WorkerId,
        reply: oneshot::Sender<Result<(), CoordinatorError>>,
    },
    /// Pick a worker for a new task. The submitter sends the task and awaits
    /// the result itself, so the coordinator loop only schedules.
    Submit {
        reply: oneshot::Sender<Result<Lease, CoordinatorError>>,
    },
    ListWorkers {
        reply: oneshot::Sender<Vec<WorkerInfo>>,
    },
    WorkerCount {
        reply: oneshot::Sender<usize>,
    },
    Shutdown,
}

/// Completion notification — separate channel so the coordinator can
/// prioritize processing completions over new submits.
enum TaskComplete {
    /// The worker replied successfully; record its response time.
    Ok {
        worker_pid: ProcessId,
        elapsed_us: u64,
    },
    /// The worker timed out, died or refused the task. Remove it from the pool
    /// and pick the next-least-loaded worker for the retry (failover); with no
    /// attempts left the submitter gets `NoWorkers`.
    Failed {
        worker_pid: ProcessId,
        attempts: usize,
        reply: oneshot::Sender<Result<Lease, CoordinatorError>>,
    },
    /// The worker failed and no failover attempts remain: just retire it.
    /// The caller has already been replied to with the accurate error.
    Retire { worker_pid: ProcessId },
    /// The submitter was cancelled mid-task: free the worker's in-flight slot.
    Abandoned { worker_pid: ProcessId },
}

/// One worker's in-flight slot for one attempt. Settling reports the outcome;
/// dropping it unsettled (the submitter was cancelled, or never received it)
/// frees the slot, so `in_flight` cannot leak.
struct Lease {
    worker_pid: ProcessId,
    /// Attempts left, counting this one.
    attempts: usize,
    /// `None` once settled.
    complete_tx: Option<mpsc::UnboundedSender<TaskComplete>>,
}

impl Lease {
    fn settle(mut self, outcome: TaskComplete) {
        if let Some(tx) = self.complete_tx.take() {
            let _ = tx.send(outcome);
        }
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        if let Some(tx) = self.complete_tx.take() {
            let _ = tx.send(TaskComplete::Abandoned {
                worker_pid: self.worker_pid,
            });
        }
    }
}

// ---------------------------------------------------------------------------
// Internal state
// ---------------------------------------------------------------------------

struct CoordState {
    workers: Vec<WorkerInfo>,
    next_id: u64,
    max_workers: usize,
}

impl CoordState {
    fn register(
        &mut self,
        pid: ProcessId,
        metadata: rmpv::Value,
    ) -> Result<WorkerId, CoordinatorError> {
        if self.max_workers > 0 && self.workers.len() >= self.max_workers {
            return Err(CoordinatorError::PoolFull);
        }
        self.next_id += 1;
        let id = WorkerId(self.next_id);
        self.workers.push(WorkerInfo {
            id,
            pid,
            metadata,
            in_flight: 0,
            avg_response_us: 0,
            completed: 0,
        });
        Ok(id)
    }

    fn unregister(&mut self, id: WorkerId) -> Result<(), CoordinatorError> {
        let pos = self
            .workers
            .iter()
            .position(|w| w.id == id)
            .ok_or(CoordinatorError::WorkerNotFound(id))?;
        self.workers.swap_remove(pos);
        Ok(())
    }

    /// Pick the worker with the lowest estimated load.
    ///
    /// Load score = `(in_flight + 1) * max(avg_response_us, 1)`. The `+1`
    /// accounts for the task we're about to send, so even idle workers are
    /// scored by their historical response time. A worker averaging 200ms
    /// scores 40x higher than one averaging 5ms at the same in-flight count.
    ///
    /// Workers with no history (`completed == 0`) score lowest (1), ensuring
    /// they're explored first.
    fn pick_worker(&mut self) -> Option<ProcessId> {
        let (idx, _) = self
            .workers
            .iter()
            .enumerate()
            .min_by_key(|(_, w)| {
                // Saturate to avoid integer overflow on a pathological
                // in_flight count or a huge stored response time.
                let load = (w.in_flight + 1).saturating_mul(w.avg_response_us.max(1));
                // Tie-break: prefer workers with fewer completed tasks.
                (load, w.completed)
            })?;
        self.workers[idx].in_flight += 1;
        Some(self.workers[idx].pid)
    }

    /// Pick the least-loaded worker that is still alive in `table`, removing
    /// any dead-but-not-cleaned workers encountered along the way.
    ///
    /// A failed send alone is not a sufficient liveness signal: an exited
    /// worker whose `cleanup_process` has not run still has an unbounded
    /// mailbox that accepts sends, so the task would black-hole. Checking the
    /// table directly retires such workers before they swallow a task.
    fn pick_live_worker(&mut self, table: &ProcessTable) -> Option<ProcessId> {
        loop {
            let pid = self.pick_worker()?;
            if table.get(&pid).is_some() {
                return Some(pid);
            }
            // Dead worker: undo the speculative in_flight bump and retire it.
            self.retire(pid);
        }
    }

    /// Record task completion: decrement in-flight, update response time EMA.
    ///
    /// Uses exponential moving average with alpha = 0.3 (recent tasks weighted
    /// more heavily, but not so volatile that one outlier dominates).
    fn complete_task(&mut self, worker_pid: ProcessId, elapsed_us: u64) {
        // Never feed a bogus 0 sample (a sub-microsecond reply): clamp to at
        // least 1us so the scheduler keeps a sane, non-degenerate load estimate.
        let sample = elapsed_us.max(1);
        if let Some(w) = self.workers.iter_mut().find(|w| w.pid == worker_pid) {
            w.in_flight = w.in_flight.saturating_sub(1);
            w.completed += 1;
            if w.completed == 1 {
                // First task: seed the average
                w.avg_response_us = sample.min(MAX_AVG_RESPONSE_US);
            } else {
                // EMA: new_avg = alpha * sample + (1 - alpha) * old_avg
                // Using integer math: (3 * sample + 7 * old) / 10.
                // Compute in u128 to avoid overflow, then clamp to a ceiling
                // so a single huge sample can't poison the load score.
                let numerator =
                    3u128 * u128::from(sample) + 7u128 * u128::from(w.avg_response_us);
                let avg = u64::try_from(numerator / 10).unwrap_or(MAX_AVG_RESPONSE_US);
                w.avg_response_us = avg.min(MAX_AVG_RESPONSE_US);
            }
        }
    }

    /// Free one in-flight slot without recording a response time.
    fn release(&mut self, worker_pid: ProcessId) {
        if let Some(w) = self.workers.iter_mut().find(|w| w.pid == worker_pid) {
            w.in_flight = w.in_flight.saturating_sub(1);
        }
    }

    /// Free the worker's in-flight slot and remove it from the pool.
    fn retire(&mut self, worker_pid: ProcessId) {
        self.release(worker_pid);
        self.workers.retain(|w| w.pid != worker_pid);
    }
}

// ---------------------------------------------------------------------------
// Public handle
// ---------------------------------------------------------------------------

/// Handle to a running coordinator. Cloneable.
#[derive(Clone)]
pub struct CoordinatorHandle {
    pid: ProcessId,
    tx: mpsc::Sender<CoordMsg>,
    /// Submitters register reply PIDs and deliver tasks themselves, in
    /// parallel, instead of the coordinator loop doing it serially.
    table: Arc<ProcessTable>,
}

impl CoordinatorHandle {
    /// The coordinator's process ID.
    #[must_use]
    pub const fn pid(&self) -> ProcessId {
        self.pid
    }

    /// Register a worker process with the coordinator.
    ///
    /// The worker must be a live process that handles task messages in its mailbox.
    /// Task messages are `rmpv::Value::Map` with keys: `"task"`, `"reply_to_node"`,
    /// `"reply_to_local"`. The worker should send the result back to the reply PID.
    ///
    /// # Errors
    ///
    /// Returns `CoordinatorError::PoolFull` if `max_workers` is reached, or
    /// `CoordinatorError::Shutdown` if the coordinator has stopped.
    pub async fn register_worker(
        &self,
        pid: ProcessId,
        metadata: rmpv::Value,
    ) -> Result<WorkerId, CoordinatorError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(CoordMsg::Register {
                pid,
                metadata,
                reply: reply_tx,
            })
            .await
            .map_err(|_| CoordinatorError::Shutdown)?;
        reply_rx.await.map_err(|_| CoordinatorError::Shutdown)?
    }

    /// Unregister a worker by its `WorkerId`.
    ///
    /// # Errors
    ///
    /// Returns `CoordinatorError::WorkerNotFound` or `CoordinatorError::Shutdown`.
    pub async fn unregister_worker(&self, id: WorkerId) -> Result<(), CoordinatorError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(CoordMsg::Unregister {
                id,
                reply: reply_tx,
            })
            .await
            .map_err(|_| CoordinatorError::Shutdown)?;
        reply_rx.await.map_err(|_| CoordinatorError::Shutdown)?
    }

    /// Submit a task to be executed by a worker.
    ///
    /// The coordinator picks the worker with the fewest in-flight tasks
    /// (least-loaded scheduling), sends the task, and waits for the result.
    /// If the selected worker is dead, it is removed and the next-least-loaded
    /// worker is tried.
    ///
    /// # Errors
    ///
    /// Returns `CoordinatorError::NoWorkers` if no workers are registered,
    /// `CoordinatorError::Timeout` if the worker doesn't respond in time,
    /// or `CoordinatorError::Shutdown` if the coordinator has stopped.
    pub async fn submit(
        &self,
        mut task: rmpv::Value,
        timeout: Duration,
    ) -> Result<rmpv::Value, CoordinatorError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(CoordMsg::Submit { reply: reply_tx })
            .await
            .map_err(|_| CoordinatorError::Shutdown)?;
        let mut lease = reply_rx.await.map_err(|_| CoordinatorError::Shutdown)??;
        loop {
            let worker_pid = lease.worker_pid;
            let attempts = lease.attempts;
            // Only a retry needs the task again: the last attempt moves it.
            let payload = if attempts > 1 {
                task.clone()
            } else {
                std::mem::replace(&mut task, rmpv::Value::Nil)
            };
            let retry_attempts = match attempt(&self.table, worker_pid, payload, timeout).await {
                Attempt::Replied {
                    payload,
                    elapsed_us,
                } => {
                    lease.settle(TaskComplete::Ok {
                        worker_pid,
                        elapsed_us,
                    });
                    return Ok(payload);
                }
                Attempt::Failed(err) if attempts == 1 => {
                    // No more workers to try: report the accurate failure to
                    // the caller, and retire the bad worker.
                    lease.settle(TaskComplete::Retire { worker_pid });
                    return Err(err);
                }
                // A refused task never left, so it fails over at once; with no
                // attempts left the coordinator answers `NoWorkers`.
                Attempt::Unreachable | Attempt::Failed(_) => attempts - 1,
            };
            // Hand the worker back for retirement and fail over onto the
            // next-least-loaded one.
            let (reply_tx, reply_rx) = oneshot::channel();
            lease.settle(TaskComplete::Failed {
                worker_pid,
                attempts: retry_attempts,
                reply: reply_tx,
            });
            lease = reply_rx.await.map_err(|_| CoordinatorError::Shutdown)??;
        }
    }

    /// Submit multiple tasks concurrently, collecting results in order.
    ///
    /// # Errors
    ///
    /// Individual task errors are returned per-element.
    pub async fn submit_many(
        &self,
        tasks: Vec<rmpv::Value>,
        timeout: Duration,
    ) -> Vec<Result<rmpv::Value, CoordinatorError>> {
        // Bound fan-out: a fixed pool of submitters pulls tasks in order and
        // records each result at its input's index, so at most
        // SUBMIT_MANY_MAX_CONCURRENCY submits are in flight at once without
        // spawning a task per input.
        let total = tasks.len();
        let queue = Arc::new(Mutex::new(tasks.into_iter().enumerate()));
        let pool: Vec<_> = (0..SUBMIT_MANY_MAX_CONCURRENCY.min(total))
            .map(|_| {
                let coord = self.clone();
                let queue = Arc::clone(&queue);
                tokio::spawn(async move {
                    let mut done = Vec::new();
                    loop {
                        let next = queue.lock().unwrap_or_else(PoisonError::into_inner).next();
                        let Some((index, task)) = next else { break };
                        done.push((index, coord.submit(task, timeout).await));
                    }
                    done
                })
            })
            .collect();
        let mut results = Vec::new();
        results.resize_with(total, || None);
        for submitter in pool {
            // A panicked submitter's results stay `None` → `Shutdown`.
            if let Ok(done) = submitter.await {
                for (index, result) in done {
                    results[index] = Some(result);
                }
            }
        }
        results
            .into_iter()
            .map(|result| result.unwrap_or(Err(CoordinatorError::Shutdown)))
            .collect()
    }

    /// Return the number of registered workers.
    ///
    /// # Errors
    ///
    /// Returns `CoordinatorError::Shutdown` if the coordinator has stopped.
    pub async fn worker_count(&self) -> Result<usize, CoordinatorError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(CoordMsg::WorkerCount { reply: reply_tx })
            .await
            .map_err(|_| CoordinatorError::Shutdown)?;
        reply_rx.await.map_err(|_| CoordinatorError::Shutdown)
    }

    /// List all registered workers with their in-flight task counts.
    ///
    /// # Errors
    ///
    /// Returns `CoordinatorError::Shutdown` if the coordinator has stopped.
    pub async fn list_workers(&self) -> Result<Vec<WorkerInfo>, CoordinatorError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(CoordMsg::ListWorkers { reply: reply_tx })
            .await
            .map_err(|_| CoordinatorError::Shutdown)?;
        reply_rx.await.map_err(|_| CoordinatorError::Shutdown)
    }

    /// Shut down the coordinator.
    pub fn shutdown(&self) {
        let _ = self.tx.try_send(CoordMsg::Shutdown);
    }
}

// ---------------------------------------------------------------------------
// One delivery attempt (runs in the submitter's task)
// ---------------------------------------------------------------------------

enum Attempt {
    Replied {
        payload: rmpv::Value,
        elapsed_us: u64,
    },
    /// The worker's mailbox refused the task, so it never left.
    Unreachable,
    /// The worker took the task but timed out or died.
    Failed(CoordinatorError),
}

/// Deliver `task` to `worker_pid` and wait up to `timeout` for its reply.
async fn attempt(
    table: &ProcessTable,
    worker_pid: ProcessId,
    task: rmpv::Value,
    timeout: Duration,
) -> Attempt {
    let mut reply_to = ReplyPid::open(table);
    let msg = rmpv::Value::Map(vec![
        (rmpv::Value::from("task"), task),
        (
            rmpv::Value::from("reply_to_node"),
            rmpv::Value::from(reply_to.pid.node_id()),
        ),
        (
            rmpv::Value::from("reply_to_local"),
            rmpv::Value::from(reply_to.pid.local_id()),
        ),
    ]);
    if table
        .send(worker_pid, Message::new_internal(ProcessId::new(0, 0), msg))
        .is_err()
    {
        return Attempt::Unreachable;
    }
    let sent = Instant::now();
    match tokio::time::timeout(timeout, reply_to.rx.recv()).await {
        Ok(Some(reply)) => Attempt::Replied {
            payload: reply.into_payload(),
            elapsed_us: u64::try_from(sent.elapsed().as_micros()).unwrap_or(u64::MAX),
        },
        Ok(None) => Attempt::Failed(CoordinatorError::WorkerDied),
        Err(_) => Attempt::Failed(CoordinatorError::Timeout),
    }
}

/// The reply address of one attempt. Workers reply to a PID, so every attempt
/// registers a fresh one (a table entry and a mailbox, no task): a late reply
/// from a failed worker can never be taken for the retry's result.
struct ReplyPid<'a> {
    table: &'a ProcessTable,
    pid: ProcessId,
    rx: MailboxRx,
}

impl<'a> ReplyPid<'a> {
    fn open(table: &'a ProcessTable) -> Self {
        let pid = table.allocate_pid();
        let (tx, rx) = Mailbox::unbounded();
        table.insert(pid, ProcessHandle::new(tx));
        Self { table, pid, rx }
    }
}

impl Drop for ReplyPid<'_> {
    fn drop(&mut self) {
        // Through `cleanup_process`, so the PID fires DOWNs / unregisters like
        // any other process death.
        self.table.cleanup_process(self.pid);
    }
}

// ---------------------------------------------------------------------------
// Start function
// ---------------------------------------------------------------------------

/// Start a coordinator process.
///
/// The coordinator manages a pool of registered worker processes and distributes
/// submitted tasks using **least-loaded scheduling** — each task goes to the
/// worker with the fewest in-flight tasks, naturally balancing load across
/// workers with different speeds or task durations.
///
/// Workers are NOT automatically discovered — they must be explicitly registered
/// via [`CoordinatorHandle::register_worker`]. Rebar's SWIM gossip protocol can
/// help automate discovery in future.
pub async fn start_coordinator(
    runtime: Arc<Runtime>,
    spec: CoordinatorSpec,
) -> CoordinatorHandle {
    let (tx, mut rx) = mpsc::channel::<CoordMsg>(256);
    let (complete_tx, mut complete_rx) = mpsc::unbounded_channel::<TaskComplete>();

    let table = Arc::clone(runtime.table());
    let loop_table = Arc::clone(&table);

    let pid = runtime
        .spawn(move |_ctx| async move {
            let table = loop_table;
            let mut state = CoordState {
                workers: Vec::new(),
                next_id: 0,
                max_workers: spec.max_workers,
            };

            loop {
                tokio::select! {
                    biased;

                    // Prioritize completions over commands, so the scheduler
                    // has up-to-date in_flight counts and response times
                    // before dispatching the next task.
                    Some(tc) = complete_rx.recv() => {
                        handle_complete(&mut state, &table, &complete_tx, tc);
                    }

                    msg = rx.recv() => {
                        // `None`: every handle is gone, so no one can submit.
                        let Some(msg) = msg else { break };
                        match msg {
                            CoordMsg::Register { pid, metadata, reply } => {
                                let _ = reply.send(state.register(pid, metadata));
                            }
                            CoordMsg::Unregister { id, reply } => {
                                let _ = reply.send(state.unregister(id));
                            }
                            CoordMsg::WorkerCount { reply } => {
                                let _ = reply.send(state.workers.len());
                            }
                            CoordMsg::ListWorkers { reply } => {
                                let _ = reply.send(state.workers.clone());
                            }
                            CoordMsg::Submit { reply } => {
                                let attempts = state.workers.len();
                                // If the submitter is gone, the unsent lease
                                // drops here and frees its slot.
                                let _ = reply.send(dispatch(
                                    &mut state,
                                    &table,
                                    &complete_tx,
                                    attempts,
                                ));
                            }
                            CoordMsg::Shutdown => break,
                        }
                    }
                }
            }
        })
        .await;

    CoordinatorHandle { pid, tx, table }
}

/// Process a completion notification from a submitter.
///
/// On success, records the worker's response time. On failure (timeout,
/// death or a refused send), retires the worker and fails over to the
/// next-least-loaded worker while attempts remain — so a dead-but-not-cleaned
/// worker no longer black-holes a task and hangs the caller.
fn handle_complete(
    state: &mut CoordState,
    table: &ProcessTable,
    complete_tx: &mpsc::UnboundedSender<TaskComplete>,
    tc: TaskComplete,
) {
    match tc {
        TaskComplete::Ok {
            worker_pid,
            elapsed_us,
        } => state.complete_task(worker_pid, elapsed_us),
        TaskComplete::Failed {
            worker_pid,
            attempts,
            reply,
        } => {
            state.retire(worker_pid);
            let _ = reply.send(dispatch(state, table, complete_tx, attempts));
        }
        TaskComplete::Retire { worker_pid } => state.retire(worker_pid),
        TaskComplete::Abandoned { worker_pid } => state.release(worker_pid),
    }
}

/// Lease the least-loaded live worker for an attempt; `attempts` counts it.
fn dispatch(
    state: &mut CoordState,
    table: &ProcessTable,
    complete_tx: &mpsc::UnboundedSender<TaskComplete>,
    attempts: usize,
) -> Result<Lease, CoordinatorError> {
    if attempts == 0 {
        return Err(CoordinatorError::NoWorkers);
    }
    // Pick a worker that is actually alive, retiring any dead-but-not-cleaned
    // ones along the way.
    let worker_pid = state
        .pick_live_worker(table)
        .ok_or(CoordinatorError::NoWorkers)?;
    Ok(Lease {
        worker_pid,
        attempts,
        complete_tx: Some(complete_tx.clone()),
    })
}
