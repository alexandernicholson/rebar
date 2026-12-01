use std::collections::VecDeque;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;

use crate::gen_server::CallError;
use crate::process::mailbox::Mailbox;
use crate::process::table::{ProcessHandle, ProcessTable};
use crate::process::{ExitReason, ProcessId, SendError};
use crate::runtime::Runtime;

use super::types::{Action, EventType, GenStatem, TimeoutKind, TransitionResult};

/// Internal envelope for call messages, carrying the reply channel.
///
/// The `msg` field carries the typed call payload from [`GenStatemRef::call`].
/// The engine encodes it into the `rmpv::Value` event passed to
/// [`GenStatem::handle_event`] via [`GenStatem::encode_call`], then delivers the
/// typed `reply_tx` separately through [`EventType::Call`].
pub(crate) struct StatemCallEnvelope<S: GenStatem> {
    pub msg: S::Call,
    pub reply_tx: oneshot::Sender<S::Reply>,
}

/// Internal envelope for cast messages.
///
/// The `msg` field carries the typed cast payload from [`GenStatemRef::cast`],
/// encoded into the event payload via [`GenStatem::encode_cast`].
pub(crate) struct StatemCastEnvelope<S: GenStatem> {
    pub msg: S::Cast,
}

/// A handle to a running state machine, used by clients to send calls and casts.
pub struct GenStatemRef<S: GenStatem> {
    pid: ProcessId,
    call_tx: mpsc::Sender<StatemCallEnvelope<S>>,
    cast_tx: mpsc::UnboundedSender<StatemCastEnvelope<S>>,
}

// Manual Clone because derive requires S: Clone which we don't need.
impl<S: GenStatem> Clone for GenStatemRef<S> {
    fn clone(&self) -> Self {
        Self {
            pid: self.pid,
            call_tx: self.call_tx.clone(),
            cast_tx: self.cast_tx.clone(),
        }
    }
}

impl<S: GenStatem> GenStatemRef<S> {
    /// The PID of the state machine process.
    #[must_use]
    pub const fn pid(&self) -> ProcessId {
        self.pid
    }

    /// Send a synchronous call and wait for the reply.
    ///
    /// # Errors
    ///
    /// Returns [`CallError::ServerDead`] if the state machine has shut down, or
    /// [`CallError::Timeout`] if no reply arrives within the given duration.
    pub async fn call(&self, msg: S::Call, timeout: Duration) -> Result<S::Reply, CallError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        let envelope = StatemCallEnvelope { msg, reply_tx };
        self.call_tx
            .send(envelope)
            .await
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
    /// Returns [`SendError::ProcessDead`] if the state machine has shut down.
    pub fn cast(&self, msg: S::Cast) -> Result<(), SendError> {
        self.cast_tx
            .send(StatemCastEnvelope { msg })
            .map_err(|_| SendError::ProcessDead(self.pid))
    }
}

/// An event queued for processing by the engine.
///
/// Events may be postponed and replayed on state change.
struct QueuedEvent<Reply> {
    event_type: EventType<Reply>,
    payload: rmpv::Value,
    /// Whether this event can be postponed (only external events).
    postponable: bool,
}

/// A copy of a postponable Cast or Info event, kept while `handle_event`
/// consumes the original so that `Action::Postpone` can re-queue it.
struct Replay {
    info: bool,
    payload: rmpv::Value,
}

impl Replay {
    /// Re-queue the in-flight event behind the already postponed ones, if it
    /// can be postponed.
    fn postpone<Reply>(replay: &mut Option<Self>, postponed: &mut Vec<QueuedEvent<Reply>>) {
        if let Some(Self { info, payload }) = replay.take() {
            postponed.push(QueuedEvent {
                event_type: if info {
                    EventType::Info
                } else {
                    EventType::Cast
                },
                payload,
                postponable: true,
            });
        }
    }
}

/// Active timeout tracked by the engine.
struct ActiveTimeout {
    payload: rmpv::Value,
    sleep: Pin<Box<tokio::time::Sleep>>,
}

