use std::collections::VecDeque;
use std::future::{poll_fn, ready};
use std::panic::{self, AssertUnwindSafe};
use std::pin::pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::task::Poll;
use std::time::Duration;

use tokio::sync::{mpsc, oneshot};

use crate::gen_server::types::{CallEnvelope, CallError, Envelope, GenServer, GenServerContext};
use crate::process::mailbox::{Mailbox, MailboxRx};
use crate::process::table::{ProcessHandle, ProcessTable};
use crate::process::{ExitReason, Message, ProcessId, SendError};
use crate::router::{LocalRouter, MessageRouter};
use crate::runtime::Runtime;
use crate::sys::{DebugOpts, ProcessRunState, ProcessStatus};

// ---------------------------------------------------------------------------
// Sys command types (internal to the engine)
// ---------------------------------------------------------------------------

/// A boxed closure that reads the state and sends back data via a oneshot.
///
/// This allows `sys_get_state` to clone the state inside the engine loop
/// without requiring `S::State` to be `Any`.
type StateGetter<S> = Box<dyn FnOnce(&<S as GenServer>::State) + Send>;

/// Commands queued for the engine loop by the sys debug methods.
pub(crate) enum SysCommand<S: GenServer> {
    /// Clone the current state and send it back.
    GetState(StateGetter<S>),
    /// Suspend the process (stop processing calls/casts/info).
    Suspend(oneshot::Sender<()>),
    /// Resume a suspended process.
    Resume(oneshot::Sender<()>),
    /// Return the process status.
    GetStatus(oneshot::Sender<ProcessStatus>),
}

/// Sys commands waiting for the engine, kept beside the request channel so
/// they keep priority over a backlog: the engine checks `pending` before every
/// message, and an [`Envelope::Sys`] marker wakes it when idle.
///
/// The engine holds the only strong reference. When it stops, queued commands
/// drop with the queue and their callers see `ServerDead`.
struct SysQueue<S: GenServer> {
    pending: AtomicBool,
    commands: Mutex<VecDeque<SysCommand<S>>>,
}

impl<S: GenServer> SysQueue<S> {
    const fn new() -> Self {
        Self {
            pending: AtomicBool::new(false),
            commands: Mutex::new(VecDeque::new()),
        }
    }

    fn push(&self, cmd: SysCommand<S>) {
        self.commands
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push_back(cmd);
        self.pending.store(true, Ordering::Release);
    }

    /// Run every queued command. Commands are popped one at a time so no lock
    /// is held while one runs (`GetState` runs the state's `Clone`).
    fn run(&self, state: &S::State, debug: &mut InternalDebugState, pid: ProcessId) {
        // Plain load first: the usual nothing-queued case writes nothing.
        if !self.pending.load(Ordering::Relaxed) || !self.pending.swap(false, Ordering::Acquire) {
            return;
        }
        loop {
            let next = self
                .commands
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .pop_front();
            let Some(cmd) = next else { break };
            handle_sys_command::<S>(cmd, state, debug, pid);
        }
    }
}

// ---------------------------------------------------------------------------
// GenServerRef
// ---------------------------------------------------------------------------

/// Handle to a running `GenServer`, used by clients to send calls and casts.
pub struct GenServerRef<S: GenServer> {
    pid: ProcessId,
    /// Calls and casts in send order, plus sys wake-ups.
    tx: mpsc::UnboundedSender<Envelope<S>>,
    sys: Weak<SysQueue<S>>,
}

// Manual Clone because derive requires S: Clone which we don't need
impl<S: GenServer> Clone for GenServerRef<S> {
    fn clone(&self) -> Self {
        Self {
            pid: self.pid,
            tx: self.tx.clone(),
            sys: self.sys.clone(),
        }
    }
}

impl<S: GenServer> GenServerRef<S> {
    /// The PID of the `GenServer` process.
    #[must_use]
    pub const fn pid(&self) -> ProcessId {
        self.pid
    }

    /// Send a synchronous call and wait for the reply.
    ///
    /// Calls and casts share one queue, so the server handles this call after
    /// every cast sent earlier from the same task. If the call times out (or is
    /// dropped) before the server reaches it, the server skips it:
    /// `handle_call` never runs for an abandoned call.
    ///
    /// # Errors
    ///
    /// Returns `CallError::ServerDead` if the server has shut down, or
    /// `CallError::Timeout` if no reply arrives within the given duration.
    pub async fn call(&self, msg: S::Call, timeout: Duration) -> Result<S::Reply, CallError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        let envelope = CallEnvelope {
            msg,
            from: ProcessId::new(0, 0), // caller PID not tracked for now
            reply_tx,
        };

