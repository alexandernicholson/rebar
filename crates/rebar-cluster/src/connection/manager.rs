use std::collections::HashMap;
use std::future::poll_fn;
use std::net::SocketAddr;
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;

use crate::protocol::Frame;
use crate::transport::{TransportConnection, TransportError};

/// Timeout for a single transport connect attempt.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a routed frame waits for an idle peer's writer to confirm the
/// write before it is reported as accepted-but-queued. A peer that stops
/// draining its socket then only stalls the caller for this long once: the
/// writer stays busy, so subsequent routes enqueue without waiting.
const ROUTE_ACK_TIMEOUT: Duration = Duration::from_millis(10);
/// How long a route waits for queue capacity while the peer's writer is merely
/// busy. Once this times out the peer is marked stalled and later routes fail
/// fast with `Backlogged` until the writer completes another batch.
const ENQUEUE_TIMEOUT: Duration = Duration::from_millis(10);
/// Upper bound on the polite close handshake before the writer is aborted.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(5);
/// Frames buffered per peer before routing reports backpressure.
const PEER_QUEUE_CAPACITY: usize = 256;
/// Frames coalesced into one `send_batch` call by a peer writer.
const PEER_BATCH_SIZE: usize = 64;

/// Errors from the `ConnectionManager`.
///
/// Non-exhaustive: match with a wildcard arm. New error kinds can be added
/// without a breaking release (for example [`Self::Backlogged`], added for
/// per-peer backpressure).
#[non_exhaustive]
#[derive(Debug, thiserror::Error)]
pub enum ConnectionError {
    #[error("transport error: {0}")]
    Transport(#[from] crate::transport::TransportError),
    #[error("unknown node: {0}")]
    UnknownNode(u64),
    #[error("already connected to node: {0}")]
    AlreadyConnected(u64),
    #[error("gave up reconnecting to node: {0}")]
    GaveUp(u64),
    /// The peer's bounded outbound queue is full: the peer is connected but
    /// not draining fast enough. Backpressure is per peer, so other peers are
    /// unaffected. The frame was not accepted.
    #[error("outbound queue full for node: {0}")]
    Backlogged(u64),
}

/// Events emitted by the `ConnectionManager`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectionEvent {
    /// A node has gone down (connection lost).
    NodeDown(u64),
    /// A reconnect attempt is being triggered for the given node.
    ReconnectTriggered(u64),
    /// The manager has exhausted its reconnect budget for the node and reaped
    /// its bookkeeping; no further automatic reconnects will be attempted.
    ReconnectGaveUp(u64),
}

/// Computes exponential backoff delay for reconnection attempts.
///
/// Formula: `min(base_delay * 2^attempt, max_delay)`
#[derive(Debug, Clone)]
pub struct ReconnectPolicy {
    pub base_delay: Duration,
    pub max_delay: Duration,
    /// Maximum number of failed reconnect attempts before the manager gives up
    /// on a node and reaps its bookkeeping (address + attempt counter). This
    /// bounds the growth of the per-node maps for nodes that never come back.
    pub max_attempts: u32,
}

impl Default for ReconnectPolicy {
    fn default() -> Self {
        Self {
            base_delay: Duration::from_secs(1),
            max_delay: Duration::from_secs(30),
            max_attempts: 10,
        }
    }
}

impl ReconnectPolicy {
    /// Compute the backoff delay for the given attempt number (0-indexed).
    #[must_use]
    pub fn backoff_delay(&self, attempt: u32) -> Duration {
        let multiplier = 2u64.saturating_pow(attempt);
        let multiplier = u32::try_from(multiplier).unwrap_or(u32::MAX);
        let delay = self.base_delay.saturating_mul(multiplier);
        if delay > self.max_delay {
            self.max_delay
        } else {
            delay
        }
    }
}

/// A trait for creating transport connections. This abstraction allows
/// the `ConnectionManager` to use different transport implementations
/// (TCP, QUIC, mock, etc.).
#[async_trait::async_trait]
pub trait TransportConnector: Send + Sync {
    async fn connect(
        &self,
        addr: SocketAddr,
    ) -> Result<Box<dyn TransportConnection>, crate::transport::TransportError>;
}

/// Manages connections to remote nodes in the cluster.
///
/// Wraps transport implementations and provides:
/// - Connection lifecycle (connect, disconnect, route)
/// - Event-driven connection management (`on_node_discovered`, `on_connection_lost`)
/// - Reconnection with exponential backoff
///
/// Each peer is served by its own writer task fed by a bounded queue, so a
/// slow, stuck, or unreachable peer cannot block traffic to any other peer.
/// Routing never awaits the socket write inline: it enqueues and only waits a
/// short bounded time for an idle writer to confirm.
pub struct ConnectionManager {
    peers: HashMap<u64, Peer>,
    addresses: HashMap<u64, SocketAddr>,
    connector: Arc<dyn TransportConnector>,
    reconnect_policy: ReconnectPolicy,
    events: Vec<ConnectionEvent>,
    reconnect_attempts: HashMap<u64, u32>,
}

/// Shared state between the manager and one peer's writer task.
struct PeerState {
    /// Whether the writer currently holds a live transport connection.
    connected: AtomicBool,
    /// Whether the writer is inside `send`. Used by `route` to decide whether
    /// waiting for the write would be worthwhile.
    busy: AtomicBool,
    /// Monotonic sequence assigned to queued frames.
    next_seq: AtomicU64,
    /// Set when a route times out waiting for queue capacity; cleared by the
    /// writer after a successful batch. Lets a genuinely stuck peer fail fast
    /// instead of making every frame wait out the enqueue timeout.
    stalled: AtomicBool,
    /// Highest sequence the writer has taken off the queue, signalled before
    /// the transport write starts; watched by `route_owned` so forwarding never
    /// waits on socket I/O.
    started: watch::Sender<u64>,
    /// Highest sequence the writer has finished sending; watched by
    /// `route_owned_settled` for drain accounting.
    written: watch::Sender<u64>,
}

impl PeerState {
    fn new(connected: bool) -> Self {
        let (started, _) = watch::channel(0);
        let (written, _) = watch::channel(0);
        Self {
            connected: AtomicBool::new(connected),
            busy: AtomicBool::new(false),
            stalled: AtomicBool::new(false),
            next_seq: AtomicU64::new(0),
            started,
            written,
        }
    }

    fn is_connected(&self) -> bool {
        self.connected.load(Ordering::Acquire)
    }

    /// Mark the peer dead and release any `route` callers waiting on it.
    fn mark_down(&self) {
        self.connected.store(false, Ordering::Release);
        self.started.send_replace(u64::MAX);
        self.written.send_replace(u64::MAX);
    }

    /// Mark the peer live on a fresh connection. The write marker is reset so
    /// `route` waits for an actual write on the new connection rather than
    /// seeing the previous connection's terminal marker.
    fn mark_up(&self) {
        self.started.send_replace(0);
        self.written.send_replace(0);
        self.stalled.store(false, Ordering::Release);
        self.connected.store(true, Ordering::Release);
    }
}