/// The armed generic (named) timeouts, driven by one timer set to the earliest
/// deadline.
///
/// The timer is re-targeted only when the set changes (arm, cancel, fire), so a
/// loop pass merely polls it, and the earliest entry is found by reference.
#[derive(Default)]
struct GenericTimeouts {
    /// Armed timeouts in arming order (re-arming a name keeps its slot); the
    /// order breaks ties between equal deadlines.
    entries: Vec<GenericTimeout>,
    /// Created on first arm and reused afterwards.
    timer: Option<Pin<Box<tokio::time::Sleep>>>,
}

struct GenericTimeout {
    name: String,
    deadline: Instant,
    payload: rmpv::Value,
}

impl GenericTimeouts {
    /// Arm the timeout `name` to fire after `duration`, replacing any timeout
    /// already armed under that name.
    fn arm(&mut self, name: String, duration: Duration, payload: rmpv::Value) {
        let deadline = deadline_after(duration);
        if let Some(entry) = self.entries.iter_mut().find(|e| e.name == name) {
            entry.deadline = deadline;
            entry.payload = payload;
        } else {
            self.entries.push(GenericTimeout {
                name,
                deadline,
                payload,
            });
        }
        self.retarget();
    }

    /// Cancel the timeout `name`, if armed.
    fn cancel(&mut self, name: &str) {
        if let Some(index) = self.entries.iter().position(|e| e.name == name) {
            self.entries.remove(index);
            self.retarget();
        }
    }

    /// Point the timer at the earliest armed deadline.
    fn retarget(&mut self) {
        let Some(deadline) = self.entries.iter().map(|e| e.deadline).min() else {
            return;
        };
        match &mut self.timer {
            Some(timer) if timer.deadline() == deadline => {}
            Some(timer) => timer.as_mut().reset(deadline),
            None => self.timer = Some(Box::pin(tokio::time::sleep_until(deadline))),
        }
    }

    /// Wait for the earliest timeout to fire, then disarm it and return its
    /// name and payload. Never resolves while no generic timeout is armed.
    async fn next_expired(&mut self) -> (String, rmpv::Value) {
        match &mut self.timer {
            Some(timer) if !self.entries.is_empty() => timer.as_mut().await,
            _ => return std::future::pending().await,
        }
        // The timer tracks the earliest deadline, so that entry is the one due.
        let index = self
            .entries
            .iter()
            .enumerate()
            .min_by_key(|(_, e)| e.deadline)
            .map(|(index, _)| index)
            .expect("entries is non-empty");
        let GenericTimeout { name, payload, .. } = self.entries.remove(index);
        self.retarget();
        (name, payload)
    }
}

/// The instant `duration` from now, saturating far in the future like
/// `tokio::time::sleep` does instead of overflowing.
fn deadline_after(duration: Duration) -> Instant {
    let now = Instant::now();
    now.checked_add(duration)
        .unwrap_or_else(|| now + Duration::from_hours(24 * 365 * 30))
}