        // Enqueueing never waits (the queue is unbounded), so the whole budget
        // covers the reply: a busy or suspended server yields `Timeout`, never
        // a hang.
        self.tx
            .send(Envelope::Call(envelope))
            .map_err(|_| CallError::ServerDead)?;

        match tokio::time::timeout(timeout, reply_rx).await {
            Ok(Ok(reply)) => Ok(reply),
            Ok(Err(_)) => Err(CallError::ServerDead),
            Err(_) => Err(CallError::Timeout),
        }
    }

    /// Send an asynchronous cast (fire-and-forget).
    ///
    /// # Errors
    ///
    /// Returns `SendError::ProcessDead` if the server has shut down.
    pub fn cast(&self, msg: S::Cast) -> Result<(), SendError> {
        self.tx
            .send(Envelope::Cast(msg))
            .map_err(|_| SendError::ProcessDead(self.pid))
    }

    // -----------------------------------------------------------------------
    // Sys debug methods
    // -----------------------------------------------------------------------

    /// Queue a sys command built around a reply channel and wait for the reply.
    async fn sys_request<T: Send>(
        &self,
        timeout: Duration,
        command: impl FnOnce(oneshot::Sender<T>) -> SysCommand<S> + Send,
    ) -> Result<T, CallError> {
        let (tx, rx) = oneshot::channel();
        // Push, then wake. The strong reference ends with this statement, so a
        // dying engine still drops the command and its caller sees
        // `ServerDead` rather than waiting out the timeout.
        self.sys
            .upgrade()
            .ok_or(CallError::ServerDead)?
            .push(command(tx));
        self.tx
            .send(Envelope::Sys)
            .map_err(|_| CallError::ServerDead)?;

        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(_)) => Err(CallError::ServerDead),
            Err(_) => Err(CallError::Timeout),
        }
    }

    /// Get the current state of the server (for debugging).
    ///
    /// Equivalent to Erlang's `:sys.get_state/2`.
    ///
    /// # Errors
    ///
    /// Returns `CallError::Timeout` if the server does not respond within the
    /// given duration, or `CallError::ServerDead` if the server has shut down.
    pub async fn sys_get_state(&self, timeout: Duration) -> Result<S::State, CallError>
    where
        S::State: Clone,
    {
        self.sys_request(timeout, |tx| {
            SysCommand::GetState(Box::new(move |state: &S::State| {
                let _ = tx.send(state.clone());
            }))
        })
        .await
    }

    /// Suspend the server so it stops processing calls, casts, and info
    /// messages. Sys commands continue to be processed while suspended.
    ///
    /// Equivalent to Erlang's `:sys.suspend/2`. Calling this on an already
    /// suspended server is idempotent.
    ///
    /// # Errors
    ///
    /// Returns `CallError::Timeout` if the server does not respond within the
    /// given duration, or `CallError::ServerDead` if the server has shut down.
    pub async fn sys_suspend(&self, timeout: Duration) -> Result<(), CallError> {
        self.sys_request(timeout, SysCommand::Suspend).await
    }

    /// Resume a suspended server so it processes messages again.
    ///
    /// Equivalent to Erlang's `:sys.resume/2`. Calling this on a running
    /// (non-suspended) server is idempotent.
    ///
    /// # Errors
    ///
    /// Returns `CallError::Timeout` if the server does not respond within the
    /// given duration, or `CallError::ServerDead` if the server has shut down.
    pub async fn sys_resume(&self, timeout: Duration) -> Result<(), CallError> {
        self.sys_request(timeout, SysCommand::Resume).await
    }

    /// Get the server's status including PID, run state, and debug options.
    ///
    /// Equivalent to Erlang's `:sys.get_status/2`.
    ///
    /// # Errors
    ///
    /// Returns `CallError::Timeout` if the server does not respond within the
    /// given duration, or `CallError::ServerDead` if the server has shut down.
    pub async fn sys_get_status(
        &self,
        timeout: Duration,
    ) -> Result<ProcessStatus, CallError> {
        self.sys_request(timeout, SysCommand::GetStatus).await
    }
}

// ---------------------------------------------------------------------------
// Engine-internal debug state
// ---------------------------------------------------------------------------

/// Internal debug state maintained by the engine loop.
struct InternalDebugState {
    suspended: bool,
    debug_opts: DebugOpts,
}