/// Work handed to a peer's writer task.
enum PeerCommand {
    Frame { frame: Frame, seq: u64 },
    Close { ack: Option<oneshot::Sender<()>> },
}

/// A peer's writer task: bounded queue, shared state, and task handle.
struct Peer {
    tx: mpsc::Sender<PeerCommand>,
    state: Arc<PeerState>,
    join: JoinHandle<()>,
    addr: SocketAddr,
}

/// A connected peer resolved for enqueueing.
struct PreparedEnqueue {
    was_idle: bool,
    seq: u64,
    state: Arc<PeerState>,
    tx: mpsc::Sender<PeerCommand>,
}

/// A reserved queue slot plus the route metadata.
struct ReservedEnqueue {
    was_idle: bool,
    seq: u64,
    state: Arc<PeerState>,
    permit: mpsc::OwnedPermit<PeerCommand>,
}

/// Why a writer stopped serving a connection.
enum ServeOutcome {
    /// Explicit close command; the connection has been closed and acked.
    Closed,
    /// The transport failed; the caller closes the connection.
    Failed,
    /// The manager dropped the queue; the caller closes the connection.
    Abandoned,
}

impl ConnectionManager {
    /// Create a new `ConnectionManager` with the given transport connector.
    #[must_use]
    pub fn new(connector: Box<dyn TransportConnector>) -> Self {
        Self::with_reconnect_policy(connector, ReconnectPolicy::default())
    }

    /// Create a new `ConnectionManager` with a custom reconnect policy.
    #[must_use]
    pub fn with_reconnect_policy(
        connector: Box<dyn TransportConnector>,
        policy: ReconnectPolicy,
    ) -> Self {
        Self {
            peers: HashMap::new(),
            addresses: HashMap::new(),
            connector: Arc::from(connector),
            reconnect_policy: policy,
            events: Vec::new(),
            reconnect_attempts: HashMap::new(),
        }
    }

    /// Establish a connection to a node at the given address.
    ///
    /// The connect attempt is bounded by an internal timeout. On success a
    /// dedicated writer task serves the peer; outbound frames are queued and
    /// never written inline by the caller.
    ///
    /// # Errors
    ///
    /// Returns `ConnectionError::Transport` if the underlying transport fails
    /// to connect or the attempt times out.
    pub async fn connect(&mut self, node_id: u64, addr: SocketAddr) -> Result<(), ConnectionError> {
        self.install_connection(node_id, addr).await
    }

    async fn install_connection(
        &mut self,
        node_id: u64,
        addr: SocketAddr,
    ) -> Result<(), ConnectionError> {
        let conn = connect_with_timeout(&self.connector, addr).await?;
        self.replace_peer(node_id, addr, conn).await;
        Ok(())
    }

    async fn replace_peer(
        &mut self,
        node_id: u64,
        addr: SocketAddr,
        conn: Box<dyn TransportConnection>,
    ) {
        if let Some(old) = self.peers.remove(&node_id) {
            if old.state.is_connected() {
                close_peer(old).await;
            } else {
                // A pending background dial has no live connection to close;
                // abort it instead of waiting out the close handshake.
                discard_peer(&old);
            }
        }
        let (tx, rx) = mpsc::channel(PEER_QUEUE_CAPACITY);
        let state = Arc::new(PeerState::new(true));
        let join = tokio::spawn(run_peer_writer(conn, rx, Arc::clone(&state)));
        self.peers.insert(
            node_id,
            Peer {
                tx,
                state,
                join,
                addr,
            },
        );
        self.addresses.insert(node_id, addr);
        self.reconnect_attempts.remove(&node_id);
    }

    /// Disconnect from a node, closing the connection.
    ///
    /// # Errors
    ///
    /// Currently infallible; the `Result` is reserved for future transport
    /// close errors.
    pub async fn disconnect(&mut self, node_id: u64) -> Result<(), ConnectionError> {
        if let Some(peer) = self.peers.remove(&node_id) {
            if peer.state.is_connected() {
                close_peer(peer).await;
            } else {
                discard_peer(&peer);
            }
        }
        self.addresses.remove(&node_id);
        self.reconnect_attempts.remove(&node_id);
        Ok(())
    }

    /// Route a frame to a connected node.
    ///
    /// The frame is cloned into the peer's bounded queue because the queue is
    /// owned by the peer's writer task; the copy is made only after queue
    /// capacity has been reserved, so rejected attempts cost no payload copy.
    /// Callers that already own the frame should use [`Self::route_owned`] to
    /// move it instead.
    ///
    /// If the queue is momentarily full the call waits up to a bounded timeout
    /// for capacity, then reports `Backlogged`; once a wait times out the peer
    /// is marked stalled and later calls fail fast until the writer makes
    /// progress. Routing never awaits a connect or the socket write.
    ///
    /// # Errors
    ///
    /// Returns `ConnectionError::UnknownNode` if the node is not connected, or
    /// `ConnectionError::Backlogged` if the peer's bounded queue stayed full.
    pub async fn route(&mut self, node_id: u64, frame: &Frame) -> Result<(), ConnectionError> {
        let reserved = self.reserve_enqueue(node_id).await?;
        reserved.permit.send(PeerCommand::Frame {
            frame: frame.clone(),
            seq: reserved.seq,
        });
        if reserved.was_idle {
            wait_for_marker(&reserved.state.started, reserved.seq).await;
        }
        Ok(())
    }

    /// Route an owned frame to a connected node, moving the payload into the
    /// peer's queue instead of deep-copying it.
    ///
    /// Waits at most the internal acknowledgement timeout for an idle writer
    /// to *dequeue* the frame; it never waits for the transport write. A busy
    /// writer (for example, one blocked on a peer that stopped reading) is not
    /// waited on, so one stuck peer cannot stall routing to other peers. The
    /// frame is therefore accepted, not necessarily on the wire, when this
    /// returns.
    ///
    /// # Errors
    ///
    /// Same as [`Self::route`].
    pub async fn route_owned(&mut self, node_id: u64, frame: Frame) -> Result<(), ConnectionError> {
        let reserved = self.reserve_enqueue(node_id).await?;
        reserved.permit.send(PeerCommand::Frame {
            frame,
            seq: reserved.seq,
        });
        if reserved.was_idle {
            wait_for_marker(&reserved.state.started, reserved.seq).await;
        }
        Ok(())
    }

    /// Route an owned frame and, if the writer is idle, wait (bounded) for the
    /// transport write to complete.
    ///
    /// Drain uses this so in-flight deliveries are accounted against its
    /// budget. Not part of the public API.
    pub(crate) async fn route_owned_settled(
        &self,
        node_id: u64,
        frame: Frame,
    ) -> Result<(), ConnectionError> {
        let reserved = self.reserve_enqueue(node_id).await?;
        reserved.permit.send(PeerCommand::Frame {
            frame,
            seq: reserved.seq,
        });
        if reserved.was_idle {
            wait_for_marker(&reserved.state.written, reserved.seq).await;
        }
        Ok(())
    }