/// Spawn a `GenStatem` as a process in the runtime.
///
/// Initializes the state machine and starts the event loop. Returns a typed
/// [`GenStatemRef`] for interacting with the state machine.
///
/// # Panics
///
/// Panics are caught by tokio at the task boundary; a panic in `init` or
/// `handle_event` will cause the state machine to stop without crashing
/// the runtime.
#[allow(clippy::too_many_lines, clippy::unused_async)]
pub async fn spawn_gen_statem<S: GenStatem>(
    runtime: Arc<Runtime>,
    statem: S,
) -> GenStatemRef<S> {
    let pid = runtime.table().allocate_pid();

    let (call_tx, mut call_rx) = mpsc::channel::<StatemCallEnvelope<S>>(64);
    let (cast_tx, mut cast_rx) = mpsc::unbounded_channel::<StatemCastEnvelope<S>>();

    // Mailbox-backed handle so the statem is routable / monitorable / nameable
    // through the process table. The mailbox receiver drives `EventType::Info`.
    let (mailbox_tx, mut mailbox_rx) = Mailbox::unbounded();
    runtime
        .table()
        .insert(pid, ProcessHandle::new(mailbox_tx));

    let table = Arc::clone(runtime.table());

    tokio::spawn(async move {
        // Panic isolation without a second task: whether the loop returns,
        // panics (tokio drops the future while unwinding) or is cancelled, the
        // guard runs the canonical death path. `cleanup_process` is what fires
        // monitor DOWN messages, unregisters names, and invokes exit hooks —
        // bypassing it on a panic would silently leak the process's identity
        // and hang any watcher.
        struct CleanupGuard {
            table: Arc<ProcessTable>,
            pid: ProcessId,
        }
        impl Drop for CleanupGuard {
            fn drop(&mut self) {
                self.table.cleanup_process(self.pid);
            }
        }
        let _guard = CleanupGuard { table, pid };

        let run = async move {
            // Initialize
            let Ok((mut current_state, mut data)) = statem.init().await else {
                return;
            };

            let (_, state_enter) = statem.callback_mode();

            // Timeout state
            let mut state_timeout: Option<ActiveTimeout> = None;
            let mut event_timeout: Option<ActiveTimeout> = None;
            let mut generic_timeouts = GenericTimeouts::default();

            // Postponed events queue (FIFO)
            let mut postponed: Vec<QueuedEvent<S::Reply>> = Vec::new();

            // Internal events queue (from NextEvent actions and enter events)
            let mut internal_queue: VecDeque<QueuedEvent<S::Reply>> = VecDeque::new();

            // Fire initial state enter if enabled
            if state_enter {
                internal_queue.push_back(QueuedEvent {
                    event_type: EventType::Enter {
                        old_state_name: format!("{current_state:?}"),
                    },
                    payload: rmpv::Value::Nil,
                    postponable: false,
                });
            }

            loop {
                // Process internal events first (enter events, NextEvent, replayed postponed)
                if let Some(event) = internal_queue.pop_front() {
                    if dispatch_event(
                        &statem,
                        event,
                        &mut current_state,
                        &mut data,
                        EventCtx {
                            state_timeout: &mut state_timeout,
                            event_timeout: &mut event_timeout,
                            generic_timeouts: &mut generic_timeouts,
                            postponed: &mut postponed,
                            internal_queue: &mut internal_queue,
                        },
                        state_enter,
                    )
                    .await
                    {
                        break;
                    }
                    continue;
                }

                // Build the next external/timeout event. We construct a full
                // QueuedEvent (carrying its EventType and payload) so that a
                // postponed event is replayed with its original type and content.
                //
                // Fairness: timeouts are checked first in the biased select only
                // when they are actually armed and ready. tokio's biased select
                // still polls each ready branch, but because external channels are
                // unbounded and timeouts pend until their deadline, a ready timeout
                // races fairly with pending external work rather than being
                // starved by the unconditional `event_timeout = None` reset (which
                // only runs once an external event is actually dequeued).
                let next_event: QueuedEvent<S::Reply> = tokio::select! {
                    biased;

                    () = wait_for_timeout(&mut state_timeout) => {
                        let payload = state_timeout.take()
                            .map_or(rmpv::Value::Nil, |t| t.payload);
                        QueuedEvent {
                            event_type: EventType::StateTimeout,
                            payload,
                            postponable: false,
                        }
                    }

                    () = wait_for_timeout(&mut event_timeout) => {
                        let payload = event_timeout.take()
                            .map_or(rmpv::Value::Nil, |t| t.payload);
                        QueuedEvent {
                            event_type: EventType::EventTimeout,
                            payload,
                            postponable: false,
                        }
                    }

                    name_payload = generic_timeouts.next_expired() => {
                        let (name, payload) = name_payload;
                        QueuedEvent {
                            event_type: EventType::Timeout(name),
                            payload,
                            postponable: false,
                        }
                    }

                    call = call_rx.recv() => {
                        let Some(envelope) = call else {
                            statem
                                .terminate(ExitReason::Normal, &current_state, &mut data)
                                .await;
                            break;
                        };
                        // Cancel event timeout on any external event.
                        event_timeout = None;
                        let payload = statem.encode_call(&envelope.msg);
                        QueuedEvent {
                            event_type: EventType::Call(envelope.reply_tx),
                            payload,
                            postponable: true,
                        }
                    }

                    cast = cast_rx.recv() => {
                        let Some(envelope) = cast else {
                            statem
                                .terminate(ExitReason::Normal, &current_state, &mut data)
                                .await;
                            break;
                        };
                        // Cancel event timeout on any external event.
                        event_timeout = None;
                        let payload = statem.encode_cast(&envelope.msg);
                        QueuedEvent {
                            event_type: EventType::Cast,
                            payload,
                            postponable: true,
                        }
                    }

                    msg = mailbox_rx.recv() => {
                        let Some(msg) = msg else {
                            statem
                                .terminate(ExitReason::Normal, &current_state, &mut data)
                                .await;
                            break;
                        };
                        // Cancel event timeout on any external event.
                        event_timeout = None;
                        QueuedEvent {
                            event_type: EventType::Info,
                            payload: msg.into_payload(),
                            postponable: true,
                        }
                    }
                };

                if dispatch_event(
                    &statem,
                    next_event,
                    &mut current_state,
                    &mut data,
                    EventCtx {
                        state_timeout: &mut state_timeout,
                        event_timeout: &mut event_timeout,
                        generic_timeouts: &mut generic_timeouts,
                        postponed: &mut postponed,
                        internal_queue: &mut internal_queue,
                    },
                    state_enter,
                )
                .await
                {
                    break;
                }
            }
        };
        run.await;
    });

    GenStatemRef {
        pid,
        call_tx,
        cast_tx,
    }
}