impl InternalDebugState {
    const fn new() -> Self {
        Self {
            suspended: false,
            debug_opts: DebugOpts::new(),
        }
    }

    const fn run_state(&self) -> ProcessRunState {
        if self.suspended {
            ProcessRunState::Suspended
        } else {
            ProcessRunState::Running
        }
    }
}

// ---------------------------------------------------------------------------
// Handle a single sys command
// ---------------------------------------------------------------------------

/// Process a single `SysCommand` against the engine's state and debug info.
fn handle_sys_command<S: GenServer>(
    cmd: SysCommand<S>,
    state: &S::State,
    debug: &mut InternalDebugState,
    pid: ProcessId,
) {
    match cmd {
        SysCommand::GetState(getter) => getter(state),
        SysCommand::Suspend(reply) => {
            debug.suspended = true;
            let _ = reply.send(());
        }
        SysCommand::Resume(reply) => {
            debug.suspended = false;
            let _ = reply.send(());
        }
        SysCommand::GetStatus(reply) => {
            let status = ProcessStatus {
                pid,
                status: debug.run_state(),
                debug: debug.debug_opts.clone(),
                state_description: format!("{pid} — state type: {}", std::any::type_name::<S::State>()),
            };
            let _ = reply.send(status);
        }
    }
}

// ---------------------------------------------------------------------------
// spawn_gen_server
// ---------------------------------------------------------------------------

/// Spawn a `GenServer` as a process in the runtime.
///
/// Returns a typed `GenServerRef` for interacting with the server.
#[allow(clippy::unused_async)]
pub async fn spawn_gen_server<S: GenServer>(
    runtime: Arc<Runtime>,
    server: S,
) -> GenServerRef<S> {
    let table = Arc::clone(runtime.table());
    let pid = table.allocate_pid();

    // Calls and casts share one FIFO request channel; the routable mailbox
    // carries `handle_info` traffic; sys commands ride a side queue.
    let (tx, rx) = mpsc::unbounded_channel();
    let (mailbox_tx, mailbox_rx) = Mailbox::unbounded();
    table.insert(pid, ProcessHandle::new(mailbox_tx));
    let sys = Arc::new(SysQueue::new());
    let server_ref = GenServerRef {
        pid,
        tx,
        sys: Arc::downgrade(&sys),
    };

    let router: Arc<dyn MessageRouter> = Arc::new(LocalRouter::new(Arc::clone(&table)));
    let ctx = GenServerContext::with_router(pid, router);

    tokio::spawn(async move {
        // Declared first so it drops last: the server's channels are closed
        // before monitors see `DOWN`.
        let _exit = ExitGuard { table, pid };
        let mut engine = pin!(serve(server, ctx, rx, mailbox_rx, sys));
        // Panic isolation without a second task: catch the unwind at the poll
        // boundary and report it (don't swallow); `_exit` then routes the death
        // through `cleanup_process` like any other exit.
        let outcome = poll_fn(|cx| {
            match panic::catch_unwind(AssertUnwindSafe(|| engine.as_mut().poll(cx))) {
                Ok(poll) => poll.map(Ok),
                Err(payload) => Poll::Ready(Err(payload)),
            }
        })
        .await;
        if let Err(payload) = outcome {
            let msg = payload
                .downcast_ref::<&str>()
                .copied()
                .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
                .unwrap_or("non-string payload");
            eprintln!("rebar gen_server {pid} panicked: {msg}");
        }
    });

    server_ref
}

/// Routes the server's death through `cleanup_process` however the engine
/// stops (return, caught panic or runtime shutdown), so monitors get `DOWN`
/// and names are unregistered.
struct ExitGuard {
    table: Arc<ProcessTable>,
    pid: ProcessId,
}

impl Drop for ExitGuard {
    fn drop(&mut self) {
        self.table.cleanup_process(self.pid);
    }
}

/// What the engine handles next.
enum Next<S: GenServer> {
    Request(Envelope<S>),
    Info(Message),
    Continue,
    Closed,
}