    /// Enqueue a frame without awaiting any confirmation.
    ///
    /// This is the non-blocking primitive SWIM uses: a probe frame to a peer
    /// that is not connected (or whose queue is full) is dropped immediately
    /// rather than stalling the failure detector; an unanswered probe already
    /// counts as a nack.
    ///
    /// # Errors
    ///
    /// Returns `ConnectionError::UnknownNode` if the node is not connected, or
    /// `ConnectionError::Backlogged` if the per-peer queue is full.
    pub fn try_route(&self, node_id: u64, frame: Frame) -> Result<(), ConnectionError> {
        self.enqueue_frame(node_id, frame).map(|_| ())
    }

    /// Resolve the peer and the next sequence number for a route.
    fn prepare_enqueue(&self, node_id: u64) -> Result<PreparedEnqueue, ConnectionError> {
        let peer = self
            .peers
            .get(&node_id)
            .ok_or(ConnectionError::UnknownNode(node_id))?;
        if !peer.state.is_connected() {
            return Err(ConnectionError::UnknownNode(node_id));
        }
        Ok(PreparedEnqueue {
            was_idle: !peer.state.busy.load(Ordering::Acquire),
            seq: peer.state.next_seq.fetch_add(1, Ordering::Relaxed) + 1,
            state: Arc::clone(&peer.state),
            tx: peer.tx.clone(),
        })
    }

    /// Reserve one queue slot, waiting briefly for capacity while the peer is
    /// merely busy; fail fast once it is known to be stalled.
    async fn reserve_enqueue(&self, node_id: u64) -> Result<ReservedEnqueue, ConnectionError> {
        let prepared = self.prepare_enqueue(node_id)?;
        match prepared.tx.try_reserve_owned() {
            Ok(permit) => Ok(ReservedEnqueue {
                was_idle: prepared.was_idle,
                seq: prepared.seq,
                state: prepared.state,
                permit,
            }),
            Err(mpsc::error::TrySendError::Full(tx)) => {
                if prepared.state.stalled.load(Ordering::Acquire) {
                    return Err(ConnectionError::Backlogged(node_id));
                }
                match tokio::time::timeout(ENQUEUE_TIMEOUT, tx.reserve_owned()).await {
                    Ok(Ok(permit)) => Ok(ReservedEnqueue {
                        was_idle: prepared.was_idle,
                        seq: prepared.seq,
                        state: prepared.state,
                        permit,
                    }),
                    Ok(Err(_)) => Err(ConnectionError::UnknownNode(node_id)),
                    Err(_) => {
                        prepared.state.stalled.store(true, Ordering::Release);
                        Err(ConnectionError::Backlogged(node_id))
                    }
                }
            }
            Err(mpsc::error::TrySendError::Closed(_)) => Err(ConnectionError::UnknownNode(node_id)),
        }
    }

    fn enqueue_frame(
        &self,
        node_id: u64,
        frame: Frame,
    ) -> Result<(bool, u64, Arc<PeerState>), ConnectionError> {
        let prepared = self.prepare_enqueue(node_id)?;
        prepared
            .tx
            .try_send(PeerCommand::Frame {
                frame,
                seq: prepared.seq,
            })
            .map_err(|error| match error {
                mpsc::error::TrySendError::Full(_) => ConnectionError::Backlogged(node_id),
                mpsc::error::TrySendError::Closed(_) => ConnectionError::UnknownNode(node_id),
            })?;
        Ok((prepared.was_idle, prepared.seq, prepared.state))
    }

    /// Check if a node is currently connected.
    #[must_use]
    pub fn is_connected(&self, node_id: u64) -> bool {
        self.peers
            .get(&node_id)
            .is_some_and(|peer| peer.state.is_connected())
    }

    /// Return the number of active connections.
    #[must_use]
    pub fn connection_count(&self) -> usize {
        self.peers
            .values()
            .filter(|peer| peer.state.is_connected())
            .count()
    }

    /// Start connecting to a discovered node in the background, if needed.
    ///
    /// Unlike [`Self::on_node_discovered`], this never awaits the dial: the
    /// connect attempt (bounded by an internal timeout) and reconnect backoff
    /// run in the peer's writer task. Frames routed before the connection is
    /// live are dropped as `UnknownNode`.
    ///
    /// # Panics
    ///
    /// Panics if called outside a Tokio runtime, because it spawns the peer's
    /// writer task.
    pub fn ensure_background_connect(&mut self, node_id: u64, addr: SocketAddr) {
        if let Some(peer) = self.peers.get(&node_id) {
            if peer.addr == addr {
                // Already connected, connecting, or waiting to retry.
                return;
            }
            // The advertised address changed: replace the peer.
            if let Some(old) = self.peers.remove(&node_id) {
                discard_peer(&old);
            }
        }
        self.addresses.insert(node_id, addr);
        let (tx, rx) = mpsc::channel(PEER_QUEUE_CAPACITY);
        let state = Arc::new(PeerState::new(false));
        let join = tokio::spawn(run_background_peer(
            Arc::clone(&self.connector),
            addr,
            rx,
            Arc::clone(&state),
            self.reconnect_policy.clone(),
        ));
        self.peers.insert(
            node_id,
            Peer {
                tx,
                state,
                join,
                addr,
            },
        );
    }

    /// Called when a node is discovered (e.g., via SWIM gossip).
    /// Connects to the node if not already connected.
    ///
    /// # Errors
    ///
    /// Returns `ConnectionError::Transport` if connecting to the node fails.
    pub async fn on_node_discovered(
        &mut self,
        node_id: u64,
        addr: SocketAddr,
    ) -> Result<(), ConnectionError> {
        if self.is_connected(node_id) {
            return Ok(());
        }
        self.connect(node_id, addr).await
    }

    /// Called when a connection to a node is lost.
    ///
    /// Removes (and closes) any live connection, emits a `NodeDown` event, and
    /// — if we still have an address to dial — emits `ReconnectTriggered` and
    /// resets the attempt counter to 0 so backoff starts at the first tier. The
    /// attempt counter is bumped only by [`Self::attempt_reconnect`] on failure,
    /// so it is incremented in exactly one place.
    pub fn on_connection_lost(&mut self, node_id: u64) -> Vec<ConnectionEvent> {
        if let Some(peer) = self.peers.remove(&node_id) {
            // The writer may be parked inside a blocked socket write; abort
            // rather than await so the caller (for example a SWIM tick) never
            // blocks on a dead peer.
            discard_peer(&peer);
        }

        let mut events = vec![ConnectionEvent::NodeDown(node_id)];

        // If we have the address, trigger reconnect starting from attempt 0.
        if self.addresses.contains_key(&node_id) {
            events.push(ConnectionEvent::ReconnectTriggered(node_id));
            self.reconnect_attempts.insert(node_id, 0);
        }

        events
    }