/// Wait for a timeout to fire. If no timeout is set, pends forever.
async fn wait_for_timeout(timeout: &mut Option<ActiveTimeout>) {
    match timeout {
        Some(t) => t.sleep.as_mut().await,
        None => std::future::pending::<()>().await,
    }
}

/// The event loop's mutable scratch state, bundled by reference so it can be
/// threaded through dispatch without an unwieldy argument list. The fields are
/// borrowed from separate loop locals (which the `select!` needs as disjoint
/// borrows) only at the dispatch call site.
struct EventCtx<'a, S: GenStatem> {
    state_timeout: &'a mut Option<ActiveTimeout>,
    event_timeout: &'a mut Option<ActiveTimeout>,
    generic_timeouts: &'a mut GenericTimeouts,
    postponed: &'a mut Vec<QueuedEvent<S::Reply>>,
    internal_queue: &'a mut VecDeque<QueuedEvent<S::Reply>>,
}

/// Dispatch a single `QueuedEvent` to `handle_event` and apply the result.
///
/// The event type and payload move into `handle_event`. `Action::Postpone` can
/// only re-queue a postponable Cast or Info event, so only those keep a copy of
/// the payload for replay: a Call is not re-queued (its reply channel went to
/// `handle_event`; dropped unanswered, the caller sees `ServerDead`), and
/// internal, timeout and enter events are not postponable.
///
/// Returns `true` if the state machine should stop.
async fn dispatch_event<S: GenStatem>(
    statem: &S,
    event: QueuedEvent<S::Reply>,
    current_state: &mut S::State,
    data: &mut S::Data,
    ctx: EventCtx<'_, S>,
    state_enter: bool,
) -> bool {
    let QueuedEvent {
        event_type,
        payload,
        postponable,
    } = event;

    let mut replay = match (&event_type, postponable) {
        (EventType::Cast, true) => Some(Replay {
            info: false,
            payload: payload.clone(),
        }),
        (EventType::Info, true) => Some(Replay {
            info: true,
            payload: payload.clone(),
        }),
        _ => None,
    };

    let result = statem
        .handle_event(event_type, payload, current_state, data)
        .await;

    handle_result(
        statem,
        result,
        current_state,
        data,
        ctx,
        state_enter,
        &mut replay,
    )
    .await
}

