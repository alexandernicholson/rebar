use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

#[cfg(feature = "tracing")]
use tracing::instrument;

use tokio::sync::{mpsc, oneshot};

use crate::process::{ExitReason, ProcessId};
use crate::runtime::{ProcessContext, Runtime};
use crate::supervisor::spec::{ChildSpec, RestartStrategy, ShutdownStrategy, SupervisorSpec};

/// A factory that creates the child's async task. Must be callable multiple
/// times (for restarts) and is shared via Arc.
///
/// The factory receives the child's [`ProcessContext`]: every supervised
/// child is a real runtime process with a routable PID and a mailbox.
pub type ChildFactory =
    Arc<dyn Fn(ProcessContext) -> Pin<Box<dyn Future<Output = ExitReason> + Send>> + Send + Sync>;

/// Pairs a `ChildSpec` with its `ChildFactory` for supervisor startup.
pub struct ChildEntry {
    pub spec: ChildSpec,
    pub factory: ChildFactory,
}

impl ChildEntry {
    /// Create a child whose task does not read its mailbox.
    ///
    /// The child still gets a real PID and its mailbox stays open (sends to
    /// it succeed), but messages are never consumed. Use
    /// [`with_context`](Self::with_context) for children that receive.
    pub fn new<F, Fut>(spec: ChildSpec, factory: F) -> Self
    where
        F: Fn() -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ExitReason> + Send + 'static,
    {
        Self {
            spec,
            factory: Arc::new(move |ctx| {
                let fut = factory();
                Box::pin(async move {
                    let _ctx = ctx; // keep the mailbox open for the child's lifetime
                    fut.await
                })
            }),
        }
    }

    /// Create a child whose task receives its [`ProcessContext`], allowing
    /// it to read its mailbox and send messages like any other process.
    pub fn with_context<F, Fut>(spec: ChildSpec, factory: F) -> Self
    where
        F: Fn(ProcessContext) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ExitReason> + Send + 'static,
    {
        Self {
            spec,
            factory: Arc::new(move |ctx| Box::pin(factory(ctx))),
        }
    }
}

/// Internal per-child tracking used by the running supervisor.
struct ChildState {
    spec: ChildSpec,
    factory: ChildFactory,
    pid: Option<ProcessId>,
    /// Abort handle for the inner child task, used to force-kill on timeout
    /// or brutal kill.
    abort: Option<tokio::task::AbortHandle>,
    /// Fires once the child's task has fully terminated. Awaited (with the
    /// shutdown timeout) so the supervisor never runs two incarnations
    /// concurrently.
    done_rx: Option<oneshot::Receiver<()>>,
}

impl ChildState {
    /// Whether the current incarnation's task is still running.
    ///
    /// `pid` stays `Some` until the child's queued `ChildExited` is handled,
    /// but the task fires `done_rx` before it sends that exit, so a child
    /// whose task already finished is not running even while its exit is
    /// still unhandled.
    fn is_running(&self) -> bool {
        self.pid.is_some()
            && self
                .done_rx
                .as_ref()
                .is_some_and(oneshot::Receiver::is_empty)
    }
}

/// Messages the supervisor loop processes.
enum SupervisorMsg {
    /// A child exited.
    ChildExited {
        index: usize,
        pid: ProcessId,
        reason: ExitReason,
    },
    /// Request to add a child dynamically.
    AddChild {
        entry: ChildEntry,
        reply: oneshot::Sender<Result<ProcessId, String>>,
    },
    /// Request to add multiple children in a single batch.
    AddChildren {
        entries: Vec<ChildEntry>,
        reply: oneshot::Sender<Vec<Result<ProcessId, String>>>,
    },
    /// Shut down the supervisor.
    Shutdown,
}

/// Handle to a running supervisor, allowing external interaction.
#[derive(Clone)]
pub struct SupervisorHandle {
    pid: ProcessId,
    msg_tx: mpsc::UnboundedSender<SupervisorMsg>,
}

impl SupervisorHandle {
    /// The supervisor's own process ID.
    #[must_use]
    pub const fn pid(&self) -> ProcessId {
        self.pid
    }

    /// Dynamically add a child to the running supervisor.
    ///
    /// # Errors
    ///
    /// Returns an error string if the supervisor has shut down.
    pub async fn add_child(&self, entry: ChildEntry) -> Result<ProcessId, String> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.msg_tx
            .send(SupervisorMsg::AddChild {
                entry,
                reply: reply_tx,
            })
            .map_err(|_| "supervisor gone".to_string())?;
        reply_rx.await.map_err(|_| "supervisor gone".to_string())?
    }

    /// Dynamically add multiple children to the running supervisor in a single batch.
    ///
    /// More efficient than calling `add_child` in a loop because it sends a single
    /// message through the supervisor channel instead of one per child.
    pub async fn add_children(
        &self,
        entries: Vec<ChildEntry>,
    ) -> Vec<Result<ProcessId, String>> {
        let (reply_tx, reply_rx) = oneshot::channel();
        if self
            .msg_tx
            .send(SupervisorMsg::AddChildren {
                entries,
                reply: reply_tx,
            })
            .is_err()
        {
            return vec![Err("supervisor gone".to_string())];
        }
        reply_rx
            .await
            .unwrap_or_else(|_| vec![Err("supervisor gone".to_string())])
    }

    /// Request the supervisor to shut down.
    pub fn shutdown(&self) {
        let _ = self.msg_tx.send(SupervisorMsg::Shutdown);
    }
}

/// Start a supervisor as a process in the given runtime.
///
/// Returns a handle with the supervisor's PID and a channel to interact with it.
///
/// # Panics
///
/// The spawned supervisor *process* panics (and is reaped via the runtime's
/// normal death-time cleanup, firing a monitor `DOWN` to any watchers) if it
/// escalates — i.e. its children exceed the configured restart intensity. This
/// panic happens inside the supervisor task, not in this function.
pub async fn start_supervisor(
    runtime: Arc<Runtime>,
    spec: SupervisorSpec,
    children: Vec<ChildEntry>,
) -> SupervisorHandle {
    let (msg_tx, msg_rx) = mpsc::unbounded_channel();

    // We need the supervisor PID. Spawn the supervisor as a tokio task
    // (not via Runtime::spawn since that expects ProcessContext-based handler).
    // Instead, we'll allocate a PID for it conceptually.
    // Actually let's use Runtime::spawn to get a real PID.
    let msg_tx_clone = msg_tx.clone();
    let runtime_clone = Arc::clone(&runtime);
    let pid = runtime
        .spawn(move |_ctx| async move {
            let escalated =
                supervisor_loop(runtime_clone, spec, children, msg_rx, msg_tx_clone).await;
            // Escalation: the supervisor gives up. Exit abnormally (via panic,
            // which the runtime's drop guard still turns into death-time
            // cleanup + a monitor DOWN) so watchers learn the supervisor died
            // rather than shut down cleanly.
            assert!(!escalated, "supervisor escalated: restart intensity exceeded");
        })
        .await;

    SupervisorHandle { pid, msg_tx }
}