    /// Attempt to reconnect to a node.
    ///
    /// On success the new connection replaces (and closes) any prior connection
    /// for the node and the attempt counter is cleared. On failure the attempt
    /// counter is incremented (this is the only place it grows) and the backoff
    /// `Duration` the caller should wait before retrying is returned via
    /// `ConnectionError`'s context — the returned `Ok(Duration)` is the delay to
    /// honor before the *next* attempt (always `Duration::ZERO` on success).
    ///
    /// The caller is responsible for honoring the returned/contained `Duration`
    /// before retrying; the manager does not itself sleep. Once the policy's
    /// `max_attempts` is exhausted the node is reaped (address + counter
    /// dropped) and `ConnectionError::GaveUp` is returned so the caller stops.
    ///
    /// # Errors
    ///
    /// Returns `ConnectionError::UnknownNode` if no address is known for the
    /// node, `ConnectionError::GaveUp` if the reconnect budget is exhausted, or
    /// `ConnectionError::Transport` if this attempt fails (more remain).
    pub async fn attempt_reconnect(&mut self, node_id: u64) -> Result<Duration, ConnectionError> {
        let addr = self
            .addresses
            .get(&node_id)
            .copied()
            .ok_or(ConnectionError::UnknownNode(node_id))?;

        match connect_with_timeout(&self.connector, addr).await {
            Ok(conn) => {
                // Replace any existing live connection, closing it so we never
                // silently leak/overwrite an open transport. This also guards
                // against a concurrent reconnect having installed one.
                self.replace_peer(node_id, addr, conn).await;
                Ok(Duration::ZERO)
            }
            Err(e) => {
                let attempt = self.reconnect_attempts.entry(node_id).or_insert(0);
                *attempt += 1;
                let attempts = *attempt;
                if attempts >= self.reconnect_policy.max_attempts {
                    // Give up: reap this node's bookkeeping so the maps cannot
                    // grow unbounded for a node that never reconnects.
                    self.addresses.remove(&node_id);
                    self.reconnect_attempts.remove(&node_id);
                    return Err(ConnectionError::GaveUp(node_id));
                }
                // Backoff for the *next* attempt is keyed on the now-incremented
                // count; surface it so the caller can wait before retrying.
                Err(ConnectionError::Transport(e))
            }
        }
    }

    /// Backoff delay the caller should wait before the next reconnect attempt
    /// for `node_id`, based on the current attempt count and the policy.
    #[must_use]
    pub fn next_backoff(&self, node_id: u64) -> Duration {
        let attempt = self.reconnect_attempts.get(&node_id).copied().unwrap_or(0);
        self.reconnect_policy.backoff_delay(attempt)
    }

    /// Reap bookkeeping for any node whose reconnect budget is exhausted, or for
    /// nodes in `stale` (e.g. exceeded a caller-tracked TTL with no live
    /// connection). Closes nothing (these have no live connection) and clears
    /// the address + attempt counter so the maps stay bounded. Returns the node
    /// ids that were reaped.
    pub fn reap(&mut self, stale: &[u64]) -> Vec<u64> {
        let mut reaped: Vec<u64> = self
            .reconnect_attempts
            .iter()
            .filter(|&(_, &n)| n >= self.reconnect_policy.max_attempts)
            .map(|(&id, _)| id)
            .collect();
        for &id in stale {
            if !self.is_connected(id) && !reaped.contains(&id) {
                reaped.push(id);
            }
        }
        for id in &reaped {
            self.addresses.remove(id);
            self.reconnect_attempts.remove(id);
            if let Some(peer) = self.peers.remove(id) {
                peer.join.abort();
                peer.state.mark_down();
            }
        }
        reaped
    }

    /// Get the current reconnect attempt count for a node.
    #[must_use]
    pub fn reconnect_attempt_count(&self, node_id: u64) -> u32 {
        self.reconnect_attempts.get(&node_id).copied().unwrap_or(0)
    }

    /// Drain all pending events.
    pub fn drain_events(&mut self) -> Vec<ConnectionEvent> {
        std::mem::take(&mut self.events)
    }

    /// Get the reconnect policy.
    #[must_use]
    pub const fn reconnect_policy(&self) -> &ReconnectPolicy {
        &self.reconnect_policy
    }

    /// Drain all connections. Closes each connection and clears the table.
    /// Returns the number of connections closed.
    ///
    /// Close handshakes share a single deadline, so one stuck peer cannot hold
    /// the drain for longer than the internal close timeout in total;
    /// stragglers are aborted.
    pub async fn drain_connections(&mut self) -> usize {
        let count = self.connection_count();
        let peers: Vec<Peer> = self.peers.drain().map(|(_, peer)| peer).collect();
        let deadline = tokio::time::Instant::now() + CLOSE_TIMEOUT;
        for peer in peers {
            if !peer.state.is_connected() {
                // Pending background dial: nothing to close.
                discard_peer(&peer);
                continue;
            }
            let (ack_tx, ack_rx) = oneshot::channel();
            if peer
                .tx
                .try_send(PeerCommand::Close { ack: Some(ack_tx) })
                .is_ok()
            {
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                let _ = tokio::time::timeout(remaining, ack_rx).await;
            }
            peer.join.abort();
            let _ = peer.join.await;
            peer.state.mark_down();
        }
        self.addresses.clear();
        self.reconnect_attempts.clear();
        count
    }
}

impl Drop for ConnectionManager {
    fn drop(&mut self) {
        for (_, peer) in self.peers.drain() {
            // Dropping the queue also ends a writer that is polling it; abort
            // to stop one parked inside a blocked socket write.
            discard_peer(&peer);
        }
    }
}

/// Connect with the manager's bounded connect timeout.
async fn connect_with_timeout(
    connector: &Arc<dyn TransportConnector>,
    addr: SocketAddr,
) -> Result<Box<dyn TransportConnection>, TransportError> {
    tokio::time::timeout(CONNECT_TIMEOUT, connector.connect(addr))
        .await
        .unwrap_or_else(|_| {
            Err(TransportError::Io(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "transport connect timed out",
            )))
        })
}

/// Wait, bounded by [`ROUTE_ACK_TIMEOUT`], for `marker` to reach `seq`.
async fn wait_for_marker(marker: &watch::Sender<u64>, seq: u64) {
    let mut receiver = marker.subscribe();
    let _ = tokio::time::timeout(ROUTE_ACK_TIMEOUT, async move {
        loop {
            if *receiver.borrow_and_update() >= seq {
                return;
            }
            if receiver.changed().await.is_err() {
                return;
            }
        }
    })
    .await;
}

/// Take one item that is already queued, without waiting.
///
/// Polls once with a no-op waker, outside Tokio's coop budget (which could
/// otherwise report a queued item as pending). Unlike `Receiver::try_recv`, it
/// never parks the worker thread on a send still in progress: that item is
/// left for a later receive, as if not yet sent. Same pattern as the
/// rebar-core mailbox's `take_queued`.
pub(crate) fn take_queued<T>(rx: &mut mpsc::Receiver<T>) -> Option<T> {
    let mut receive = pin!(tokio::task::coop::unconstrained(poll_fn(|cx| {
        rx.poll_recv(cx)
    })));
    match receive
        .as_mut()
        .poll(&mut Context::from_waker(Waker::noop()))
    {
        Poll::Ready(item) => item,
        Poll::Pending => None,
    }
}

