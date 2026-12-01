use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use tokio::sync::oneshot;

use crate::process::{ExitReason, Message, ProcessId, SendError};
use crate::router::MessageRouter;

/// Errors returned by `GenServerRef::call`.
#[derive(Debug, thiserror::Error)]
pub enum CallError {
    #[error("call timeout: server did not respond in time")]
    Timeout,
    #[error("server dead: channel closed")]
    ServerDead,
}

/// Context available to `GenServer` callbacks.
/// Provides access to the server's PID, message routing, and continue signaling.
pub struct GenServerContext {
    pid: ProcessId,
    router: Option<Arc<dyn MessageRouter>>,
    /// Payloads queued by `continue_with`. Callbacks only reach the context by
    /// reference while the engine awaits them, so the engine drains this queue
    /// directly instead of owning a per-server channel.
    continues: Mutex<VecDeque<rmpv::Value>>,
    /// Set while `continues` is non-empty, so the engine skips the lock on
    /// every message.
    has_continue: AtomicBool,
}

impl GenServerContext {
    /// Create the context the engine hands to callbacks.
    pub(crate) const fn with_router(pid: ProcessId, router: Arc<dyn MessageRouter>) -> Self {
        Self::build(pid, Some(router))
    }

    const fn build(pid: ProcessId, router: Option<Arc<dyn MessageRouter>>) -> Self {
        Self {
            pid,
            router,
            continues: Mutex::new(VecDeque::new()),
            has_continue: AtomicBool::new(false),
        }
    }

    /// Return this server's PID.
    #[must_use]
    pub const fn self_pid(&self) -> ProcessId {
        self.pid
    }

    /// Send a raw message to another process.
    ///
    /// # Errors
    ///
    /// Returns `SendError::ProcessDead` if no router is configured or the
    /// destination process is not reachable.
    pub fn send(&self, dest: ProcessId, payload: rmpv::Value) -> Result<(), SendError> {
        self.router
            .as_ref()
            .map_or(Err(SendError::ProcessDead(dest)), |router| {
                router.route(self.pid, dest, payload)
            })
    }

    /// Enqueue a continue message to be processed before the next mailbox message.
    ///
    /// This is the Rust equivalent of returning `{:noreply, state, {:continue, term}}`
    /// in Elixir's `GenServer`. The continue message will be passed to `handle_continue`.
    pub fn continue_with(&self, payload: rmpv::Value) {
        self.continues
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push_back(payload);
        // Set after the push: a stale `true` is harmless, and only
        // `take_continue` clears the flag, under the lock.
        self.has_continue.store(true, Ordering::Release);
    }

    /// Whether a continue is waiting to run.
    pub(crate) fn has_continue(&self) -> bool {
        self.has_continue.load(Ordering::Acquire)
    }

    /// Take the oldest queued continue, if any.
    pub(crate) fn take_continue(&self) -> Option<rmpv::Value> {
        if !self.has_continue() {
            return None;
        }
        let mut continues = self
            .continues
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let payload = continues.pop_front();
        self.has_continue
            .store(!continues.is_empty(), Ordering::Release);
        drop(continues);
        payload
    }

    /// Send a message to `dest` after `delay`. Convenience wrapper around [`crate::timer::send_after`].
    #[must_use]
    pub fn send_after(
        &self,
        dest: ProcessId,
        payload: rmpv::Value,
        delay: std::time::Duration,
    ) -> Option<crate::timer::TimerRef> {
        let router = self.router.as_ref()?.clone();
        Some(crate::timer::send_after(router, self.pid, dest, payload, delay))
    }

    /// Send a message to self after `delay`.
    #[must_use]
    pub fn send_after_self(
        &self,
        payload: rmpv::Value,
        delay: std::time::Duration,
    ) -> Option<crate::timer::TimerRef> {
        self.send_after(self.pid, payload, delay)
    }

    /// Send a message to `dest` at regular intervals.
    #[must_use]
    pub fn send_interval(
        &self,
        dest: ProcessId,
        payload: rmpv::Value,
        interval: std::time::Duration,
    ) -> Option<crate::timer::TimerRef> {
        let router = self.router.as_ref()?.clone();
        Some(crate::timer::send_interval(
            router, self.pid, dest, payload, interval,
        ))
    }
}

#[cfg(test)]
impl GenServerContext {
    /// Create a new context (used in tests).
    pub(crate) const fn new(pid: ProcessId) -> Self {
        Self::build(pid, None)
    }
}

/// The `GenServer` trait. Implement this for your server's logic.
///
/// Associated types define the message protocol:
/// - `State`: server state, mutated by callbacks
/// - `Call`: synchronous request message (gets a Reply)
/// - `Cast`: asynchronous fire-and-forget message
/// - `Reply`: response to a Call
#[async_trait::async_trait]
pub trait GenServer: Send + Sync + 'static {
    type State: Send + 'static;
    type Call: Send + 'static;
    type Cast: Send + 'static;
    type Reply: Send + 'static;

    /// Initialize server state. Called once at startup.
    async fn init(&self, ctx: &GenServerContext) -> Result<Self::State, String>;

    /// Handle a synchronous call. Must return a reply.
    ///
    /// Not called for a call whose caller gave up (timed out or dropped the
    /// call) before the server reached it.
    async fn handle_call(
        &self,
        msg: Self::Call,
        from: ProcessId,
        state: &mut Self::State,
        ctx: &GenServerContext,
    ) -> Self::Reply;

    /// Handle an asynchronous cast (fire-and-forget).
    async fn handle_cast(
        &self,
        msg: Self::Cast,
        state: &mut Self::State,
        ctx: &GenServerContext,
    );

    /// Handle a raw info message from the standard mailbox.
    /// Default: ignores the message.
    #[allow(clippy::unused_async)]
    async fn handle_info(
        &self,
        _msg: Message,
        _state: &mut Self::State,
        _ctx: &GenServerContext,
    ) {
    }

    /// Handle a continue message. Called when `ctx.continue_with(payload)` was
    /// invoked during `init`, `handle_call`, `handle_cast`, `handle_info`, or
    /// a previous `handle_continue`.
    ///
    /// Continue messages are processed before the next message from the mailbox,
    /// allowing deferred initialization or multi-step processing without blocking
    /// the caller.
    ///
    /// Equivalent to Elixir's `handle_continue/2`.
    /// Default: ignores the message.
    #[allow(clippy::unused_async)]
    async fn handle_continue(
        &self,
        _msg: rmpv::Value,
        _state: &mut Self::State,
        _ctx: &GenServerContext,
    ) {
    }

    /// Called when the server is shutting down.
    #[allow(clippy::unused_async)]
    async fn terminate(&self, _reason: ExitReason, _state: &mut Self::State) {}
}

/// Internal envelope for call messages, carrying the reply channel.
pub(crate) struct CallEnvelope<S: GenServer> {
    pub msg: S::Call,
    pub from: ProcessId,
    pub reply_tx: oneshot::Sender<S::Reply>,
}

/// What clients put on a server's single request channel. Calls and casts
/// share it, so a call never overtakes a cast sent before it.
pub(crate) enum Envelope<S: GenServer> {
    Call(CallEnvelope<S>),
    Cast(S::Cast),
    /// Wakes an idle engine to run queued sys commands.
    Sys,
}