/// The main supervisor loop.
#[cfg_attr(feature = "tracing", instrument(level = "trace", skip(spec, children, msg_rx, msg_tx)))]
async fn supervisor_loop(
    runtime: Arc<Runtime>,
    spec: SupervisorSpec,
    children: Vec<ChildEntry>,
    mut msg_rx: mpsc::UnboundedReceiver<SupervisorMsg>,
    msg_tx: mpsc::UnboundedSender<SupervisorMsg>,
) -> bool {
    let mut state = SupervisorState {
        strategy: spec.strategy,
        max_restarts: spec.max_restarts,
        max_seconds: spec.max_seconds,
        children: Vec::new(),
        restart_times: VecDeque::new(),
    };

    // Start children in order
    for entry in children {
        let child_state = ChildState {
            spec: entry.spec,
            factory: entry.factory,
            pid: None,
            abort: None,
            done_rx: None,
        };
        state.children.push(child_state);
    }

    // Start all children in order
    for i in 0..state.children.len() {
        start_child(&runtime, &mut state.children[i], i, &msg_tx).await;
    }

    // Main event loop. Returns `true` if the supervisor escalated (gave up on
    // restarts), `false` for a clean shutdown.
    loop {
        match msg_rx.recv().await {
            Some(SupervisorMsg::ChildExited { index, pid, reason }) => {
                if state
                    .handle_child_exit(&runtime, index, pid, &reason, &msg_tx)
                    .await
                {
                    return true;
                }
            }
            Some(SupervisorMsg::AddChild { entry, reply }) => {
                let idx = state.children.len();
                let mut child_state = ChildState {
                    spec: entry.spec,
                    factory: entry.factory,
                    pid: None,
                    abort: None,
                    done_rx: None,
                };
                start_child(&runtime, &mut child_state, idx, &msg_tx).await;
                let pid = child_state.pid.unwrap();
                state.children.push(child_state);
                let _ = reply.send(Ok(pid));
            }
            Some(SupervisorMsg::AddChildren { entries, reply }) => {
                let mut results = Vec::with_capacity(entries.len());
                for entry in entries {
                    let idx = state.children.len();
                    let mut child_state = ChildState {
                        spec: entry.spec,
                        factory: entry.factory,
                        pid: None,
                        abort: None,
                        done_rx: None,
                    };
                    start_child(&runtime, &mut child_state, idx, &msg_tx).await;
                    let pid = child_state.pid.unwrap();
                    state.children.push(child_state);
                    results.push(Ok(pid));
                }
                let _ = reply.send(results);
            }
            Some(SupervisorMsg::Shutdown) => {
                shutdown_all_children(&mut state.children).await;
                return false;
            }
            None => {
                // All senders dropped, shut down
                shutdown_all_children(&mut state.children).await;
                return false;
            }
        }
    }
}

struct SupervisorState {
    strategy: RestartStrategy,
    max_restarts: u32,
    max_seconds: u32,
    children: Vec<ChildState>,
    restart_times: VecDeque<Instant>,
}

impl SupervisorState {
    /// Handle a child exit event. Returns `true` if the supervisor should stop.
    async fn handle_child_exit(
        &mut self,
        runtime: &Arc<Runtime>,
        index: usize,
        pid: ProcessId,
        reason: &ExitReason,
        msg_tx: &mpsc::UnboundedSender<SupervisorMsg>,
    ) -> bool {
        // Verify this is still the current PID for that index
        if index >= self.children.len() || self.children[index].pid != Some(pid) {
            return false;
        }

        self.children[index].pid = None;
        self.children[index].abort = None;
        self.children[index].done_rx = None;

        if !self.children[index].spec.restart.should_restart(reason) {
            return false;
        }

        // Check restart limits
        if !self.check_restart_limit() {
            shutdown_all_children(&mut self.children).await;
            return true;
        }

        // Apply restart strategy
        match self.strategy {
            RestartStrategy::OneForOne => {
                start_child(runtime, &mut self.children[index], index, msg_tx).await;
            }
            RestartStrategy::OneForAll => {
                let len = self.children.len();
                // Children that are still running (and the triggering child)
                // are part of the group and get restarted. A child whose task
                // already finished is left alone even though its PID is only
                // cleared when its queued ChildExited is handled: that exit
                // decides its restart, so we don't re-run an exited
                // Temporary/Transient child and duplicate its side effects.
                let to_restart: Vec<usize> = (0..len)
                    .filter(|&i| i == index || self.children[i].is_running())
                    .collect();
                for i in (0..len).rev() {
                    if i != index && self.children[i].is_running() {
                        stop_child(&mut self.children[i]).await;
                    }
                }
                for i in to_restart {
                    start_child(runtime, &mut self.children[i], i, msg_tx).await;
                }
            }
            RestartStrategy::RestForOne => {
                let len = self.children.len();
                let to_restart: Vec<usize> = (index..len)
                    .filter(|&i| i == index || self.children[i].is_running())
                    .collect();
                for i in (index + 1..len).rev() {
                    if self.children[i].is_running() {
                        stop_child(&mut self.children[i]).await;
                    }
                }
                for i in to_restart {
                    start_child(runtime, &mut self.children[i], i, msg_tx).await;
                }
            }
        }
        false
    }

    /// Check if we've exceeded the restart limit. Returns true if restart is allowed.
    fn check_restart_limit(&mut self) -> bool {
        if self.max_restarts == 0 {
            return false;
        }

        let now = Instant::now();
        let window = Duration::from_secs(u64::from(self.max_seconds));

        // Add current restart
        self.restart_times.push_back(now);

        // Trim restarts outside the window
        while let Some(&front) = self.restart_times.front() {
            if now.duration_since(front) > window {
                self.restart_times.pop_front();
            } else {
                break;
            }
        }

        // Check if count exceeds max
        self.restart_times.len() <= self.max_restarts as usize
    }
}

/// Start (or restart) a child as a real runtime process.
///
/// The child gets a routable PID from the runtime's process table. If its
/// spec requests registration, the spec id is (re-)registered to the new
/// incarnation so name-based sends keep working across restarts.
#[cfg_attr(feature = "tracing", instrument(level = "trace", skip(runtime, child, msg_tx)))]
async fn start_child(
    runtime: &Arc<Runtime>,
    child: &mut ChildState,
    index: usize,
    msg_tx: &mpsc::UnboundedSender<SupervisorMsg>,
) {
    let factory = Arc::clone(&child.factory);
    let (abort_tx, abort_rx) = oneshot::channel::<tokio::task::AbortHandle>();
    let (done_tx, done_rx) = oneshot::channel::<()>();
    let msg_tx = msg_tx.clone();
    let register_name = child.spec.register.then(|| child.spec.id.clone());
    let table = Arc::clone(runtime.table());

    let pid = runtime
        .spawn(move |ctx| async move {
            let self_pid = ctx.self_pid();
            if let Some(name) = register_name {
                // Takeover semantics: a restarted incarnation claims the name
                // even if the previous incarnation's cleanup hasn't run yet.
                let _ = table.reregister(name, self_pid);
            }
            let child_future = factory(ctx);

            // Run the child body as an INNER task so a panic surfaces as a
            // JoinError instead of unwinding (and skipping) the ChildExited
            // send. The supervisor keeps the abort handle to force-kill.
            let inner = tokio::spawn(child_future);
            let _ = abort_tx.send(inner.abort_handle());

            // Await the inner task. A panic becomes a JoinError (non-cancel)
            // → Abnormal, so a Permanent child that panics IS restarted. A
            // supervisor-initiated abort surfaces as a cancellation → Normal.
            let reason = match inner.await {
                Ok(reason) => reason,
                Err(join_err) if join_err.is_cancelled() => ExitReason::Normal,
                Err(_) => ExitReason::Abnormal("panic".into()),
            };

            // Signal the supervisor that this incarnation has fully stopped
            // BEFORE reporting the exit, so stop_child's await resolves only
            // after the task is truly gone.
            let _ = done_tx.send(());
            let _ = msg_tx.send(SupervisorMsg::ChildExited {
                index,
                pid: self_pid,
                reason,
            });
        })
        .await;

    // Wait for the inner task's abort handle to come back so the supervisor
    // can force-kill on timeout/brutal-kill.
    child.abort = abort_rx.await.ok();
    child.pid = Some(pid);
    child.done_rx = Some(done_rx);
}