/// Serve queued frames on a connection until it fails, is closed, or the
/// manager drops the queue.
///
/// Frames are drained opportunistically into a reused batch and handed to
/// `TransportConnection::send_batch`, so a transport with write coalescing
/// (NODELAY TCP, one stream per QUIC connection) pays one write per batch
/// instead of one per frame.
async fn serve_peer(
    conn: &mut dyn TransportConnection,
    rx: &mut mpsc::Receiver<PeerCommand>,
    state: &PeerState,
) -> ServeOutcome {
    let mut batch: Vec<Frame> = Vec::with_capacity(PEER_BATCH_SIZE);
    while let Some(command) = rx.recv().await {
        match command {
            PeerCommand::Frame { frame, seq } => {
                batch.push(frame);
                let mut last_seq = seq;
                let mut closing = false;
                let mut close_ack = None;
                // Opportunistically take everything already queued (including a
                // close that arrived after these frames) into this batch.
                while batch.len() < PEER_BATCH_SIZE {
                    let Some(command) = take_queued(rx) else {
                        break;
                    };
                    match command {
                        PeerCommand::Frame { frame, seq } => {
                            batch.push(frame);
                            last_seq = seq;
                        }
                        PeerCommand::Close { ack } => {
                            closing = true;
                            close_ack = ack;
                            break;
                        }
                    }
                }
                state.busy.store(true, Ordering::Release);
                state.started.send_replace(last_seq);
                let sent = conn.send_batch(&batch).await;
                batch.clear();
                state.busy.store(false, Ordering::Release);
                state.written.send_replace(last_seq);
                if sent.is_err() {
                    return ServeOutcome::Failed;
                }
                state.stalled.store(false, Ordering::Release);
                if closing {
                    let _ = conn.close().await;
                    if let Some(ack) = close_ack {
                        let _ = ack.send(());
                    }
                    return ServeOutcome::Closed;
                }
            }
            PeerCommand::Close { ack } => {
                let _ = conn.close().await;
                if let Some(ack) = ack {
                    let _ = ack.send(());
                }
                return ServeOutcome::Closed;
            }
        }
    }
    ServeOutcome::Abandoned
}

/// Foreground peer writer: serves one already-established connection.
async fn run_peer_writer(
    mut conn: Box<dyn TransportConnection>,
    mut rx: mpsc::Receiver<PeerCommand>,
    state: Arc<PeerState>,
) {
    if !matches!(
        serve_peer(conn.as_mut(), &mut rx, &state).await,
        ServeOutcome::Closed
    ) {
        let _ = conn.close().await;
    }
    state.mark_down();
}

/// Background peer writer: dials (bounded), then serves; on transport failure
/// it reconnects with the policy's backoff until closed or out of attempts.
async fn run_background_peer(
    connector: Arc<dyn TransportConnector>,
    addr: SocketAddr,
    mut rx: mpsc::Receiver<PeerCommand>,
    state: Arc<PeerState>,
    policy: ReconnectPolicy,
) {
    let mut attempt = 0u32;
    loop {
        match connect_with_timeout(&connector, addr).await {
            Ok(mut conn) => {
                attempt = 0;
                state.mark_up();
                let outcome = serve_peer(conn.as_mut(), &mut rx, &state).await;
                if !matches!(outcome, ServeOutcome::Closed) {
                    let _ = conn.close().await;
                }
                state.mark_down();
                if matches!(outcome, ServeOutcome::Closed | ServeOutcome::Abandoned) {
                    return;
                }
            }
            Err(_) => state.mark_down(),
        }
        attempt = attempt.saturating_add(1);
        if attempt >= policy.max_attempts {
            return;
        }
        let delay = policy.backoff_delay(attempt);
        tokio::select! {
            () = tokio::time::sleep(delay) => {}
            command = rx.recv() => match command {
                None => return,
                Some(PeerCommand::Close { ack }) => {
                    if let Some(ack) = ack {
                        let _ = ack.send(());
                    }
                    return;
                }
                // Frames cannot be enqueued while disconnected; drop stragglers.
                Some(PeerCommand::Frame { .. }) => {}
            },
        }
    }
}

/// Abort a peer that has no live connection to close politely.
fn discard_peer(peer: &Peer) {
    peer.join.abort();
    peer.state.mark_down();
}