/// Handle the result of `handle_event`, applying transitions and actions.
///
/// `replay` holds the in-flight event's copy for `Action::Postpone`, or `None`
/// if the event cannot be postponed.
///
/// Returns `true` if the state machine should stop.
#[allow(clippy::too_many_lines)]
async fn handle_result<S: GenStatem>(
    statem: &S,
    result: TransitionResult<S::State, S::Data, S::Reply>,
    current_state: &mut S::State,
    data: &mut S::Data,
    ctx: EventCtx<'_, S>,
    state_enter: bool,
    replay: &mut Option<Replay>,
) -> bool {
    let EventCtx {
        state_timeout,
        event_timeout,
        generic_timeouts,
        postponed,
        internal_queue,
    } = ctx;

    match result {
        TransitionResult::NextState {
            state: new_state,
            data: new_data,
            actions,
        } => {
            let state_changed = *current_state != new_state;
            // Only a state-enter event needs the old state's name.
            let old_state_name =
                (state_changed && state_enter).then(|| format!("{current_state:?}"));
            *current_state = new_state;
            *data = new_data;

            // Clear the OLD state timeout BEFORE processing actions, so that a
            // StateTimeout armed by this transition survives. (Previously the
            // post-process unconditional `*state_timeout = None` wiped a timeout
            // armed during the same transition.)
            if state_changed {
                *state_timeout = None;
            }

            let should_postpone = process_actions(
                actions,
                state_timeout,
                event_timeout,
                generic_timeouts,
                internal_queue,
            );

            if should_postpone {
                Replay::postpone(replay, postponed);
            }

            if state_changed {
                // Replay postponed events, in FIFO order, ahead of the queued
                // internal events.
                while let Some(event) = postponed.pop() {
                    internal_queue.push_front(event);
                }

                // Fire state enter callback (at the front, before replayed events)
                if let Some(old_state_name) = old_state_name {
                    internal_queue.push_front(QueuedEvent {
                        event_type: EventType::Enter { old_state_name },
                        payload: rmpv::Value::Nil,
                        postponable: false,
                    });
                }
            }

            false
        }
        TransitionResult::KeepState {
            data: new_data,
            actions,
        } => {
            *data = new_data;

            let should_postpone = process_actions(
                actions,
                state_timeout,
                event_timeout,
                generic_timeouts,
                internal_queue,
            );

            if should_postpone {
                Replay::postpone(replay, postponed);
            }

            false
        }
        TransitionResult::KeepStateAndData { actions } => {
            let should_postpone = process_actions(
                actions,
                state_timeout,
                event_timeout,
                generic_timeouts,
                internal_queue,
            );

            if should_postpone {
                Replay::postpone(replay, postponed);
            }

            false
        }
        TransitionResult::Stop {
            reason,
            data: new_data,
        } => {
            *data = new_data;
            statem.terminate(reason, current_state, data).await;
            true
        }
        TransitionResult::StopAndReply {
            reason,
            data: new_data,
            replies,
        } => {
            *data = new_data;
            for (tx, reply) in replies {
                let _ = tx.send(reply);
            }
            statem.terminate(reason, current_state, data).await;
            true
        }
    }
}

/// Process actions from a transition result.
///
/// Returns `true` if an `Action::Postpone` was present. Note that the postpone
/// decision is applied by the caller (which owns the in-flight event).
fn process_actions<State, Reply>(
    actions: Vec<Action<State, Reply>>,
    state_timeout: &mut Option<ActiveTimeout>,
    event_timeout: &mut Option<ActiveTimeout>,
    generic_timeouts: &mut GenericTimeouts,
    internal_queue: &mut VecDeque<QueuedEvent<Reply>>,
) -> bool {
    let mut should_postpone = false;

    for action in actions {
        match action {
            Action::Reply(tx, reply) => {
                let _ = tx.send(reply);
            }
            Action::StateTimeout(duration, payload) => {
                *state_timeout = Some(ActiveTimeout {
                    payload,
                    sleep: Box::pin(tokio::time::sleep(duration)),
                });
            }
            Action::EventTimeout(duration, payload) => {
                *event_timeout = Some(ActiveTimeout {
                    payload,
                    sleep: Box::pin(tokio::time::sleep(duration)),
                });
            }
            Action::GenericTimeout(name, duration, payload) => {
                generic_timeouts.arm(name, duration, payload);
            }
            Action::CancelTimeout(kind) => match kind {
                TimeoutKind::State => {
                    *state_timeout = None;
                }
                TimeoutKind::Event => {
                    *event_timeout = None;
                }
                TimeoutKind::Generic(name) => {
                    generic_timeouts.cancel(&name);
                }
            },
            Action::Postpone => {
                should_postpone = true;
            }
            Action::NextEvent(payload) => {
                internal_queue.push_back(QueuedEvent {
                    event_type: EventType::Internal,
                    payload,
                    postponable: false,
                });
            }
            Action::Hibernate | Action::_Phantom(_) => {
                // No-op: tokio doesn't support hibernation
            }
        }
    }

    should_postpone
}
