use std::fmt;
use std::sync::Arc;

use tokio::task::AbortHandle;

use super::service::TimerState;

/// An opaque reference to a running timer. Can be used to cancel the timer.
///
/// Equivalent to Erlang's `TRef` returned by `:timer` functions.
#[derive(Clone)]
pub struct TimerRef {
    inner: Inner,
}

#[derive(Clone)]
enum Inner {
    /// A timer running as a task of its own.
    Task(AbortHandle),
    /// A message timer held by the runtime's timer service.
    Scheduled(Arc<TimerState>),
}

impl TimerRef {
    pub(crate) const fn new(abort_handle: AbortHandle) -> Self {
        Self {
            inner: Inner::Task(abort_handle),
        }
    }

    pub(crate) const fn scheduled(state: Arc<TimerState>) -> Self {
        Self {
            inner: Inner::Scheduled(state),
        }
    }

    /// Cancel this timer. If the timer has already fired or been cancelled,
    /// this is a no-op.
    pub fn cancel(&self) {
        match &self.inner {
            Inner::Task(abort_handle) => abort_handle.abort(),
            Inner::Scheduled(state) => state.cancel(),
        }
    }

    /// Returns true once the timer has finished (fired or been cancelled).
    #[must_use]
    pub fn is_finished(&self) -> bool {
        match &self.inner {
            Inner::Task(abort_handle) => abort_handle.is_finished(),
            Inner::Scheduled(state) => state.is_finished(),
        }
    }
}

impl fmt::Debug for TimerRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TimerRef")
            .field("finished", &self.is_finished())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn timer_ref_cancel_is_idempotent() {
        let handle = tokio::spawn(async {
            tokio::time::sleep(std::time::Duration::from_secs(60)).await;
        });
        let timer = TimerRef::new(handle.abort_handle());
        timer.cancel();
        timer.cancel(); // should not panic
        // Allow the runtime to process the abort
        tokio::task::yield_now().await;
        assert!(timer.is_finished());
    }

    #[tokio::test]
    async fn timer_ref_debug_format() {
        let handle = tokio::spawn(async {});
        let timer = TimerRef::new(handle.abort_handle());
        tokio::task::yield_now().await;
        let debug = format!("{timer:?}");
        assert!(debug.contains("TimerRef"));
    }

    #[tokio::test]
    async fn timer_ref_clone_shares_handle() {
        let handle = tokio::spawn(async {
            tokio::time::sleep(std::time::Duration::from_secs(60)).await;
        });
        let timer1 = TimerRef::new(handle.abort_handle());
        let timer2 = timer1.clone();
        timer1.cancel();
        tokio::task::yield_now().await;
        assert!(timer2.is_finished());
    }
}
