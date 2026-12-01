use std::future::poll_fn;
use std::pin::pin;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use tokio::sync::mpsc;

use crate::process::{Message, SendError};

/// Lock a mutex, recovering the guard if a previous holder panicked.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Take an item that is already queued, without waiting.
///
/// Polls with a no-op waker. Unlike tokio's `try_recv`, it never parks the
/// thread on a send still in progress: that item is left for a later
/// receive, as if not yet sent. A poll refused by tokio's coop budget is
/// retried outside it, so a spent budget cannot hide a queued item.
fn take_queued<T>(mut poll: impl FnMut(&mut Context<'_>) -> Poll<Option<T>>) -> Option<T> {
    let mut cx = Context::from_waker(Waker::noop());
    if let Poll::Ready(item) = poll(&mut cx) {
        return item;
    }
    let mut retry = pin!(tokio::task::coop::unconstrained(poll_fn(poll)));
    match retry.as_mut().poll(&mut cx) {
        Poll::Ready(item) => item,
        Poll::Pending => None,
    }
}

/// Contents of an unbounded mailbox before its channel is in use.
#[derive(Default)]
struct LazySlots {
    /// The first message, held inline so a mailbox that only ever receives
    /// one message never allocates a channel.
    first: Option<Message>,
    /// Channel sender that each `MailboxTx` clones and caches. Released when
    /// the last `MailboxTx` drops, so the channel closes.
    sender: Option<mpsc::UnboundedSender<Message>>,
    /// Channel receiver waiting to be claimed by the `MailboxRx`.
    receiver: Option<mpsc::UnboundedReceiver<Message>>,
    /// `MailboxRx` task waiting for a message before claiming the channel.
    waker: Option<Waker>,
}

/// State shared by the sender and receiver halves of an unbounded mailbox.
///
/// Until the second message, this allocation is the whole mailbox: the
/// first message is stored inline, and only a second message creates the
/// tokio channel (and its first 32-slot block). Once a sender has cached the
/// channel sender and the receiver has claimed the channel, sends and
/// receives go straight to tokio.
///
/// `senders` is a `u32` and `first_sent` lives outside `slots` to keep this
/// allocation (with its `Arc` header) at 120 bytes, glibc's fastbin limit:
/// exiting processes free it on another thread, and a larger chunk
/// measurably slows spawn and exit.
struct LazyShared {
    slots: Mutex<LazySlots>,
    /// Number of live `MailboxTx` handles.
    senders: AtomicU32,
    /// Cleared, under the `slots` lock, when the `MailboxRx` drops.
    receiver_alive: AtomicBool,
    /// Whether `slots` may hold a message or channel for the receiver, so
    /// `try_recv` on an empty mailbox can skip the lock.
    pending: AtomicBool,
    /// Set by the first send; only accessed under the `slots` lock. Later
    /// messages go through the channel, which the receiver drains only
    /// after `slots.first`.
    first_sent: AtomicBool,
}

/// Sender half of a lazily-allocated unbounded mailbox.
struct LazyTx {
    shared: Arc<LazyShared>,
    sender: OnceLock<mpsc::UnboundedSender<Message>>,
}

impl LazyTx {
    const fn new(shared: Arc<LazyShared>) -> Self {
        Self {
            shared,
            sender: OnceLock::new(),
        }
    }

    fn send(&self, msg: Message) -> Result<(), SendError> {
        let from = msg.from();
        match self.sender.get() {
            Some(sender) => sender.send(msg).map_err(|_| SendError::ProcessDead(from)),
            None => self.send_uncached(msg),
        }
    }

    /// Send without a cached channel sender: store the mailbox's first
    /// message inline, or send through the channel, creating it for the
    /// second message.
    fn send_uncached(&self, msg: Message) -> Result<(), SendError> {
        let from = msg.from();
        let shared = &*self.shared;
        let mut slots = lock(&shared.slots);
        if !shared.receiver_alive.load(Ordering::Relaxed) {
            return Err(SendError::ProcessDead(from));
        }
        let (sender, waker) = if let Some(sender) = &slots.sender {
            (sender.clone(), None)
        } else if shared.first_sent.load(Ordering::Relaxed) {
            let (sender, receiver) = mpsc::unbounded_channel();
            slots.sender = Some(sender.clone());
            slots.receiver = Some(receiver);
            shared.pending.store(true, Ordering::Release);
            (sender, slots.waker.take())
        } else {
            slots.first = Some(msg);
            shared.first_sent.store(true, Ordering::Relaxed);
            shared.pending.store(true, Ordering::Release);
            let waker = slots.waker.take();
            drop(slots);
            if let Some(waker) = waker {
                waker.wake();
            }
            return Ok(());
        };
        drop(slots);
        let result = self
            .sender
            .get_or_init(|| sender)
            .send(msg)
            .map_err(|_| SendError::ProcessDead(from));
        if let Some(waker) = waker {
            waker.wake();
        }
        result
    }
}

impl Drop for LazyTx {
    fn drop(&mut self) {
        if self.shared.senders.fetch_sub(1, Ordering::AcqRel) == 1
            && self.shared.receiver_alive.load(Ordering::Relaxed)
        {
            // Last sender while the receiver lives: release the shared sender
            // so the channel closes, and wake a receiver still waiting for it.
            let (sender, waker) = {
                let mut slots = lock(&self.shared.slots);
                (slots.sender.take(), slots.waker.take())
            };
            drop(sender);
            if let Some(waker) = waker {
                waker.wake();
            }
        }
    }
}

impl Clone for LazyTx {
    fn clone(&self) -> Self {
        // Like `Arc`, abort rather than wrap: a wrapped count would close the
        // mailbox while senders remain.
        if self.shared.senders.fetch_add(1, Ordering::Relaxed) == u32::MAX {
            std::process::abort();
        }
        Self::new(Arc::clone(&self.shared))
    }
}

/// Inner sender type that handles both bounded and unbounded channels.
enum TxInner {
    Lazy(LazyTx),
    Bounded(mpsc::Sender<Message>),
}

/// Sender half of a mailbox channel.
///
/// Wraps a bounded tokio mpsc sender or a lazily created unbounded one.
/// Implements `Clone` so multiple producers can send to the same mailbox.
#[derive(Clone)]
pub struct MailboxTx {
    inner: TxInner,
}

impl Clone for TxInner {
    fn clone(&self) -> Self {
        match self {
            Self::Lazy(tx) => Self::Lazy(tx.clone()),
            Self::Bounded(tx) => Self::Bounded(tx.clone()),
        }
    }
}

/// Receiver half of a lazily-allocated unbounded mailbox.
struct LazyRx {
    shared: Arc<LazyShared>,
    receiver: Option<mpsc::UnboundedReceiver<Message>>,
}

impl LazyRx {
    fn try_recv(&mut self) -> Option<Message> {
        // Cheap checks first: an idle mailbox costs one load, and an empty
        // channel leaves every waker registration alone.
        let nothing_queued = match &self.receiver {
            Some(receiver) => receiver.is_empty(),
            None => !self.shared.pending.load(Ordering::Acquire),
        };
        if nothing_queued {
            return None;
        }
        // Going through `poll_recv` keeps tokio's receive routine at a single
        // call site; a second one stopped it being inlined into `recv`.
        take_queued(|cx| self.poll_recv(cx))
    }

    fn poll_recv(&mut self, cx: &mut Context<'_>) -> Poll<Option<Message>> {
        let Self { shared, receiver } = self;
        if receiver.is_none() {
            let mut slots = lock(&shared.slots);
            if let Some(msg) = slots.first.take() {
                shared
                    .pending
                    .store(slots.receiver.is_some(), Ordering::Relaxed);
                return Poll::Ready(Some(msg));
            }
            *receiver = slots.receiver.take();
            if receiver.is_none() {
                if shared.senders.load(Ordering::Acquire) == 0 {
                    return Poll::Ready(None);
                }
                if slots
                    .waker
                    .as_ref()
                    .is_some_and(|waker| waker.will_wake(cx.waker()))
                {
                    return Poll::Pending;
                }
                let stale = slots.waker.replace(cx.waker().clone());
                // Dropped after unlocking: a waker's destructor may run
                // arbitrary code.
                drop(slots);
                drop(stale);
                return Poll::Pending;
            }
        }
        receiver
            .as_mut()
            .map_or(Poll::Ready(None), |receiver| receiver.poll_recv(cx))
    }
}

impl Drop for LazyRx {
    fn drop(&mut self) {
        // Cleared under the lock: a concurrent send either sees the receiver
        // gone or leaves a message or channel that is released here. All of
        // it is dropped after unlocking.
        let released = {
            let mut slots = lock(&self.shared.slots);
            self.shared.receiver_alive.store(false, Ordering::Relaxed);
            (
                slots.first.take(),
                slots.receiver.take(),
                slots.waker.take(),
            )
        };
        drop(released);
    }
}

/// Inner receiver type that handles both bounded and unbounded channels.
enum RxInner {
    Lazy(LazyRx),
    Bounded(mpsc::Receiver<Message>),
}

/// Receiver half of a mailbox channel.
///
/// Provides `recv()` for blocking receive and `recv_timeout()` for
/// time-limited receive operations.
pub struct MailboxRx {
    inner: RxInner,
}

/// Factory for creating mailbox channel pairs.
pub struct Mailbox;

impl Mailbox {
    /// Create an unbounded mailbox channel pair.
    ///
    /// The sender will never block or fail due to capacity constraints.
    /// Messages are only lost if the receiver is dropped.
    ///
    /// An idle mailbox costs one small allocation: the first message is
    /// stored inline, and the underlying channel is only allocated when a
    /// second message is sent.
    #[must_use]
    pub fn unbounded() -> (MailboxTx, MailboxRx) {
        let shared = Arc::new(LazyShared {
            slots: Mutex::default(),
            senders: AtomicU32::new(1),
            receiver_alive: AtomicBool::new(true),
            pending: AtomicBool::new(false),
            first_sent: AtomicBool::new(false),
        });
        (
            MailboxTx {
                inner: TxInner::Lazy(LazyTx::new(Arc::clone(&shared))),
            },
            MailboxRx {
                inner: RxInner::Lazy(LazyRx {
                    shared,
                    receiver: None,
                }),
            },
        )
    }

    /// Create a bounded mailbox channel pair with the given capacity.
    ///
    /// When the mailbox is full, `try_send` will return `SendError::MailboxFull`
    /// and `send` will also return an error for bounded channels at capacity.
    #[must_use]
    pub fn bounded(capacity: usize) -> (MailboxTx, MailboxRx) {
        let (tx, rx) = mpsc::channel(capacity);
        (
            MailboxTx {
                inner: TxInner::Bounded(tx),
            },
            MailboxRx {
                inner: RxInner::Bounded(rx),
            },
        )
    }
}

impl MailboxTx {
    /// Send a message to the mailbox.
    ///
    /// For unbounded channels, this only fails if the receiver has been dropped
    /// (returns `SendError::ProcessDead`).
    ///
    /// For bounded channels, this uses `try_send` semantics: if the channel is
    /// full, returns `SendError::MailboxFull`; if the receiver is dropped,
    /// returns `SendError::ProcessDead`.
    ///
    /// # Errors
    ///
    /// Returns `SendError::ProcessDead` if the receiver has been dropped, or
    /// `SendError::MailboxFull` if the bounded channel is at capacity.
    pub fn send(&self, msg: Message) -> Result<(), SendError> {
        match &self.inner {
            TxInner::Lazy(tx) => tx.send(msg),
            TxInner::Bounded(tx) => {
                let from = msg.from();
                tx.try_send(msg).map_err(|e| match e {
                    mpsc::error::TrySendError::Full(_) => SendError::MailboxFull(from),
                    mpsc::error::TrySendError::Closed(_) => SendError::ProcessDead(from),
                })
            }
        }
    }

    /// Try to send a message without blocking.
    ///
    /// For unbounded channels, behaves the same as `send`.
    /// For bounded channels, returns `SendError::MailboxFull` if the channel
    /// is at capacity.
    ///
    /// # Errors
    ///
    /// Returns `SendError::ProcessDead` if the receiver has been dropped, or
    /// `SendError::MailboxFull` if the bounded channel is at capacity.
    pub fn try_send(&self, msg: Message) -> Result<(), SendError> {
        match &self.inner {
            TxInner::Lazy(tx) => tx.send(msg),
            TxInner::Bounded(tx) => {
                let from = msg.from();
                tx.try_send(msg).map_err(|e| match e {
                    mpsc::error::TrySendError::Full(_) => SendError::MailboxFull(from),
                    mpsc::error::TrySendError::Closed(_) => SendError::ProcessDead(from),
                })
            }
        }
    }
}

impl MailboxRx {
    /// Try to receive a message without blocking.
    ///
    /// Returns `Some(message)` if one is immediately available, or `None` if
    /// the mailbox is empty or closed. Never blocks the thread: a message
    /// whose send is still in progress is left for a later receive, as if not
    /// yet sent.
    ///
    /// In that in-progress case it may also replace the wake-up registration
    /// left by an earlier, since dropped, `recv` poll with a no-op one. A later
    /// `recv().await` registers its own waker, so awaiting `recv` afterwards
    /// misses nothing.
    pub fn try_recv(&mut self) -> Option<Message> {
        match &mut self.inner {
            RxInner::Lazy(rx) => rx.try_recv(),
            RxInner::Bounded(rx) => {
                if rx.is_empty() {
                    return None;
                }
                take_queued(|cx| rx.poll_recv(cx))
            }
        }
    }

    /// Receive a message from the mailbox.
    ///
    /// Returns `None` if all senders have been dropped (channel is closed).
    pub async fn recv(&mut self) -> Option<Message> {
        match &mut self.inner {
            RxInner::Lazy(rx) => poll_fn(|cx| rx.poll_recv(cx)).await,
            RxInner::Bounded(rx) => rx.recv().await,
        }
    }

    /// Receive a message with a timeout.
    ///
    /// Returns `Some(message)` if a message arrives within the given duration,
    /// or `None` if the timeout expires or the channel is closed.
    pub async fn recv_timeout(&mut self, duration: Duration) -> Option<Message> {
        tokio::time::timeout(duration, self.recv())
            .await
            .ok()
            .flatten()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::process::ProcessId;

    #[tokio::test]
    async fn unbounded_send_receive() {
        let (tx, mut rx) = Mailbox::unbounded();
        let msg = Message::new(ProcessId::new(1, 1), rmpv::Value::Nil);
        tx.send(msg).unwrap();
        let received = rx.recv().await.unwrap();
        assert_eq!(received.from(), ProcessId::new(1, 1));
    }

    #[tokio::test]
    async fn bounded_capacity_respected() {
        let (tx, _rx) = Mailbox::bounded(1);
        let msg1 = Message::new(ProcessId::new(1, 1), rmpv::Value::Nil);
        let msg2 = Message::new(ProcessId::new(1, 2), rmpv::Value::Nil);
        tx.send(msg1).unwrap();
        assert!(tx.try_send(msg2).is_err());
    }

    #[tokio::test]
    async fn recv_timeout_expires() {
        let (_tx, mut rx) = Mailbox::unbounded();
        let result = rx.recv_timeout(std::time::Duration::from_millis(10)).await;
        assert!(result.is_none());
    }

    #[tokio::test]
    async fn recv_timeout_receives_in_time() {
        let (tx, mut rx) = Mailbox::unbounded();
        let msg = Message::new(ProcessId::new(1, 1), rmpv::Value::Nil);
        tx.send(msg).unwrap();
        let result = rx.recv_timeout(std::time::Duration::from_millis(100)).await;
        assert!(result.is_some());
    }

    #[tokio::test]
    async fn multiple_messages_fifo() {
        let (tx, mut rx) = Mailbox::unbounded();
        for i in 0..5u64 {
            tx.send(Message::new(
                ProcessId::new(1, i),
                rmpv::Value::Integer(i.into()),
            ))
            .unwrap();
        }
        for i in 0..5u64 {
            let msg = rx.recv().await.unwrap();
            assert_eq!(msg.from().local_id(), i);
        }
    }

    #[tokio::test]
    async fn dropped_sender_closes_receiver() {
        let (tx, mut rx) = Mailbox::unbounded();
        drop(tx);
        assert!(rx.recv().await.is_none());
    }

    #[tokio::test]
    async fn bounded_send_after_drain() {
        let (tx, mut rx) = Mailbox::bounded(1);
        let msg1 = Message::new(ProcessId::new(1, 1), rmpv::Value::Nil);
        tx.send(msg1).unwrap();
        rx.recv().await.unwrap();
        let msg2 = Message::new(ProcessId::new(1, 2), rmpv::Value::Nil);
        assert!(tx.send(msg2).is_ok());
    }

    #[tokio::test]
    async fn send_to_closed_receiver_returns_error() {
        let (tx, rx) = Mailbox::unbounded();
        drop(rx);
        let msg = Message::new(ProcessId::new(1, 1), rmpv::Value::Nil);
        assert!(tx.send(msg).is_err());
    }

    #[tokio::test]
    async fn recv_timeout_zero_duration() {
        let (_tx, mut rx) = Mailbox::unbounded();
        let result = rx.recv_timeout(std::time::Duration::ZERO).await;
        assert!(result.is_none());
    }

    #[tokio::test]
    async fn large_message_throughput() {
        let (tx, mut rx) = Mailbox::unbounded();
        let count = 10_000;
        for i in 0..count {
            tx.send(Message::new(
                ProcessId::new(1, 1),
                rmpv::Value::Integer(i.into()),
            ))
            .unwrap();
        }
        for _ in 0..count {
            rx.recv().await.unwrap();
        }
    }

    #[tokio::test]
    async fn concurrent_senders() {
        let (tx, mut rx) = Mailbox::unbounded();
        let mut handles = Vec::new();
        for i in 0..10u64 {
            let tx = tx.clone();
            handles.push(tokio::spawn(async move {
                tx.send(Message::new(
                    ProcessId::new(1, i),
                    rmpv::Value::Integer(i.into()),
                ))
                .unwrap();
            }));
        }
        for h in handles {
            h.await.unwrap();
        }
        let mut received = 0;
        while rx
            .recv_timeout(std::time::Duration::from_millis(100))
            .await
            .is_some()
        {
            received += 1;
        }
        assert_eq!(received, 10);
    }

    #[tokio::test]
    async fn bounded_try_send_full_returns_mailbox_full() {
        let (tx, _rx) = Mailbox::bounded(1);
        tx.send(Message::new(ProcessId::new(1, 1), rmpv::Value::Nil))
            .unwrap();
        let result = tx.try_send(Message::new(ProcessId::new(1, 2), rmpv::Value::Nil));
        match result {
            Err(SendError::MailboxFull(_)) => {}
            other => panic!("expected MailboxFull, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn pending_recv_wakes_on_first_send() {
        let (tx, mut rx) = Mailbox::unbounded();
        let waiter = tokio::spawn(async move { rx.recv().await.map(|m| m.from()) });
        // Let the waiter park before the first send creates the channel.
        tokio::task::yield_now().await;
        tx.send(Message::new(ProcessId::new(1, 7), rmpv::Value::Nil))
            .unwrap();
        let from = tokio::time::timeout(Duration::from_secs(1), waiter)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(from, Some(ProcessId::new(1, 7)));
    }

    #[tokio::test]
    async fn pending_recv_returns_none_when_last_sender_drops() {
        let (tx, mut rx) = Mailbox::unbounded();
        let tx2 = tx.clone();
        let waiter = tokio::spawn(async move { rx.recv().await.is_none() });
        tokio::task::yield_now().await;
        drop(tx);
        drop(tx2);
        let closed = tokio::time::timeout(Duration::from_secs(1), waiter)
            .await
            .unwrap()
            .unwrap();
        assert!(closed);
    }

    #[tokio::test]
    async fn recv_after_timed_out_wait_gets_later_message() {
        let (tx, mut rx) = Mailbox::unbounded();
        assert!(rx.recv_timeout(Duration::from_millis(10)).await.is_none());
        tx.send(Message::new(ProcessId::new(1, 1), rmpv::Value::Nil))
            .unwrap();
        assert!(rx.recv_timeout(Duration::from_millis(100)).await.is_some());
    }

    #[tokio::test]
    async fn send_fails_after_receiver_dropped_with_unread_messages() {
        let (tx, rx) = Mailbox::unbounded();
        tx.send(Message::new(ProcessId::new(1, 1), rmpv::Value::Nil))
            .unwrap();
        drop(rx);
        let result = tx.send(Message::new(ProcessId::new(1, 1), rmpv::Value::Nil));
        assert!(matches!(result, Err(SendError::ProcessDead(_))));
    }

    #[test]
    fn try_recv_keeps_fifo_across_inline_and_channel_messages() {
        let (tx, mut rx) = Mailbox::unbounded();
        let other = tx.clone();
        for i in 0..3u64 {
            tx.send(Message::new(ProcessId::new(1, i), rmpv::Value::Nil))
                .unwrap();
        }
        assert_eq!(rx.try_recv().unwrap().from().local_id(), 0);
        other
            .send(Message::new(ProcessId::new(1, 3), rmpv::Value::Nil))
            .unwrap();
        for i in 1..4u64 {
            assert_eq!(rx.try_recv().unwrap().from().local_id(), i);
        }
        assert!(rx.try_recv().is_none());
    }

    #[tokio::test]
    async fn recv_drains_messages_after_last_sender_drops() {
        for sent in 1..=3u64 {
            let (tx, mut rx) = Mailbox::unbounded();
            for i in 0..sent {
                tx.send(Message::new(ProcessId::new(1, i), rmpv::Value::Nil))
                    .unwrap();
            }
            drop(tx);
            for i in 0..sent {
                assert_eq!(rx.recv().await.unwrap().from().local_id(), i);
            }
            assert!(rx.recv().await.is_none());
        }
    }
}