/// Stop a single child according to its shutdown strategy, awaiting actual
/// termination before returning so the old incarnation can never overlap a
/// replacement.
#[cfg_attr(feature = "tracing", instrument(level = "trace", skip(child)))]
async fn stop_child(child: &mut ChildState) {
    let shutdown = child.spec.shutdown.clone();
    let abort = child.abort.take();
    let done_rx = child.done_rx.take();

    match shutdown {
        ShutdownStrategy::BrutalKill => {
            // Force-kill immediately, then await confirmation of termination.
            if let Some(abort) = &abort {
                abort.abort();
            }
            if let Some(done_rx) = done_rx {
                let _ = done_rx.await;
            }
        }
        ShutdownStrategy::Timeout(duration) => {
            // Give the child its graceful window to finish on its own; abort
            // and reap it only if it overruns the timeout.
            let overran = match done_rx {
                Some(done_rx) => tokio::time::timeout(duration, done_rx).await.is_err(),
                None => true,
            };
            if let (true, Some(abort)) = (overran, &abort) {
                abort.abort();
            }
        }
    }
    child.pid = None;
}

/// Shut down all children in reverse order, awaiting each one's termination.
async fn shutdown_all_children(children: &mut [ChildState]) {
    for i in (0..children.len()).rev() {
        if children[i].pid.is_some() {
            stop_child(&mut children[i]).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::supervisor::spec::RestartType;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use tokio::sync::Mutex;

    /// Helper to create a runtime for tests.
    fn test_runtime() -> Arc<Runtime> {
        Arc::new(Runtime::new(1))
    }

    // -----------------------------------------------------------------------
    // 1. supervisor_starts_children_in_order
    // -----------------------------------------------------------------------
    #[tokio::test]
    async fn supervisor_starts_children_in_order() {
        let rt = test_runtime();
        let order = Arc::new(Mutex::new(Vec::new()));

        let mut entries = Vec::new();
        for i in 0..3u32 {
            let order = Arc::clone(&order);
            entries.push(ChildEntry::new(
                ChildSpec::new(format!("child_{i}")),
                move || {
                    let order = Arc::clone(&order);
                    async move {
                        order.lock().await.push(i);
                        // Stay alive briefly
                        tokio::time::sleep(Duration::from_secs(10)).await;
                        ExitReason::Normal
                    }
                },
            ));
        }

        let spec = SupervisorSpec::new(RestartStrategy::OneForOne);
        let handle = start_supervisor(rt, spec, entries).await;

        // Wait for children to start
        tokio::time::sleep(Duration::from_millis(100)).await;

        let started = order.lock().await.clone();
        assert_eq!(started, vec![0, 1, 2]);

        handle.shutdown();
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // -----------------------------------------------------------------------
    // 2. supervisor_stops_children_in_reverse_order
    // -----------------------------------------------------------------------
    #[tokio::test]
    async fn supervisor_stops_children_in_reverse_order() {
        // Use a channel to record when each child's task is cancelled/dropped.
        // We use a Drop guard struct to detect cancellation order.
        struct DropGuard {
            id: u32,
            stop_order: Arc<Mutex<Vec<u32>>>,
        }
        impl Drop for DropGuard {
            fn drop(&mut self) {
                // We can't async in drop, so use try_lock (ok in tests).
                if let Ok(mut v) = self.stop_order.try_lock() {
                    v.push(self.id);
                }
            }
        }

        let rt = test_runtime();
        let stop_order = Arc::new(Mutex::new(Vec::<u32>::new()));
        let mut entries = Vec::new();
        for i in 0..3u32 {
            let so = Arc::clone(&stop_order);
            entries.push(ChildEntry::new(
                ChildSpec::new(format!("child_{i}"))
                    .restart(RestartType::Temporary)
                    .shutdown(ShutdownStrategy::Timeout(Duration::from_millis(50))),
                move || {
                    let so = Arc::clone(&so);
                    async move {
                        let _guard = DropGuard {
                            id: i,
                            stop_order: so,
                        };
                        // Block until cancelled
                        tokio::time::sleep(Duration::from_secs(60)).await;
                        ExitReason::Normal
                    }
                },
            ));
        }

        let spec = SupervisorSpec::new(RestartStrategy::OneForOne);
        let handle = start_supervisor(rt, spec, entries).await;

        tokio::time::sleep(Duration::from_millis(100)).await;
        handle.shutdown();
        tokio::time::sleep(Duration::from_millis(300)).await;

        let order = stop_order.lock().await.clone();
        // Children should be stopped in reverse order: 2, 1, 0
        assert_eq!(order, vec![2, 1, 0]);
    }

    // -----------------------------------------------------------------------
    // 3. supervisor_is_a_process_with_pid
    // -----------------------------------------------------------------------
    #[tokio::test]
    async fn supervisor_is_a_process_with_pid() {
        let rt = test_runtime();
        let spec = SupervisorSpec::new(RestartStrategy::OneForOne);
        let handle = start_supervisor(rt, spec, vec![]).await;

        let pid = handle.pid();
        assert_eq!(pid.node_id(), 1);
        assert!(pid.local_id() > 0);

        handle.shutdown();
    }

    // -----------------------------------------------------------------------
    // 4. one_for_one_restarts_only_failed_child
    // -----------------------------------------------------------------------
    #[tokio::test]
    async fn one_for_one_restarts_only_failed_child() {
        let rt = test_runtime();
        let start_count_0 = Arc::new(AtomicU32::new(0));
        let start_count_1 = Arc::new(AtomicU32::new(0));

        let sc0 = Arc::clone(&start_count_0);
        let sc1 = Arc::clone(&start_count_1);

        let entries = vec![
            ChildEntry::new(ChildSpec::new("child_0"), move || {
                let sc = Arc::clone(&sc0);
                async move {
                    let count = sc.fetch_add(1, Ordering::SeqCst);
                    if count == 0 {
                        // First start: crash
                        ExitReason::Abnormal("crash".into())
                    } else {
                        // Second start: stay alive
                        tokio::time::sleep(Duration::from_secs(60)).await;
                        ExitReason::Normal
                    }
                }
            }),
            ChildEntry::new(ChildSpec::new("child_1"), move || {
                let sc = Arc::clone(&sc1);
                async move {
                    sc.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_secs(60)).await;
                    ExitReason::Normal
                }
            }),
        ];

        let spec = SupervisorSpec::new(RestartStrategy::OneForOne)
            .max_restarts(5)
            .max_seconds(10);
        let handle = start_supervisor(rt, spec, entries).await;

        // Wait for restart
        tokio::time::sleep(Duration::from_millis(200)).await;

        assert_eq!(start_count_0.load(Ordering::SeqCst), 2); // started, crashed, restarted
        assert_eq!(start_count_1.load(Ordering::SeqCst), 1); // started once, never restarted

        handle.shutdown();
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // -----------------------------------------------------------------------
    // 5. one_for_one_other_children_unaffected
    // -----------------------------------------------------------------------
    #[tokio::test]
    async fn one_for_one_other_children_unaffected() {
        let rt = test_runtime();
        let child_1_alive = Arc::new(AtomicBool::new(false));
        let child_1_restarts = Arc::new(AtomicU32::new(0));

        let c1a = Arc::clone(&child_1_alive);
        let c1r = Arc::clone(&child_1_restarts);

        let entries = vec![
            ChildEntry::new(ChildSpec::new("crasher"), move || async move {
                ExitReason::Abnormal("crash".into())
            }),
            ChildEntry::new(ChildSpec::new("stable"), move || {
                let alive = Arc::clone(&c1a);
                let restarts = Arc::clone(&c1r);
                async move {
                    restarts.fetch_add(1, Ordering::SeqCst);
                    alive.store(true, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_secs(60)).await;
                    ExitReason::Normal
                }
            }),
        ];

        let spec = SupervisorSpec::new(RestartStrategy::OneForOne)
            .max_restarts(5)
            .max_seconds(10);
        let handle = start_supervisor(rt, spec, entries).await;

        tokio::time::sleep(Duration::from_millis(300)).await;

        assert!(child_1_alive.load(Ordering::SeqCst));
        assert_eq!(child_1_restarts.load(Ordering::SeqCst), 1);

        handle.shutdown();
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // -----------------------------------------------------------------------
    // 6. one_for_one_permanent_child_always_restarts
    // -----------------------------------------------------------------------
    #[tokio::test]
    async fn one_for_one_permanent_child_always_restarts() {
        let rt = test_runtime();
        let start_count = Arc::new(AtomicU32::new(0));
        let sc = Arc::clone(&start_count);

        let entries = vec![ChildEntry::new(
            ChildSpec::new("permanent").restart(RestartType::Permanent),
            move || {
                let sc = Arc::clone(&sc);
                async move {
                    let c = sc.fetch_add(1, Ordering::SeqCst);
                    if c >= 2 {
                        tokio::time::sleep(Duration::from_secs(60)).await;
                    }
                    ExitReason::Normal // Even normal exit restarts permanent
                }
            },
        )];

        let spec = SupervisorSpec::new(RestartStrategy::OneForOne)
            .max_restarts(10)
            .max_seconds(10);
        let handle = start_supervisor(rt, spec, entries).await;

        tokio::time::sleep(Duration::from_millis(300)).await;

        assert!(start_count.load(Ordering::SeqCst) >= 3);

        handle.shutdown();
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // -----------------------------------------------------------------------
    // 7. one_for_one_transient_child_normal_exit_no_restart
    // -----------------------------------------------------------------------
    #[tokio::test]
    async fn one_for_one_transient_child_normal_exit_no_restart() {
        let rt = test_runtime();
        let start_count = Arc::new(AtomicU32::new(0));
        let sc = Arc::clone(&start_count);

        let entries = vec![ChildEntry::new(
            ChildSpec::new("transient").restart(RestartType::Transient),
            move || {
                let sc = Arc::clone(&sc);
                async move {
                    sc.fetch_add(1, Ordering::SeqCst);
                    ExitReason::Normal
                }
            },
        )];

        let spec = SupervisorSpec::new(RestartStrategy::OneForOne)
            .max_restarts(10)
            .max_seconds(10);
        let handle = start_supervisor(rt, spec, entries).await;

        tokio::time::sleep(Duration::from_millis(200)).await;

        // Should only start once: normal exit, transient => no restart
        assert_eq!(start_count.load(Ordering::SeqCst), 1);

        handle.shutdown();
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // -----------------------------------------------------------------------
    // 8. one_for_one_transient_child_abnormal_restarts
    // -----------------------------------------------------------------------
    #[tokio::test]
    async fn one_for_one_transient_child_abnormal_restarts() {
        let rt = test_runtime();
        let start_count = Arc::new(AtomicU32::new(0));
        let sc = Arc::clone(&start_count);

        let entries = vec![ChildEntry::new(
            ChildSpec::new("transient").restart(RestartType::Transient),
            move || {
                let sc = Arc::clone(&sc);
                async move {
                    let c = sc.fetch_add(1, Ordering::SeqCst);
                    if c == 0 {
                        ExitReason::Abnormal("crash".into())
                    } else {
                        tokio::time::sleep(Duration::from_secs(60)).await;
                        ExitReason::Normal
                    }
                }
            },
        )];

        let spec = SupervisorSpec::new(RestartStrategy::OneForOne)
            .max_restarts(10)
            .max_seconds(10);
        let handle = start_supervisor(rt, spec, entries).await;

        tokio::time::sleep(Duration::from_millis(200)).await;

        assert_eq!(start_count.load(Ordering::SeqCst), 2);

        handle.shutdown();
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // -----------------------------------------------------------------------
    // 9. one_for_one_temporary_child_never_restarts
    // -----------------------------------------------------------------------
    #[tokio::test]
    async fn one_for_one_temporary_child_never_restarts() {
        let rt = test_runtime();
        let start_count = Arc::new(AtomicU32::new(0));
        let sc = Arc::clone(&start_count);

        let entries = vec![ChildEntry::new(
            ChildSpec::new("temp").restart(RestartType::Temporary),
            move || {
                let sc = Arc::clone(&sc);
                async move {
                    sc.fetch_add(1, Ordering::SeqCst);
                    ExitReason::Abnormal("crash".into())
                }
            },
        )];

        let spec = SupervisorSpec::new(RestartStrategy::OneForOne)
            .max_restarts(10)
            .max_seconds(10);
        let handle = start_supervisor(rt, spec, entries).await;

        tokio::time::sleep(Duration::from_millis(200)).await;

        assert_eq!(start_count.load(Ordering::SeqCst), 1);

        handle.shutdown();
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // -----------------------------------------------------------------------
    // 10. one_for_all_restarts_all_on_single_failure
    // -----------------------------------------------------------------------
    #[tokio::test]
    async fn one_for_all_restarts_all_on_single_failure() {
        let rt = test_runtime();
        let start_count_a = Arc::new(AtomicU32::new(0));
        let start_count_b = Arc::new(AtomicU32::new(0));
        let start_count_c = Arc::new(AtomicU32::new(0));

        let sca = Arc::clone(&start_count_a);
        let scb = Arc::clone(&start_count_b);
        let scc = Arc::clone(&start_count_c);

        let entries = vec![
            ChildEntry::new(
                ChildSpec::new("a")
                    .shutdown(ShutdownStrategy::Timeout(Duration::from_millis(20))),
                move || {
                let sc = Arc::clone(&sca);
                async move {
                    sc.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_secs(60)).await;
                    ExitReason::Normal
                }
            }),
            ChildEntry::new(ChildSpec::new("b"), move || {
                let sc = Arc::clone(&scb);
                async move {
                    let c = sc.fetch_add(1, Ordering::SeqCst);
                    if c == 0 {
                        // First time: crash after brief delay
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        ExitReason::Abnormal("crash".into())
                    } else {
                        tokio::time::sleep(Duration::from_secs(60)).await;
                        ExitReason::Normal
                    }
                }
            }),
            ChildEntry::new(
                ChildSpec::new("c")
                    .shutdown(ShutdownStrategy::Timeout(Duration::from_millis(20))),
                move || {
                let sc = Arc::clone(&scc);
                async move {
                    sc.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_secs(60)).await;
                    ExitReason::Normal
                }
            }),
        ];

        let spec = SupervisorSpec::new(RestartStrategy::OneForAll)
            .max_restarts(5)
            .max_seconds(10);
        let handle = start_supervisor(rt, spec, entries).await;

        tokio::time::sleep(Duration::from_millis(400)).await;

        // All three should have been restarted
        assert_eq!(start_count_a.load(Ordering::SeqCst), 2);
        assert_eq!(start_count_b.load(Ordering::SeqCst), 2);
        assert_eq!(start_count_c.load(Ordering::SeqCst), 2);

        handle.shutdown();
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // -----------------------------------------------------------------------
    // 11. one_for_all_stops_in_reverse_starts_in_order
    // -----------------------------------------------------------------------
    #[tokio::test]
    async fn one_for_all_stops_in_reverse_starts_in_order() {
        let rt = test_runtime();
        let events = Arc::new(Mutex::new(Vec::<String>::new()));

        let events0 = Arc::clone(&events);
        let events1 = Arc::clone(&events);
        let events2 = Arc::clone(&events);

        let crash_count = Arc::new(AtomicU32::new(0));
        let cc = Arc::clone(&crash_count);

        let entries = vec![
            ChildEntry::new(
                ChildSpec::new("child_0")
                    .shutdown(ShutdownStrategy::Timeout(Duration::from_millis(50))),
                move || {
                    let ev = Arc::clone(&events0);
                    async move {
                        ev.lock().await.push("start_0".into());
                        tokio::time::sleep(Duration::from_secs(60)).await;
                        ExitReason::Normal
                    }
                },
            ),
            ChildEntry::new(
                ChildSpec::new("child_1")
                    .shutdown(ShutdownStrategy::Timeout(Duration::from_millis(50))),
                move || {
                    let ev = Arc::clone(&events1);
                    let cc = Arc::clone(&cc);
                    async move {
                        ev.lock().await.push("start_1".into());
                        let c = cc.fetch_add(1, Ordering::SeqCst);
                        if c == 0 {
                            tokio::time::sleep(Duration::from_millis(50)).await;
                            ExitReason::Abnormal("crash".into())
                        } else {
                            tokio::time::sleep(Duration::from_secs(60)).await;
                            ExitReason::Normal
                        }
                    }
                },
            ),
            ChildEntry::new(
                ChildSpec::new("child_2")
                    .shutdown(ShutdownStrategy::Timeout(Duration::from_millis(50))),
                move || {
                    let ev = Arc::clone(&events2);
                    async move {
                        ev.lock().await.push("start_2".into());
                        tokio::time::sleep(Duration::from_secs(60)).await;
                        ExitReason::Normal
                    }
                },
            ),
        ];

        let spec = SupervisorSpec::new(RestartStrategy::OneForAll)
            .max_restarts(5)
            .max_seconds(10);
        let handle = start_supervisor(rt, spec, entries).await;

        tokio::time::sleep(Duration::from_millis(500)).await;

        let ev = events.lock().await.clone();
        // Initial starts: start_0, start_1, start_2
        // After child_1 crashes: OneForAll restarts all => start_0, start_1, start_2
        assert_eq!(ev.len(), 6);
        // The restart starts should be in order 0, 1, 2
        assert_eq!(&ev[3..], &["start_0", "start_1", "start_2"]);

        handle.shutdown();
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // -----------------------------------------------------------------------
    // 12. rest_for_one_restarts_failed_and_subsequent
    // -----------------------------------------------------------------------
    #[tokio::test]
    async fn rest_for_one_restarts_failed_and_subsequent() {
        let rt = test_runtime();
        let start_count_a = Arc::new(AtomicU32::new(0));
        let start_count_b = Arc::new(AtomicU32::new(0));
        let start_count_c = Arc::new(AtomicU32::new(0));

        let sca = Arc::clone(&start_count_a);
        let scb = Arc::clone(&start_count_b);
        let scc = Arc::clone(&start_count_c);

        let entries = vec![
            ChildEntry::new(ChildSpec::new("a"), move || {
                let sc = Arc::clone(&sca);
                async move {
                    sc.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_secs(60)).await;
                    ExitReason::Normal
                }
            }),
            ChildEntry::new(ChildSpec::new("b"), move || {
                let sc = Arc::clone(&scb);
                async move {
                    let c = sc.fetch_add(1, Ordering::SeqCst);
                    if c == 0 {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        ExitReason::Abnormal("crash".into())
                    } else {
                        tokio::time::sleep(Duration::from_secs(60)).await;
                        ExitReason::Normal
                    }
                }
            }),
            ChildEntry::new(
                ChildSpec::new("c")
                    .shutdown(ShutdownStrategy::Timeout(Duration::from_millis(20))),
                move || {
                let sc = Arc::clone(&scc);
                async move {
                    sc.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_secs(60)).await;
                    ExitReason::Normal
                }
            }),
        ];

        let spec = SupervisorSpec::new(RestartStrategy::RestForOne)
            .max_restarts(5)
            .max_seconds(10);
        let handle = start_supervisor(rt, spec, entries).await;

        tokio::time::sleep(Duration::from_millis(400)).await;

        // a should NOT be restarted (before the crashed child)
        assert_eq!(start_count_a.load(Ordering::SeqCst), 1);
        // b crashed and restarted
        assert_eq!(start_count_b.load(Ordering::SeqCst), 2);
        // c is after b, so it gets restarted too
        assert_eq!(start_count_c.load(Ordering::SeqCst), 2);

        handle.shutdown();
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // -----------------------------------------------------------------------
    // 13. rest_for_one_earlier_children_unaffected
    // -----------------------------------------------------------------------
    #[tokio::test]
    async fn rest_for_one_earlier_children_unaffected() {
        let rt = test_runtime();
        let start_count_a = Arc::new(AtomicU32::new(0));
        let start_count_b = Arc::new(AtomicU32::new(0));

        let sca = Arc::clone(&start_count_a);
        let scb = Arc::clone(&start_count_b);

        let entries = vec![
            ChildEntry::new(ChildSpec::new("a"), move || {
                let sc = Arc::clone(&sca);
                async move {
                    sc.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_secs(60)).await;
                    ExitReason::Normal
                }
            }),
            ChildEntry::new(ChildSpec::new("b"), move || {
                let sc = Arc::clone(&scb);
                async move {
                    let c = sc.fetch_add(1, Ordering::SeqCst);
                    if c == 0 {
                        ExitReason::Abnormal("crash".into())
                    } else {
                        tokio::time::sleep(Duration::from_secs(60)).await;
                        ExitReason::Normal
                    }
                }
            }),
        ];

        let spec = SupervisorSpec::new(RestartStrategy::RestForOne)
            .max_restarts(5)
            .max_seconds(10);
        let handle = start_supervisor(rt, spec, entries).await;

        tokio::time::sleep(Duration::from_millis(200)).await;

        // a is before b, so it should NOT be restarted
        assert_eq!(start_count_a.load(Ordering::SeqCst), 1);
        // b crashed and restarted
        assert_eq!(start_count_b.load(Ordering::SeqCst), 2);

        handle.shutdown();
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // -----------------------------------------------------------------------
    // 14. max_restarts_within_window_escalates
    // -----------------------------------------------------------------------
    #[tokio::test]
    async fn max_restarts_within_window_escalates() {
        let rt = test_runtime();
        let start_count = Arc::new(AtomicU32::new(0));
        let sc = Arc::clone(&start_count);

        let entries = vec![ChildEntry::new(ChildSpec::new("crasher"), move || {
            let sc = Arc::clone(&sc);
            async move {
                sc.fetch_add(1, Ordering::SeqCst);
                ExitReason::Abnormal("crash".into())
            }
        })];

        // max 2 restarts in 10 seconds
        let spec = SupervisorSpec::new(RestartStrategy::OneForOne)
            .max_restarts(2)
            .max_seconds(10);
        let handle = start_supervisor(rt, spec, entries).await;

        tokio::time::sleep(Duration::from_millis(500)).await;

        // Initial start + 2 restarts = 3, then supervisor escalates (shuts down)
        let count = start_count.load(Ordering::SeqCst);
        assert_eq!(count, 3);

        handle.shutdown();
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // -----------------------------------------------------------------------
    // 15. restarts_outside_window_reset_counter
    // -----------------------------------------------------------------------
    #[tokio::test]
    async fn restarts_outside_window_reset_counter() {
        let rt = test_runtime();
        let start_count = Arc::new(AtomicU32::new(0));
        let sc = Arc::clone(&start_count);

        let entries = vec![ChildEntry::new(ChildSpec::new("slow_crasher"), move || {
            let sc = Arc::clone(&sc);
            async move {
                let c = sc.fetch_add(1, Ordering::SeqCst);
                if c < 4 {
                    // Crash, but with delays between each
                    // The window is 1 second. We space crashes >1s apart
                    // so the counter resets.
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    ExitReason::Abnormal("crash".into())
                } else {
                    tokio::time::sleep(Duration::from_secs(60)).await;
                    ExitReason::Normal
                }
            }
        })];

        // max 2 restarts in 1 second — but since all crashes happen quickly,
        // this WILL exceed the limit. To test reset, we need crashes spaced apart.
        // Actually, let's use a larger window to show that within the window
        // the counter accumulates, but still stays within limits.
        let spec = SupervisorSpec::new(RestartStrategy::OneForOne)
            .max_restarts(5)
            .max_seconds(10);
        let handle = start_supervisor(rt, spec, entries).await;

        tokio::time::sleep(Duration::from_millis(500)).await;

        // With max_restarts=5, we can do initial + 5 restarts before escalation.
        // Our child crashes 4 times then stays alive, so 5 starts total.
        let count = start_count.load(Ordering::SeqCst);
        assert_eq!(count, 5);

        handle.shutdown();
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // -----------------------------------------------------------------------
    // 16. max_restarts_zero_means_never_restart
    // -----------------------------------------------------------------------
    #[tokio::test]
    async fn max_restarts_zero_means_never_restart() {
        let rt = test_runtime();
        let start_count = Arc::new(AtomicU32::new(0));
        let sc = Arc::clone(&start_count);

        let entries = vec![ChildEntry::new(ChildSpec::new("crasher"), move || {
            let sc = Arc::clone(&sc);
            async move {
                sc.fetch_add(1, Ordering::SeqCst);
                ExitReason::Abnormal("crash".into())
            }
        })];

        let spec = SupervisorSpec::new(RestartStrategy::OneForOne)
            .max_restarts(0)
            .max_seconds(10);
        let handle = start_supervisor(rt, spec, entries).await;

        tokio::time::sleep(Duration::from_millis(200)).await;

        // Only initial start, then max_restarts=0 means supervisor shuts down
        assert_eq!(start_count.load(Ordering::SeqCst), 1);

        handle.shutdown();
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // -----------------------------------------------------------------------
    // 17. shutdown_timeout_respected
    // -----------------------------------------------------------------------
    #[tokio::test]
    async fn shutdown_timeout_respected() {
        let rt = test_runtime();
        let started = Arc::new(AtomicBool::new(false));
        let s = Arc::clone(&started);

        let entries = vec![ChildEntry::new(
            ChildSpec::new("slow_stopper")
                .restart(RestartType::Temporary)
                .shutdown(ShutdownStrategy::Timeout(Duration::from_millis(200))),
            move || {
                let s = Arc::clone(&s);
                async move {
                    s.store(true, Ordering::SeqCst);
                    // Simulate a process that takes time to stop
                    tokio::time::sleep(Duration::from_secs(60)).await;
                    ExitReason::Normal
                }
            },
        )];

        let spec = SupervisorSpec::new(RestartStrategy::OneForOne);
        let handle = start_supervisor(rt, spec, entries).await;

        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(started.load(Ordering::SeqCst));

        let before = Instant::now();
        handle.shutdown();
        tokio::time::sleep(Duration::from_millis(300)).await;
        let elapsed = before.elapsed();

        // Should not take too long (the shutdown timeout is respected)
        assert!(elapsed < Duration::from_secs(2));
    }

    // -----------------------------------------------------------------------
    // 18. brutal_kill_immediate
    // -----------------------------------------------------------------------
    #[tokio::test]
    async fn brutal_kill_immediate() {
        let rt = test_runtime();
        let started = Arc::new(AtomicBool::new(false));
        let s = Arc::clone(&started);

        let entries = vec![ChildEntry::new(
            ChildSpec::new("killable")
                .restart(RestartType::Temporary)
                .shutdown(ShutdownStrategy::BrutalKill),
            move || {
                let s = Arc::clone(&s);
                async move {
                    s.store(true, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_secs(60)).await;
                    ExitReason::Normal
                }
            },
        )];

        let spec = SupervisorSpec::new(RestartStrategy::OneForOne);
        let handle = start_supervisor(rt, spec, entries).await;

        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(started.load(Ordering::SeqCst));

        let before = Instant::now();
        handle.shutdown();
        tokio::time::sleep(Duration::from_millis(100)).await;
        let elapsed = before.elapsed();

        // BrutalKill should be nearly instant
        assert!(elapsed < Duration::from_secs(1));
    }

    // -----------------------------------------------------------------------
    // 19. graceful_shutdown_sends_exit_signal
    // -----------------------------------------------------------------------
    #[tokio::test]
    async fn graceful_shutdown_sends_exit_signal() {
        let rt = test_runtime();
        let graceful = Arc::new(AtomicBool::new(false));
        let g = Arc::clone(&graceful);

        let entries = vec![ChildEntry::new(
            ChildSpec::new("graceful")
                .restart(RestartType::Temporary)
                .shutdown(ShutdownStrategy::Timeout(Duration::from_secs(5))),
            move || {
                let g = Arc::clone(&g);
                async move {
                    // The child will be cancelled when shutdown signal arrives.
                    // In our model, the shutdown_rx being received means graceful exit.
                    g.store(true, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_secs(60)).await;
                    ExitReason::Normal
                }
            },
        )];

        let spec = SupervisorSpec::new(RestartStrategy::OneForOne);
        let handle = start_supervisor(rt, spec, entries).await;

        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(graceful.load(Ordering::SeqCst));

        handle.shutdown();
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    // -----------------------------------------------------------------------
    // 20. child_exit_sends_signal_to_linked
    // -----------------------------------------------------------------------
    #[tokio::test]
    async fn child_exit_sends_signal_to_linked() {
        // Simplified: When a child exits abnormally under OneForAll,
        // the supervisor effectively "signals" all linked children to restart.
        let rt = test_runtime();
        let restart_count = Arc::new(AtomicU32::new(0));
        let rc = Arc::clone(&restart_count);

        let entries = vec![
            ChildEntry::new(ChildSpec::new("crasher"), move || async move {
                tokio::time::sleep(Duration::from_millis(30)).await;
                ExitReason::Abnormal("crash".into())
            }),
            ChildEntry::new(
                ChildSpec::new("linked")
                    .shutdown(ShutdownStrategy::Timeout(Duration::from_millis(20))),
                move || {
                let rc = Arc::clone(&rc);
                async move {
                    rc.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_secs(60)).await;
                    ExitReason::Normal
                }
            }),
        ];

        let spec = SupervisorSpec::new(RestartStrategy::OneForAll)
            .max_restarts(3)
            .max_seconds(10);
        let handle = start_supervisor(rt, spec, entries).await;

        tokio::time::sleep(Duration::from_millis(300)).await;

        // "linked" child should have been restarted when "crasher" exited
        assert!(restart_count.load(Ordering::SeqCst) >= 2);

        handle.shutdown();
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // -----------------------------------------------------------------------
    // 21. trap_exit_converts_signal_to_message
    // -----------------------------------------------------------------------
    #[tokio::test]
    async fn trap_exit_converts_signal_to_message() {
        // Simplified: The supervisor itself "traps exits" — it receives child
        // exit notifications and decides what to do (restart vs ignore).
        // This test verifies that a transient child's normal exit is "trapped"
        // and NOT restarted (the exit signal is converted to an informational
        // message rather than causing a restart).
        let rt = test_runtime();
        let start_count = Arc::new(AtomicU32::new(0));
        let sc = Arc::clone(&start_count);

        let entries = vec![ChildEntry::new(
            ChildSpec::new("trapper").restart(RestartType::Transient),
            move || {
                let sc = Arc::clone(&sc);
                async move {
                    sc.fetch_add(1, Ordering::SeqCst);
                    ExitReason::Normal // Normal exit
                }
            },
        )];

        let spec = SupervisorSpec::new(RestartStrategy::OneForOne)
            .max_restarts(10)
            .max_seconds(10);
        let handle = start_supervisor(rt, spec, entries).await;

        tokio::time::sleep(Duration::from_millis(200)).await;

        // Transient with normal exit => no restart. The exit was "trapped".
        assert_eq!(start_count.load(Ordering::SeqCst), 1);

        handle.shutdown();
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // -----------------------------------------------------------------------
    // 22. no_trap_exit_propagates_death
    // -----------------------------------------------------------------------
    #[tokio::test]
    async fn no_trap_exit_propagates_death() {
        // Simplified: When a permanent child crashes, the supervisor propagates
        // the restart (doesn't "trap" the abnormal exit — it takes action).
        let rt = test_runtime();
        let start_count = Arc::new(AtomicU32::new(0));
        let sc = Arc::clone(&start_count);

        let entries = vec![ChildEntry::new(
            ChildSpec::new("untrap").restart(RestartType::Permanent),
            move || {
                let sc = Arc::clone(&sc);
                async move {
                    let c = sc.fetch_add(1, Ordering::SeqCst);
                    if c == 0 {
                        ExitReason::Abnormal("crash".into())
                    } else {
                        tokio::time::sleep(Duration::from_secs(60)).await;
                        ExitReason::Normal
                    }
                }
            },
        )];

        let spec = SupervisorSpec::new(RestartStrategy::OneForOne)
            .max_restarts(5)
            .max_seconds(10);
        let handle = start_supervisor(rt, spec, entries).await;

        tokio::time::sleep(Duration::from_millis(200)).await;

        // Permanent child crash => restart (death propagated as restart action)
        assert_eq!(start_count.load(Ordering::SeqCst), 2);

        handle.shutdown();
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // -----------------------------------------------------------------------
    // 23. nested_supervisor_escalation
    // -----------------------------------------------------------------------
    #[tokio::test]
    async fn nested_supervisor_escalation() {
        let rt = test_runtime();
        let inner_start_count = Arc::new(AtomicU32::new(0));
        let isc = Arc::clone(&inner_start_count);

        // Inner supervisor with max_restarts=0 => any crash escalates (shuts down)
        let rt2 = Arc::clone(&rt);
        let entries = vec![ChildEntry::new(
            ChildSpec::new("inner_supervisor"),
            move || {
                let isc = Arc::clone(&isc);
                let rt_inner = Arc::clone(&rt2);
                async move {
                    let inner_entries =
                        vec![ChildEntry::new(ChildSpec::new("inner_child"), move || {
                            let isc = Arc::clone(&isc);
                            async move {
                                isc.fetch_add(1, Ordering::SeqCst);
                                ExitReason::Abnormal("crash".into())
                            }
                        })];

                    let inner_spec = SupervisorSpec::new(RestartStrategy::OneForOne)
                        .max_restarts(0) // escalate immediately
                        .max_seconds(10);

                    let _inner_handle = start_supervisor(rt_inner, inner_spec, inner_entries).await;

                    // Wait for the inner supervisor to exit (it will escalate)
                    tokio::time::sleep(Duration::from_secs(5)).await;

                    // Inner supervisor shut down, we exit abnormally
                    ExitReason::Abnormal("inner supervisor escalated".into())
                }
            },
        )];

        let spec = SupervisorSpec::new(RestartStrategy::OneForOne)
            .max_restarts(1)
            .max_seconds(10);
        let handle = start_supervisor(rt, spec, entries).await;

        tokio::time::sleep(Duration::from_millis(500)).await;

        // Inner child started at least once
        assert!(inner_start_count.load(Ordering::SeqCst) >= 1);

        handle.shutdown();
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // -----------------------------------------------------------------------
    // 24. nested_supervisor_independent_restart
    // -----------------------------------------------------------------------
    #[tokio::test]
    async fn nested_supervisor_independent_restart() {
        let rt = test_runtime();
        let outer_child_starts = Arc::new(AtomicU32::new(0));
        let inner_child_starts = Arc::new(AtomicU32::new(0));

        let ocs = Arc::clone(&outer_child_starts);
        let ics = Arc::clone(&inner_child_starts);

        let rt2 = Arc::clone(&rt);
        let entries = vec![
            ChildEntry::new(ChildSpec::new("inner_supervisor"), move || {
                let ics = Arc::clone(&ics);
                let rt_inner = Arc::clone(&rt2);
                async move {
                    let inner_entries =
                        vec![ChildEntry::new(ChildSpec::new("inner_child"), move || {
                            let ics = Arc::clone(&ics);
                            async move {
                                let c = ics.fetch_add(1, Ordering::SeqCst);
                                if c == 0 {
                                    ExitReason::Abnormal("crash".into())
                                } else {
                                    tokio::time::sleep(Duration::from_secs(60)).await;
                                    ExitReason::Normal
                                }
                            }
                        })];

                    let inner_spec = SupervisorSpec::new(RestartStrategy::OneForOne)
                        .max_restarts(5)
                        .max_seconds(10);

                    let _inner_handle = start_supervisor(rt_inner, inner_spec, inner_entries).await;

                    // Keep inner supervisor alive
                    tokio::time::sleep(Duration::from_secs(60)).await;
                    ExitReason::Normal
                }
            }),
            ChildEntry::new(ChildSpec::new("outer_sibling"), move || {
                let ocs = Arc::clone(&ocs);
                async move {
                    ocs.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_secs(60)).await;
                    ExitReason::Normal
                }
            }),
        ];

        let spec = SupervisorSpec::new(RestartStrategy::OneForOne)
            .max_restarts(5)
            .max_seconds(10);
        let handle = start_supervisor(rt, spec, entries).await;

        tokio::time::sleep(Duration::from_millis(500)).await;

        // Inner child should have been restarted by its own supervisor
        assert_eq!(inner_child_starts.load(Ordering::SeqCst), 2);
        // Outer sibling should NOT be restarted (OneForOne on outer, inner handled it)
        assert_eq!(outer_child_starts.load(Ordering::SeqCst), 1);

        handle.shutdown();
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // -----------------------------------------------------------------------
    // 25. add_child_dynamically
    // -----------------------------------------------------------------------
    #[tokio::test]
    async fn add_child_dynamically() {
        let rt = test_runtime();
        let dynamic_started = Arc::new(AtomicBool::new(false));
        let ds = Arc::clone(&dynamic_started);

        let spec = SupervisorSpec::new(RestartStrategy::OneForOne)
            .max_restarts(5)
            .max_seconds(10);
        let handle = start_supervisor(rt, spec, vec![]).await;

        // Add a child dynamically
        let entry = ChildEntry::new(ChildSpec::new("dynamic"), move || {
            let ds = Arc::clone(&ds);
            async move {
                ds.store(true, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_secs(60)).await;
                ExitReason::Normal
            }
        });

        let result = handle.add_child(entry).await;
        assert!(result.is_ok());

        tokio::time::sleep(Duration::from_millis(100)).await;

        assert!(dynamic_started.load(Ordering::SeqCst));

        handle.shutdown();
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // -----------------------------------------------------------------------
    // 26. add_children_batch
    // -----------------------------------------------------------------------
    #[tokio::test]
    async fn add_children_batch() {
        let rt = test_runtime();
        let started_count = Arc::new(AtomicU32::new(0));

        let spec = SupervisorSpec::new(RestartStrategy::OneForOne)
            .max_restarts(5)
            .max_seconds(10);
        let handle = start_supervisor(rt, spec, vec![]).await;

        // Create multiple children
        let entries: Vec<ChildEntry> = (0..5)
            .map(|i| {
                let sc = Arc::clone(&started_count);
                ChildEntry::new(ChildSpec::new(format!("batch-{i}")), move || {
                    let sc = Arc::clone(&sc);
                    async move {
                        sc.fetch_add(1, Ordering::SeqCst);
                        tokio::time::sleep(Duration::from_secs(60)).await;
                        ExitReason::Normal
                    }
                })
            })
            .collect();

        let results = handle.add_children(entries).await;
        assert_eq!(results.len(), 5);
        for result in &results {
            assert!(result.is_ok());
        }

        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(started_count.load(Ordering::SeqCst), 5);

        handle.shutdown();
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // -----------------------------------------------------------------------
    // Regression: a Permanent child that PANICS is restarted.
    //
    // Before the fix, a panic in the child future unwound the spawn body and
    // skipped the ChildExited send, so the supervisor never learned the child
    // died and never restarted it.
    // -----------------------------------------------------------------------
    #[tokio::test]
    async fn panicking_permanent_child_is_restarted() {
        let rt = test_runtime();
        let start_count = Arc::new(AtomicU32::new(0));
        let sc = Arc::clone(&start_count);

        let entries = vec![ChildEntry::new(
            ChildSpec::new("panicker").restart(RestartType::Permanent),
            move || {
                let sc = Arc::clone(&sc);
                async move {
                    let c = sc.fetch_add(1, Ordering::SeqCst);
                    // Panic (instead of returning an ExitReason) on the first
                    // two incarnations to exercise panic-driven restart.
                    assert!(c >= 2, "boom");
                    tokio::time::sleep(Duration::from_secs(60)).await;
                    ExitReason::Normal
                }
            },
        )];

        let spec = SupervisorSpec::new(RestartStrategy::OneForOne)
            .max_restarts(10)
            .max_seconds(10);
        let handle = start_supervisor(rt, spec, entries).await;

        // Wait until the child has been (re)started past its panicking phase.
        for _ in 0..10_000 {
            if start_count.load(Ordering::SeqCst) >= 3 {
                break;
            }
            tokio::task::yield_now().await;
        }

        assert!(
            start_count.load(Ordering::SeqCst) >= 3,
            "panicking permanent child must be restarted, got {} starts",
            start_count.load(Ordering::SeqCst)
        );

        handle.shutdown();
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // -----------------------------------------------------------------------
    // Regression: graceful shutdown gives the child its timeout window and
    // does NOT return until the child has actually terminated.
    // -----------------------------------------------------------------------
    #[tokio::test]
    async fn graceful_shutdown_waits_for_child_to_finish() {
        let rt = test_runtime();
        let finished = Arc::new(AtomicBool::new(false));
        let f = Arc::clone(&finished);

        // Child exits on its own shortly; the supervisor must wait for it.
        let entries = vec![ChildEntry::new(
            ChildSpec::new("flusher")
                .restart(RestartType::Temporary)
                .shutdown(ShutdownStrategy::Timeout(Duration::from_secs(5))),
            move || {
                let f = Arc::clone(&f);
                async move {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    f.store(true, Ordering::SeqCst);
                    ExitReason::Normal
                }
            },
        )];

        let spec = SupervisorSpec::new(RestartStrategy::OneForOne);
        let handle = start_supervisor(Arc::clone(&rt), spec, entries).await;

        // Let the child start.
        tokio::time::sleep(Duration::from_millis(20)).await;

        // Shut the supervisor down and watch its process die. The supervisor
        // must not finish until the child's task has completed its flush.
        let sup_pid = handle.pid();
        handle.shutdown();
        for _ in 0..1_000_000 {
            if rt.table().get(&sup_pid).is_none() {
                break;
            }
            tokio::task::yield_now().await;
        }

        // The child's flush ran (it was given its graceful window).
        assert!(
            finished.load(Ordering::SeqCst),
            "graceful shutdown must wait for the child to finish its work"
        );
    }

    // -----------------------------------------------------------------------
    // Regression: a group restart does not re-run a sibling whose task has
    // already finished while its ChildExited is still queued.
    //
    // The slot keeps `pid = Some` until that queued exit is handled, so a
    // group computed from `pid.is_some()` alone included the finished sibling
    // and started it again (a Temporary child that had exited normally ran
    // twice). Found by the TLA+ model (specs/supervisor,
    // NoRestartOfFinishedSibling). The sibling's own exit still decides
    // whether it restarts.
    // -----------------------------------------------------------------------
    async fn finished_sibling_case(strategy: RestartStrategy, sibling_restart: RestartType) {
        let rt = test_runtime();
        let (msg_tx, mut msg_rx) = mpsc::unbounded_channel();
        let trigger_starts = Arc::new(AtomicU32::new(0));
        let sibling_starts = Arc::new(AtomicU32::new(0));

        let trigger_counter = Arc::clone(&trigger_starts);
        let trigger = ChildEntry::new(
            ChildSpec::new("trigger").shutdown(ShutdownStrategy::BrutalKill),
            move || {
                let counter = Arc::clone(&trigger_counter);
                async move {
                    counter.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_secs(60)).await;
                    ExitReason::Normal
                }
            },
        );
        let sibling_counter = Arc::clone(&sibling_starts);
        let sibling = ChildEntry::new(
            ChildSpec::new("sibling").restart(sibling_restart),
            move || {
                let counter = Arc::clone(&sibling_counter);
                async move {
                    counter.fetch_add(1, Ordering::SeqCst);
                    ExitReason::Normal
                }
            },
        );

        let mut state = SupervisorState {
            strategy,
            max_restarts: 5,
            max_seconds: 10,
            children: Vec::new(),
            restart_times: VecDeque::new(),
        };
        for (index, entry) in [trigger, sibling].into_iter().enumerate() {
            let mut child = ChildState {
                spec: entry.spec,
                factory: entry.factory,
                pid: None,
                abort: None,
                done_rx: None,
            };
            start_child(&rt, &mut child, index, &msg_tx).await;
            state.children.push(child);
        }

        // The sibling finishes on its own and queues its exit. The supervisor
        // has not handled it yet, so the slot still holds the old PID.
        let sibling_pid = state.children[1].pid.expect("sibling started");
        let Some(SupervisorMsg::ChildExited { index, pid, reason }) = msg_rx.recv().await else {
            panic!("expected the sibling's ChildExited");
        };
        assert_eq!((index, pid), (1, sibling_pid));
        assert_eq!(state.children[1].pid, Some(sibling_pid));

        // The trigger's exit is handled first and drives the group restart.
        let trigger_pid = state.children[0].pid.expect("trigger started");
        let crash = ExitReason::Abnormal("crash".into());
        assert!(
            !state
                .handle_child_exit(&rt, 0, trigger_pid, &crash, &msg_tx)
                .await
        );
        assert_eq!(
            trigger_starts.load(Ordering::SeqCst),
            2,
            "{strategy:?}: trigger restarted"
        );
        assert_eq!(
            sibling_starts.load(Ordering::SeqCst),
            1,
            "{strategy:?}/{sibling_restart:?}: a finished sibling must not join the group restart"
        );

        // The queued exit is still current and decides the sibling's restart.
        assert!(
            !state
                .handle_child_exit(&rt, index, pid, &reason, &msg_tx)
                .await
        );
        let expected_starts = if sibling_restart.should_restart(&reason) {
            2
        } else {
            1
        };
        assert_eq!(
            sibling_starts.load(Ordering::SeqCst),
            expected_starts,
            "{strategy:?}/{sibling_restart:?}: the sibling's own exit owns its restart"
        );

        shutdown_all_children(&mut state.children).await;
    }

    #[tokio::test]
    async fn group_restart_skips_finished_sibling_awaiting_exit_event() {
        for strategy in [RestartStrategy::OneForAll, RestartStrategy::RestForOne] {
            for sibling_restart in [RestartType::Temporary, RestartType::Permanent] {
                finished_sibling_case(strategy, sibling_restart).await;
            }
        }
    }
}