/// Politely close a peer, aborting its writer if the handshake stalls.
async fn close_peer(peer: Peer) {
    let (ack_tx, ack_rx) = oneshot::channel();
    if peer
        .tx
        .try_send(PeerCommand::Close { ack: Some(ack_tx) })
        .is_ok()
    {
        let _ = tokio::time::timeout(CLOSE_TIMEOUT, ack_rx).await;
    }
    peer.join.abort();
    let _ = peer.join.await;
    peer.state.mark_down();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{Frame, MsgType};
    use crate::transport::{TransportConnection, TransportError};
    use std::sync::{Arc, Mutex};

    // ─── Mock Transport ────────────────────────────────────────────

    /// Records all frames sent through this connection.
    struct MockConnection {
        sent: Arc<Mutex<Vec<Vec<u8>>>>,
        closed: Arc<Mutex<bool>>,
    }

    impl MockConnection {
        fn new(sent: Arc<Mutex<Vec<Vec<u8>>>>) -> Self {
            Self {
                sent,
                closed: Arc::new(Mutex::new(false)),
            }
        }
    }

    #[async_trait::async_trait]
    impl TransportConnection for MockConnection {
        async fn send(&mut self, frame: &Frame) -> Result<(), TransportError> {
            self.sent.lock().unwrap().push(frame.encode());
            Ok(())
        }

        async fn recv(&mut self) -> Result<Frame, TransportError> {
            Err(TransportError::ConnectionClosed)
        }

        async fn close(&mut self) -> Result<(), TransportError> {
            *self.closed.lock().unwrap() = true;
            Ok(())
        }
    }

    /// Controls whether connect succeeds or fails, and tracks sent data.
    struct MockConnector {
        should_fail: Arc<Mutex<bool>>,
        sent_data: Arc<Mutex<Vec<Vec<u8>>>>,
        connect_count: Arc<Mutex<u32>>,
    }

    impl MockConnector {
        fn new() -> Self {
            Self {
                should_fail: Arc::new(Mutex::new(false)),
                sent_data: Arc::new(Mutex::new(Vec::new())),
                connect_count: Arc::new(Mutex::new(0)),
            }
        }

        fn set_should_fail(&self, fail: bool) {
            *self.should_fail.lock().unwrap() = fail;
        }

        fn connect_count(&self) -> u32 {
            *self.connect_count.lock().unwrap()
        }

        fn sent_data(&self) -> Vec<Vec<u8>> {
            self.sent_data.lock().unwrap().clone()
        }
    }

    #[async_trait::async_trait]
    impl TransportConnector for MockConnector {
        async fn connect(
            &self,
            _addr: SocketAddr,
        ) -> Result<Box<dyn TransportConnection>, TransportError> {
            *self.connect_count.lock().unwrap() += 1;
            if *self.should_fail.lock().unwrap() {
                return Err(TransportError::Io(std::io::Error::new(
                    std::io::ErrorKind::ConnectionRefused,
                    "mock connection refused",
                )));
            }
            Ok(Box::new(MockConnection::new(self.sent_data.clone())))
        }
    }

    /// Helper to create a mock connector wrapped in Arc for shared access.
    struct MockSetup {
        connector: Arc<MockConnector>,
    }

    impl MockSetup {
        fn new() -> Self {
            Self {
                connector: Arc::new(MockConnector::new()),
            }
        }

        fn manager(self) -> (ConnectionManager, Arc<MockConnector>) {
            let connector_ref = self.connector.clone();
            let mgr = ConnectionManager::new(Box::new(ArcConnector(self.connector)));
            (mgr, connector_ref)
        }
    }

    /// Wrapper to allow Arc<MockConnector> to be used as Box<dyn TransportConnector>.
    struct ArcConnector(Arc<MockConnector>);

    #[async_trait::async_trait]
    impl TransportConnector for ArcConnector {
        async fn connect(
            &self,
            addr: SocketAddr,
        ) -> Result<Box<dyn TransportConnection>, TransportError> {
            self.0.connect(addr).await
        }
    }

    fn test_addr(port: u16) -> SocketAddr {
        format!("127.0.0.1:{port}").parse().unwrap()
    }

    fn heartbeat_frame() -> Frame {
        Frame {
            version: 1,
            msg_type: MsgType::Heartbeat,
            request_id: 0,
            header: rmpv::Value::Nil,
            payload: rmpv::Value::Nil,
        }
    }

    fn send_frame(payload: &str) -> Frame {
        Frame {
            version: 1,
            msg_type: MsgType::Send,
            request_id: 0,
            header: rmpv::Value::Nil,
            payload: rmpv::Value::String(payload.into()),
        }
    }

    // ─── Connection Lifecycle Tests ────────────────────────────────

    #[tokio::test]
    async fn connect_to_new_node() {
        let setup = MockSetup::new();
        let (mut mgr, mock) = setup.manager();

        mgr.connect(1, test_addr(4001)).await.unwrap();

        assert!(mgr.is_connected(1));
        assert_eq!(mgr.connection_count(), 1);
        assert_eq!(mock.connect_count(), 1);
    }

    #[tokio::test]
    async fn route_frame_to_connected_node() {
        let setup = MockSetup::new();
        let (mut mgr, mock) = setup.manager();

        mgr.connect(1, test_addr(4001)).await.unwrap();
        mgr.route(1, &heartbeat_frame()).await.unwrap();

        let sent = mock.sent_data();
        assert_eq!(sent.len(), 1);
        // Verify the sent data decodes to a valid frame
        let decoded = Frame::decode(&sent[0]).unwrap();
        assert_eq!(decoded.msg_type, MsgType::Heartbeat);
    }

    #[tokio::test]
    async fn route_to_unknown_node_returns_error() {
        let setup = MockSetup::new();
        let (mut mgr, _mock) = setup.manager();

        let result = mgr.route(999, &heartbeat_frame()).await;
        assert!(result.is_err());
        match result.unwrap_err() {
            ConnectionError::UnknownNode(id) => assert_eq!(id, 999),
            other => panic!("expected UnknownNode, got: {other:?}"),
        }
    }

    #[tokio::test]
    async fn disconnect_node() {
        let setup = MockSetup::new();
        let (mut mgr, _mock) = setup.manager();

        mgr.connect(1, test_addr(4001)).await.unwrap();
        assert!(mgr.is_connected(1));

        mgr.disconnect(1).await.unwrap();
        assert!(!mgr.is_connected(1));
        assert_eq!(mgr.connection_count(), 0);
    }

    #[tokio::test]
    async fn reconnect_after_disconnect() {
        let setup = MockSetup::new();
        let (mut mgr, mock) = setup.manager();

        mgr.connect(1, test_addr(4001)).await.unwrap();
        mgr.disconnect(1).await.unwrap();
        assert!(!mgr.is_connected(1));

        // Reconnect to same node
        mgr.connect(1, test_addr(4001)).await.unwrap();
        assert!(mgr.is_connected(1));
        assert_eq!(mock.connect_count(), 2);
    }

    // ─── Event Handling Tests ──────────────────────────────────────

    #[tokio::test]
    async fn on_node_discovered_connects() {
        let setup = MockSetup::new();
        let (mut mgr, mock) = setup.manager();

        mgr.on_node_discovered(1, test_addr(4001)).await.unwrap();

        assert!(mgr.is_connected(1));
        assert_eq!(mock.connect_count(), 1);
    }

    #[tokio::test]
    async fn on_node_discovered_idempotent() {
        let setup = MockSetup::new();
        let (mut mgr, mock) = setup.manager();

        mgr.on_node_discovered(1, test_addr(4001)).await.unwrap();
        mgr.on_node_discovered(1, test_addr(4001)).await.unwrap();
        mgr.on_node_discovered(1, test_addr(4001)).await.unwrap();

        assert_eq!(mgr.connection_count(), 1);
        assert_eq!(mock.connect_count(), 1); // Only connected once
    }

    #[tokio::test]
    async fn on_connection_lost_fires_node_down() {
        let setup = MockSetup::new();
        let (mut mgr, _mock) = setup.manager();

        mgr.connect(1, test_addr(4001)).await.unwrap();
        let events = mgr.on_connection_lost(1);

        assert!(!mgr.is_connected(1));
        assert!(events.contains(&ConnectionEvent::NodeDown(1)));
    }

    #[tokio::test]
    async fn on_connection_lost_triggers_reconnect() {
        let setup = MockSetup::new();
        let (mut mgr, _mock) = setup.manager();

        mgr.connect(1, test_addr(4001)).await.unwrap();
        let events = mgr.on_connection_lost(1);

        assert!(events.contains(&ConnectionEvent::ReconnectTriggered(1)));
    }

    // ─── Reconnection Tests ───────────────────────────────────────

    #[tokio::test]
    async fn exponential_backoff_timing() {
        let policy = ReconnectPolicy {
            base_delay: Duration::from_secs(1),
            max_delay: Duration::from_secs(30),
            ..ReconnectPolicy::default()
        };

        assert_eq!(policy.backoff_delay(0), Duration::from_secs(1)); // 1 * 2^0 = 1
        assert_eq!(policy.backoff_delay(1), Duration::from_secs(2)); // 1 * 2^1 = 2
        assert_eq!(policy.backoff_delay(2), Duration::from_secs(4)); // 1 * 2^2 = 4
        assert_eq!(policy.backoff_delay(3), Duration::from_secs(8)); // 1 * 2^3 = 8
        assert_eq!(policy.backoff_delay(4), Duration::from_secs(16)); // 1 * 2^4 = 16
    }

    #[tokio::test]
    async fn max_backoff_capped() {
        let policy = ReconnectPolicy {
            base_delay: Duration::from_secs(1),
            max_delay: Duration::from_secs(30),
            ..ReconnectPolicy::default()
        };

        // 2^5 = 32 > 30, should be capped
        assert_eq!(policy.backoff_delay(5), Duration::from_secs(30));
        // 2^10 = 1024 >> 30, should still be capped
        assert_eq!(policy.backoff_delay(10), Duration::from_secs(30));
        // Very large attempt shouldn't panic
        assert_eq!(policy.backoff_delay(100), Duration::from_secs(30));
    }

    #[tokio::test]
    async fn reconnect_succeeds_restores_routing() {
        let setup = MockSetup::new();
        let (mut mgr, mock) = setup.manager();

        // Connect, then simulate connection loss
        mgr.connect(1, test_addr(4001)).await.unwrap();
        mgr.on_connection_lost(1);
        assert!(!mgr.is_connected(1));

        // Reconnect succeeds
        let result = mgr.attempt_reconnect(1).await;
        assert!(result.is_ok());
        assert!(mgr.is_connected(1));

        // Routing works after reconnect
        mgr.route(1, &send_frame("hello")).await.unwrap();
        let sent = mock.sent_data();
        assert_eq!(sent.len(), 1);
    }

    // ─── Multi-node Tests ─────────────────────────────────────────

    #[tokio::test]
    async fn full_mesh_three_nodes() {
        let setup = MockSetup::new();
        let (mut mgr, mock) = setup.manager();

        // Connect to 3 nodes forming a "full mesh" from this node's perspective
        mgr.connect(1, test_addr(4001)).await.unwrap();
        mgr.connect(2, test_addr(4002)).await.unwrap();
        mgr.connect(3, test_addr(4003)).await.unwrap();

        assert_eq!(mgr.connection_count(), 3);
        assert!(mgr.is_connected(1));
        assert!(mgr.is_connected(2));
        assert!(mgr.is_connected(3));
        assert_eq!(mock.connect_count(), 3);

        // Route to each node
        mgr.route(1, &heartbeat_frame()).await.unwrap();
        mgr.route(2, &heartbeat_frame()).await.unwrap();
        mgr.route(3, &heartbeat_frame()).await.unwrap();

        assert_eq!(mock.sent_data().len(), 3);
    }

    #[tokio::test]
    async fn concurrent_route_to_multiple_nodes() {
        let setup = MockSetup::new();
        let (mut mgr, mock) = setup.manager();

        mgr.connect(1, test_addr(4001)).await.unwrap();
        mgr.connect(2, test_addr(4002)).await.unwrap();

        // Route different payloads to different nodes
        mgr.route(1, &send_frame("msg_to_1")).await.unwrap();
        mgr.route(2, &send_frame("msg_to_2")).await.unwrap();
        mgr.route(1, &send_frame("another_to_1")).await.unwrap();

        let sent = mock.sent_data();
        assert_eq!(sent.len(), 3);

        // Verify all payloads were sent
        let payloads: Vec<String> = sent
            .iter()
            .map(|data| {
                let frame = Frame::decode(data).unwrap();
                frame.payload.as_str().unwrap().to_string()
            })
            .collect();
        assert!(payloads.contains(&"msg_to_1".to_string()));
        assert!(payloads.contains(&"msg_to_2".to_string()));
        assert!(payloads.contains(&"another_to_1".to_string()));
    }

    #[tokio::test]
    async fn connection_count() {
        let setup = MockSetup::new();
        let (mut mgr, _mock) = setup.manager();

        assert_eq!(mgr.connection_count(), 0);

        mgr.connect(1, test_addr(4001)).await.unwrap();
        assert_eq!(mgr.connection_count(), 1);

        mgr.connect(2, test_addr(4002)).await.unwrap();
        assert_eq!(mgr.connection_count(), 2);

        mgr.connect(3, test_addr(4003)).await.unwrap();
        assert_eq!(mgr.connection_count(), 3);

        mgr.disconnect(2).await.unwrap();
        assert_eq!(mgr.connection_count(), 2);

        mgr.disconnect(1).await.unwrap();
        mgr.disconnect(3).await.unwrap();
        assert_eq!(mgr.connection_count(), 0);
    }

    // ─── Reconnect backoff / lifecycle regression tests ───────────

    #[tokio::test]
    async fn lost_connection_resets_attempts_to_zero() {
        // Fix 3: after a loss, backoff must start at attempt 0 (first tier), and
        // on_connection_lost must NOT bump the counter (that happens only on a
        // failed attempt_reconnect).
        let setup = MockSetup::new();
        let (mut mgr, _mock) = setup.manager();

        mgr.connect(1, test_addr(4001)).await.unwrap();
        let events = mgr.on_connection_lost(1);
        assert!(events.contains(&ConnectionEvent::ReconnectTriggered(1)));
        assert_eq!(mgr.reconnect_attempt_count(1), 0);
        // First backoff is the base delay (attempt 0), not skipped.
        assert_eq!(mgr.next_backoff(1), mgr.reconnect_policy().base_delay);
    }

    #[tokio::test]
    async fn failed_reconnect_increments_attempts_once() {
        // Fix 3: exactly one increment per failed attempt.
        let setup = MockSetup::new();
        let (mut mgr, mock) = setup.manager();

        mgr.connect(1, test_addr(4001)).await.unwrap();
        mgr.on_connection_lost(1);
        mock.set_should_fail(true);

        assert!(mgr.attempt_reconnect(1).await.is_err());
        assert_eq!(mgr.reconnect_attempt_count(1), 1);
        assert!(mgr.attempt_reconnect(1).await.is_err());
        assert_eq!(mgr.reconnect_attempt_count(1), 2);
    }

    #[tokio::test]
    async fn reconnect_gives_up_after_max_attempts_and_reaps() {
        // Fix 5: after the budget is exhausted, the node is reaped (address +
        // counter dropped) and GaveUp is returned so the caller stops.
        let policy = ReconnectPolicy {
            base_delay: Duration::from_millis(1),
            max_delay: Duration::from_millis(10),
            max_attempts: 3,
        };
        let connector = Arc::new(MockConnector::new());
        let mut mgr =
            ConnectionManager::with_reconnect_policy(Box::new(ArcConnector(connector.clone())), policy);

        mgr.connect(1, test_addr(4001)).await.unwrap();
        mgr.on_connection_lost(1);
        connector.set_should_fail(true);

        // attempts 1 and 2 are transport errors; attempt 3 hits the budget.
        assert!(matches!(
            mgr.attempt_reconnect(1).await,
            Err(ConnectionError::Transport(_))
        ));
        assert!(matches!(
            mgr.attempt_reconnect(1).await,
            Err(ConnectionError::Transport(_))
        ));
        assert!(matches!(
            mgr.attempt_reconnect(1).await,
            Err(ConnectionError::GaveUp(1))
        ));
        // Reaped: no address, counter cleared, further reconnect is UnknownNode.
        assert_eq!(mgr.reconnect_attempt_count(1), 0);
        assert!(matches!(
            mgr.attempt_reconnect(1).await,
            Err(ConnectionError::UnknownNode(1))
        ));
    }

    #[tokio::test]
    async fn reap_drops_stale_unconnected_nodes() {
        // Fix 5: explicit reaping path for never-reconnected nodes bounds map growth.
        let setup = MockSetup::new();
        let (mut mgr, _mock) = setup.manager();

        mgr.connect(1, test_addr(4001)).await.unwrap();
        mgr.connect(2, test_addr(4002)).await.unwrap();
        // Node 1 lost (no live connection); node 2 stays connected.
        mgr.on_connection_lost(1);

        let reaped = mgr.reap(&[1, 2]);
        assert_eq!(reaped, vec![1]); // node 2 still connected, not reaped
        assert!(mgr.is_connected(2));
    }

    #[tokio::test]
    async fn reconnect_replaces_and_closes_existing_connection() {
        // Fix 4: a successful reconnect must close any live connection it
        // replaces rather than silently dropping/overwriting it.
        let closes: Arc<Mutex<u32>> = Arc::new(Mutex::new(0));
        let connector = Arc::new(CloseTrackingConnector {
            closes: closes.clone(),
        });
        let mut mgr = ConnectionManager::new(Box::new(ArcCloseConnector(connector)));

        mgr.connect(1, test_addr(4001)).await.unwrap();
        // Simulate the manager still holding a live connection (no on_connection_lost)
        // and a reconnect racing in; the old connection must be closed.
        mgr.attempt_reconnect(1).await.unwrap();
        assert_eq!(*closes.lock().unwrap(), 1, "old connection was not closed");
        assert!(mgr.is_connected(1));
    }

    // Connection + connector that count close() calls on the connections they hand out.
    struct CloseCountingConnection {
        closes: Arc<Mutex<u32>>,
    }

    #[async_trait::async_trait]
    impl TransportConnection for CloseCountingConnection {
        async fn send(&mut self, _frame: &Frame) -> Result<(), TransportError> {
            Ok(())
        }
        async fn recv(&mut self) -> Result<Frame, TransportError> {
            Err(TransportError::ConnectionClosed)
        }
        async fn close(&mut self) -> Result<(), TransportError> {
            *self.closes.lock().unwrap() += 1;
            Ok(())
        }
    }

    struct CloseTrackingConnector {
        closes: Arc<Mutex<u32>>,
    }

    struct ArcCloseConnector(Arc<CloseTrackingConnector>);

    #[async_trait::async_trait]
    impl TransportConnector for ArcCloseConnector {
        async fn connect(
            &self,
            _addr: SocketAddr,
        ) -> Result<Box<dyn TransportConnection>, TransportError> {
            Ok(Box::new(CloseCountingConnection {
                closes: self.0.closes.clone(),
            }))
        }
    }

    #[tokio::test]
    async fn drain_connections_closes_all() {
        let setup = MockSetup::new();
        let (mut mgr, _mock) = setup.manager();

        mgr.connect(1, test_addr(4001)).await.unwrap();
        mgr.connect(2, test_addr(4002)).await.unwrap();
        mgr.connect(3, test_addr(4003)).await.unwrap();

        let closed = mgr.drain_connections().await;
        assert_eq!(closed, 3);
        assert_eq!(mgr.connection_count(), 0);
        assert!(!mgr.is_connected(1));
        assert!(!mgr.is_connected(2));
        assert!(!mgr.is_connected(3));
    }

    #[tokio::test]
    async fn batched_writes_preserve_order_and_deliver_all() {
        let setup = MockSetup::new();
        let (mut mgr, mock) = setup.manager();
        mgr.connect(1, test_addr(4300)).await.unwrap();

        // More frames than one writer batch (64), so several batches drain.
        for i in 0..200u64 {
            mgr.route_owned(1, send_frame(&format!("m{i}")))
                .await
                .unwrap();
        }

        // Closing is ordered behind every queued frame, so a successful
        // disconnect proves the writer drained the whole queue.
        mgr.disconnect(1).await.unwrap();
        assert!(!mgr.is_connected(1));

        let sent = mock.sent_data();
        assert_eq!(sent.len(), 200, "every frame must reach the transport");
        for (i, data) in sent.iter().enumerate() {
            let frame = Frame::decode(data).unwrap();
            assert_eq!(
                frame.payload.as_str().unwrap(),
                format!("m{i}"),
                "frames must stay in enqueue order across batches"
            );
        }
    }

    #[tokio::test]
    async fn stuck_peer_write_does_not_block_other_peers() {
        // Regression for the cross-peer head-of-line blocking finding: a peer
        // whose socket write never completes must not delay routing to a
        // healthy peer, and must not stall the next frame to itself.
        struct StuckConnection;

        #[async_trait::async_trait]
        #[allow(clippy::unused_async_trait_impl)]
        impl TransportConnection for StuckConnection {
            async fn send(&mut self, _frame: &Frame) -> Result<(), TransportError> {
                std::future::pending::<Result<(), TransportError>>().await
            }
            async fn recv(&mut self) -> Result<Frame, TransportError> {
                Err(TransportError::ConnectionClosed)
            }
            async fn close(&mut self) -> Result<(), TransportError> {
                Ok(())
            }
        }

        struct SplitConnector {
            stuck_addr: SocketAddr,
            healthy_sent: Arc<Mutex<Vec<Vec<u8>>>>,
        }

        #[async_trait::async_trait]
        impl TransportConnector for SplitConnector {
            async fn connect(
                &self,
                addr: SocketAddr,
            ) -> Result<Box<dyn TransportConnection>, TransportError> {
                if addr == self.stuck_addr {
                    Ok(Box::new(StuckConnection))
                } else {
                    Ok(Box::new(MockConnection::new(self.healthy_sent.clone())))
                }
            }
        }

        struct ArcSplitConnector(Arc<SplitConnector>);

        #[async_trait::async_trait]
        impl TransportConnector for ArcSplitConnector {
            async fn connect(
                &self,
                addr: SocketAddr,
            ) -> Result<Box<dyn TransportConnection>, TransportError> {
                self.0.connect(addr).await
            }
        }

        let connector = Arc::new(SplitConnector {
            stuck_addr: test_addr(4200),
            healthy_sent: Arc::new(Mutex::new(Vec::new())),
        });
        let healthy_sent = connector.healthy_sent.clone();

        let mut mgr = ConnectionManager::new(Box::new(ArcSplitConnector(connector)));
        mgr.connect(1, test_addr(4200)).await.unwrap();
        mgr.connect(2, test_addr(4201)).await.unwrap();

        tokio::time::timeout(Duration::from_secs(2), async {
            // The first frame is dequeued by peer 1's writer, whose write then
            // hangs forever; `route` must return once it is accepted.
            mgr.route(1, &send_frame("stuck-1")).await.unwrap();
            mgr.route(2, &send_frame("healthy-1")).await.unwrap();
            assert_eq!(healthy_sent.lock().unwrap().len(), 1);
            // Peer 1 is now busy: further frames to it must not wait, and the
            // healthy peer keeps being served.
            mgr.route(1, &send_frame("stuck-2")).await.unwrap();
            mgr.route(2, &send_frame("healthy-2")).await.unwrap();

            // Fill peer 1's bounded queue; once full, routing must report
            // Backlogged (after a bounded wait) instead of blocking, and the
            // healthy peer must still be served afterwards.
            let mut backlogged = false;
            for _ in 0..(PEER_QUEUE_CAPACITY + 4) {
                if mgr.route(1, &send_frame("fill")).await.is_err() {
                    backlogged = true;
                    break;
                }
            }
            assert!(backlogged, "a full per-peer queue must report Backlogged");
            mgr.route(2, &send_frame("healthy-3")).await.unwrap();
        })
        .await
        .expect("a stuck peer must not block routing to a healthy peer");
        assert_eq!(healthy_sent.lock().unwrap().len(), 3);
    }
}