/// The engine loop: runs `init`, serves until every ref is dropped or the
/// mailbox closes, then drains what is queued and runs `terminate`.
async fn serve<S: GenServer>(
    server: S,
    ctx: GenServerContext,
    mut rx: mpsc::UnboundedReceiver<Envelope<S>>,
    mut mailbox_rx: MailboxRx,
    sys: Arc<SysQueue<S>>,
) {
    let pid = ctx.self_pid();
    let Ok(mut state) = server.init(&ctx).await else {
        return;
    };
    let mut debug = InternalDebugState::new();
    // Calls and casts that arrived while suspended, replayed in order.
    let mut parked: VecDeque<Envelope<S>> = VecDeque::new();

    'serve: loop {
        // At most ONE continue runs ahead of the next message: handle_continue
        // precedes the next mailbox message (Elixir's semantics), yet a
        // continue that keeps re-enqueueing itself cannot starve the rest.
        if let Some(payload) = ctx.take_continue() {
            run_continue(&server, payload, &mut state, &ctx).await;
        }

        // Sys commands jump any backlog: they are checked before every message.
        sys.run(&state, &mut debug, pid);

        // Suspended: only sys commands run. Calls and casts are parked in
        // arrival order and info stays in the mailbox; dropping every ref
        // still shuts the server down.
        if debug.suspended {
            loop {
                match rx.recv().await {
                    Some(Envelope::Sys) => {
                        sys.run(&state, &mut debug, pid);
                        if !debug.suspended {
                            continue 'serve;
                        }
                    }
                    Some(request) => parked.push_back(request),
                    None => break 'serve,
                }
            }
        }

        let next = if let Some(request) = parked.pop_front() {
            // Replayed requests skip the channel's coop accounting; spend
            // budget so a long replay still yields to other tasks.
            tokio::task::coop::consume_budget().await;
            Next::Request(request)
        } else {
            tokio::select! {
                biased;
                request = rx.recv() => request.map_or(Next::Closed, Next::Request),
                info = mailbox_rx.recv() => info.map_or(Next::Closed, Next::Info),
                // Lowest priority: further continues run while nothing waits.
                () = ready(()), if ctx.has_continue() => Next::Continue,
            }
        };

        match next {
            Next::Request(Envelope::Call(call)) => {
                // The caller already gave up (timed out or dropped the call)
                // and can never see the reply: skip the abandoned work.
                if !call.reply_tx.is_closed() {
                    let reply = server
                        .handle_call(call.msg, call.from, &mut state, &ctx)
                        .await;
                    let _ = call.reply_tx.send(reply);
                }
            }
            Next::Request(Envelope::Cast(msg)) => {
                server.handle_cast(msg, &mut state, &ctx).await;
            }
            Next::Request(Envelope::Sys) => sys.run(&state, &mut debug, pid),
            Next::Info(msg) => server.handle_info(msg, &mut state, &ctx).await,
            Next::Continue => {
                if let Some(payload) = ctx.take_continue() {
                    run_continue(&server, payload, &mut state, &ctx).await;
                }
            }
            Next::Closed => break,
        }
    }

    // Graceful shutdown: best-effort run of the casts and info already queued
    // so they are not silently lost, then `terminate`. Queued calls are dropped
    // unrun (their callers see `ServerDead`); sys commands are debug-only.
    for request in parked {
        if let Envelope::Cast(msg) = request {
            server.handle_cast(msg, &mut state, &ctx).await;
        }
    }
    while let Some(request) = recv_queued(rx.recv()).await {
        if let Envelope::Cast(msg) = request {
            server.handle_cast(msg, &mut state, &ctx).await;
        }
    }
    while let Some(msg) = recv_queued(mailbox_rx.recv()).await {
        server.handle_info(msg, &mut state, &ctx).await;
    }
    server.terminate(ExitReason::Normal, &mut state).await;
}

/// Runs one continue. It arrives without a channel receive, so it spends coop
/// budget itself: a continue that keeps re-enqueueing itself must still yield,
/// or a single-threaded runtime would never run the server's callers.
async fn run_continue<S: GenServer>(
    server: &S,
    payload: rmpv::Value,
    state: &mut S::State,
    ctx: &GenServerContext,
) {
    tokio::task::coop::consume_budget().await;
    server.handle_continue(payload, state, ctx).await;
}

/// Takes an item that is already queued, without waiting. Unlike tokio's
/// `try_recv`, this never parks the worker thread on a sender mid-publish (that
/// item is left behind, as if not yet sent), and `unconstrained` keeps the coop
/// budget from cutting a drain short.
async fn recv_queued<T: Send>(recv: impl Future<Output = Option<T>> + Send) -> Option<T> {
    let mut recv = pin!(recv);
    tokio::task::coop::unconstrained(poll_fn(|cx| {
        Poll::Ready(match recv.as_mut().poll(cx) {
            Poll::Ready(item) => item,
            Poll::Pending => None,
        })
    }))
    .await
}
