use std::net::SocketAddr;

use async_trait::async_trait;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use crate::protocol::frame::{BATCH_FLUSH_BYTES, release_oversized};
use crate::protocol::{Frame, MAX_FRAME_SIZE};
use crate::transport::traits::{TransportConnection, TransportError, TransportListener};

/// Read-ahead buffer per connection, so one `recv` syscall picks up many
/// small frames. Allocated by the first `recv`.
const READ_BUFFER_CAPACITY: usize = 64 * 1024;

/// TCP transport using length-prefixed framing.
///
/// Wire format:
/// ```text
/// ┌──────────┬──────────────┐
/// │ len: u32 │ payload: [u8]│
/// └──────────┴──────────────┘
/// ```
#[derive(Default)]
pub struct TcpTransport;

impl TcpTransport {
    #[must_use]
    pub const fn new() -> Self {
        Self
    }

    /// Create a TCP listener bound to `addr`.
    ///
    /// # Errors
    ///
    /// Returns `TransportError::Io` if the listener cannot be bound to `addr`.
    pub async fn listen(&self, addr: SocketAddr) -> Result<TcpTransportListener, TransportError> {
        let listener = TcpListener::bind(addr).await?;
        // Cache the bound address now (while we can still surface a bind error)
        // so `local_addr` is infallible and cannot panic later.
        let local_addr = listener.local_addr()?;
        Ok(TcpTransportListener {
            inner: listener,
            local_addr,
        })
    }

    /// Connect to a remote TCP endpoint at `addr`.
    ///
    /// # Errors
    ///
    /// Returns `TransportError::Io` if the connection cannot be established
    /// or configured.
    pub async fn connect(&self, addr: SocketAddr) -> Result<TcpConnection, TransportError> {
        TcpConnection::new(TcpStream::connect(addr).await?)
    }
}

pub struct TcpTransportListener {
    inner: TcpListener,
    local_addr: SocketAddr,
}

#[async_trait]
impl TransportListener for TcpTransportListener {
    type Connection = TcpConnection;

    fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    async fn accept(&self) -> Result<Self::Connection, TransportError> {
        let (stream, _addr) = self.inner.accept().await?;
        TcpConnection::new(stream)
    }
}

/// A framed TCP connection.
///
/// Nagle's algorithm is disabled, so every [`send`](TransportConnection::send)
/// leaves at once as one write, typically one TCP segment: the right trade for
/// request/reply latency, but a poor one for streams of frames. Sent frame by
/// frame, a stream runs at under half the throughput of Nagle-coalesced writes
/// (about 55% fewer frames per second on loopback). Streaming callers
/// should queue frames and hand them to
/// [`send_batch`](TransportConnection::send_batch), which coalesces them into
/// a single write; the connection manager's per-peer writer does this.
///
/// Reads go through a 64 KiB read-ahead buffer, allocated by the first
/// [`recv`](TransportConnection::recv) so a connection that only sends never
/// pays for it. `recv` is cancel-safe: a call dropped mid-frame resumes where
/// it stopped.
pub struct TcpConnection {
    stream: TcpStream,
    /// Bytes read from the socket ahead of the frame being assembled.
    read_ahead: ReadAhead,
    /// Reused encode buffer holding the length-prefixed frames of one write.
    write_buf: Vec<u8>,
    /// Length prefix of the frame being received.
    read_prefix: [u8; 4],
    /// Reused buffer for the body of the frame being received.
    read_buf: Vec<u8>,
    /// Bytes of the frame being received (prefix, then body) read so far.
    read_filled: usize,
}

impl TcpConnection {
    /// Wrap a connected socket. Nagle's algorithm is turned off because each
    /// write already carries whole frames: delaying it only adds latency, up
    /// to a 40 ms delayed-ACK stall per round trip on request/reply traffic.
    fn new(stream: TcpStream) -> Result<Self, TransportError> {
        stream.set_nodelay(true)?;
        Ok(Self {
            stream,
            read_ahead: ReadAhead::default(),
            write_buf: Vec::new(),
            read_prefix: [0; 4],
            read_buf: Vec::new(),
            read_filled: 0,
        })
    }

    /// Write out, then clear, the frames encoded into `write_buf`.
    async fn write_pending(&mut self) -> Result<(), TransportError> {
        let written = self.stream.write_all(&self.write_buf).await;
        self.write_buf.clear();
        release_oversized(&mut self.write_buf);
        written.map_err(TransportError::Io)
    }
}

/// Bytes read from the socket ahead of the frame being assembled.
#[derive(Default)]
struct ReadAhead {
    /// Empty until the first refill, then [`READ_BUFFER_CAPACITY`] bytes.
    buf: Vec<u8>,
    /// Unconsumed bytes are `buf[start..end]`.
    start: usize,
    end: usize,
}

impl ReadAhead {
    /// Copy buffered bytes into `dst`, refilling from `stream` when none are
    /// left; `Ok(0)` means the peer closed its side. A read at least as large
    /// as the buffer goes straight into `dst`. Cancel-safe: a refill only
    /// becomes visible once it completes.
    async fn read(&mut self, stream: &mut TcpStream, dst: &mut [u8]) -> std::io::Result<usize> {
        if self.start == self.end {
            if dst.len() >= READ_BUFFER_CAPACITY {
                return stream.read(dst).await;
            }
            if self.buf.is_empty() {
                self.buf = vec![0; READ_BUFFER_CAPACITY];
            }
            self.end = stream.read(&mut self.buf).await?;
            self.start = 0;
        }
        let n = dst.len().min(self.end - self.start);
        dst[..n].copy_from_slice(&self.buf[self.start..self.start + n]);
        self.start += n;
        Ok(n)
    }
}

#[async_trait]
impl TransportConnection for TcpConnection {
    /// Send one frame as one write, pushed out immediately. To stream frames,
    /// use [`send_batch`](TransportConnection::send_batch) instead: see
    /// [`TcpConnection`] for the throughput cost of frame-by-frame sends.
    async fn send(&mut self, frame: &Frame) -> Result<(), TransportError> {
        self.write_buf.clear();
        frame.encode_into(&mut self.write_buf, true)?;
        self.write_pending().await
    }

    async fn send_batch(&mut self, frames: &[Frame]) -> Result<(), TransportError> {
        self.write_buf.clear();
        for frame in frames {
            frame.encode_into(&mut self.write_buf, true)?;
            if self.write_buf.len() >= BATCH_FLUSH_BYTES {
                self.write_pending().await?;
            }
        }
        self.write_pending().await
    }

    async fn recv(&mut self) -> Result<Frame, TransportError> {
        loop {
            if self.read_filled >= 4 {
                let len = u32::from_be_bytes(self.read_prefix) as usize;
                // Reject an oversized length prefix BEFORE allocating, so a
                // peer cannot force a multi-gigabyte allocation (remote OOM/DoS).
                if len > MAX_FRAME_SIZE {
                    return Err(TransportError::FrameTooLarge {
                        declared: len,
                        max: MAX_FRAME_SIZE,
                    });
                }
                self.read_buf.resize(len, 0);
                if self.read_filled == 4 + len {
                    self.read_filled = 0;
                    let frame = Frame::decode(&self.read_buf);
                    release_oversized(&mut self.read_buf);
                    return Ok(frame?);
                }
            }
            let unread = if self.read_filled < 4 {
                &mut self.read_prefix[self.read_filled..]
            } else {
                &mut self.read_buf[self.read_filled - 4..]
            };
            // `read` is cancel-safe and progress lives in `self`, so dropping
            // this future between reads loses nothing.
            match self.read_ahead.read(&mut self.stream, unread).await? {
                0 if self.read_filled < 4 => return Err(TransportError::ConnectionClosed),
                0 => return Err(TransportError::Io(std::io::ErrorKind::UnexpectedEof.into())),
                n => self.read_filled += n,
            }
        }
    }

    async fn close(&mut self) -> Result<(), TransportError> {
        self.stream.shutdown().await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{Frame, MsgType};

    #[tokio::test]
    async fn connect_and_send_frame() {
        let transport = TcpTransport::new();
        let listener = transport
            .listen("127.0.0.1:0".parse().unwrap())
            .await
            .unwrap();
        let addr = listener.local_addr();
        let server = tokio::spawn(async move {
            let mut conn = listener.accept().await.unwrap();
            conn.recv().await.unwrap()
        });
        let mut client = transport.connect(addr).await.unwrap();
        let frame = Frame {
            version: 1,
            msg_type: MsgType::Heartbeat,
            request_id: 0,
            header: rmpv::Value::Nil,
            payload: rmpv::Value::Nil,
        };
        client.send(&frame).await.unwrap();
        client.close().await.unwrap();
        let received = server.await.unwrap();
        assert_eq!(received.msg_type, MsgType::Heartbeat);
    }

    #[tokio::test]
    async fn bidirectional_echo() {
        let transport = TcpTransport::new();
        let listener = transport
            .listen("127.0.0.1:0".parse().unwrap())
            .await
            .unwrap();
        let addr = listener.local_addr();
        let server = tokio::spawn(async move {
            let mut conn = listener.accept().await.unwrap();
            let frame = conn.recv().await.unwrap();
            conn.send(&frame).await.unwrap();
        });
        let mut client = transport.connect(addr).await.unwrap();
        let frame = Frame {
            version: 1,
            msg_type: MsgType::Send,
            request_id: 42,
            header: rmpv::Value::Nil,
            payload: rmpv::Value::String("ping".into()),
        };
        client.send(&frame).await.unwrap();
        let response = client.recv().await.unwrap();
        assert_eq!(response.request_id, 42);
        assert_eq!(response.payload, rmpv::Value::String("ping".into()));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn multiple_frames_sequential() {
        let transport = TcpTransport::new();
        let listener = transport
            .listen("127.0.0.1:0".parse().unwrap())
            .await
            .unwrap();
        let addr = listener.local_addr();
        let server = tokio::spawn(async move {
            let mut conn = listener.accept().await.unwrap();
            let mut frames = Vec::new();
            for _ in 0..5 {
                frames.push(conn.recv().await.unwrap());
            }
            frames
        });
        let mut client = transport.connect(addr).await.unwrap();
        for i in 0..5u64 {
            client
                .send(&Frame {
                    version: 1,
                    msg_type: MsgType::Send,
                    request_id: i,
                    header: rmpv::Value::Nil,
                    payload: rmpv::Value::Integer(i.into()),
                })
                .await
                .unwrap();
        }
        let frames = server.await.unwrap();
        assert_eq!(frames.len(), 5);
        for (i, f) in frames.iter().enumerate() {
            assert_eq!(f.request_id, i as u64);
        }
    }

    #[tokio::test]
    async fn large_frame() {
        let transport = TcpTransport::new();
        let listener = transport
            .listen("127.0.0.1:0".parse().unwrap())
            .await
            .unwrap();
        let addr = listener.local_addr();
        let server = tokio::spawn(async move {
            let mut conn = listener.accept().await.unwrap();
            conn.recv().await.unwrap()
        });
        let mut client = transport.connect(addr).await.unwrap();
        let big = "x".repeat(1_000_000);
        client
            .send(&Frame {
                version: 1,
                msg_type: MsgType::Send,
                request_id: 0,
                header: rmpv::Value::Nil,
                payload: rmpv::Value::String(big.into()),
            })
            .await
            .unwrap();
        let received = server.await.unwrap();
        assert_eq!(received.payload.as_str().unwrap().len(), 1_000_000);
    }

    #[tokio::test]
    async fn recv_after_close_returns_error() {
        let transport = TcpTransport::new();
        let listener = transport
            .listen("127.0.0.1:0".parse().unwrap())
            .await
            .unwrap();
        let addr = listener.local_addr();
        let server = tokio::spawn(async move {
            let mut conn = listener.accept().await.unwrap();
            let result = conn.recv().await;
            assert!(result.is_err());
        });
        let mut client = transport.connect(addr).await.unwrap();
        client.close().await.unwrap();
        server.await.unwrap();
    }

    #[tokio::test]
    async fn multiple_clients() {
        let transport = TcpTransport::new();
        let listener = transport
            .listen("127.0.0.1:0".parse().unwrap())
            .await
            .unwrap();
        let addr = listener.local_addr();
        let server = tokio::spawn(async move {
            let mut conn1 = listener.accept().await.unwrap();
            let mut conn2 = listener.accept().await.unwrap();
            let f1 = conn1.recv().await.unwrap();
            let f2 = conn2.recv().await.unwrap();
            (f1.request_id, f2.request_id)
        });
        let mut c1 = transport.connect(addr).await.unwrap();
        let mut c2 = transport.connect(addr).await.unwrap();
        c1.send(&Frame {
            version: 1,
            msg_type: MsgType::Send,
            request_id: 100,
            header: rmpv::Value::Nil,
            payload: rmpv::Value::Nil,
        })
        .await
        .unwrap();
        c2.send(&Frame {
            version: 1,
            msg_type: MsgType::Send,
            request_id: 200,
            header: rmpv::Value::Nil,
            payload: rmpv::Value::Nil,
        })
        .await
        .unwrap();
        let (r1, r2) = server.await.unwrap();
        let mut ids = vec![r1, r2];
        ids.sort_unstable();
        assert_eq!(ids, vec![100, 200]);
    }

    #[tokio::test]
    async fn high_throughput() {
        let transport = TcpTransport::new();
        let listener = transport
            .listen("127.0.0.1:0".parse().unwrap())
            .await
            .unwrap();
        let addr = listener.local_addr();
        let count = 1000u64;
        let server = tokio::spawn(async move {
            let mut conn = listener.accept().await.unwrap();
            let mut received = 0u64;
            for _ in 0..count {
                conn.recv().await.unwrap();
                received += 1;
            }
            received
        });
        let mut client = transport.connect(addr).await.unwrap();
        for i in 0..count {
            client
                .send(&Frame {
                    version: 1,
                    msg_type: MsgType::Heartbeat,
                    request_id: i,
                    header: rmpv::Value::Nil,
                    payload: rmpv::Value::Nil,
                })
                .await
                .unwrap();
        }
        let received = server.await.unwrap();
        assert_eq!(received, count);
    }

    #[tokio::test]
    async fn connect_to_invalid_address_returns_error() {
        let transport = TcpTransport::new();
        let result = transport.connect("127.0.0.1:1".parse().unwrap()).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn recv_rejects_oversized_length_prefix() {
        // A peer that sends FF FF FF FF as the length prefix must be rejected
        // BEFORE any ~4 GiB buffer is allocated. We assert recv returns
        // FrameTooLarge promptly without the test exhausting memory.
        let transport = TcpTransport::new();
        let listener = transport
            .listen("127.0.0.1:0".parse().unwrap())
            .await
            .unwrap();
        let addr = listener.local_addr();
        let server = tokio::spawn(async move {
            let mut conn = listener.accept().await.unwrap();
            conn.recv().await
        });
        let mut attacker = TcpStream::connect(addr).await.unwrap();
        attacker.write_all(&u32::MAX.to_be_bytes()).await.unwrap();
        attacker.flush().await.unwrap();

        let result = tokio::time::timeout(std::time::Duration::from_secs(5), server)
            .await
            .expect("recv hung — oversized length likely triggered a huge allocation")
            .unwrap();
        match result {
            Err(TransportError::FrameTooLarge { declared, max }) => {
                assert_eq!(declared, u32::MAX as usize);
                assert_eq!(max, crate::protocol::MAX_FRAME_SIZE);
            }
            other => panic!("expected FrameTooLarge, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn listener_local_addr() {
        let transport = TcpTransport::new();
        let listener = transport
            .listen("127.0.0.1:0".parse().unwrap())
            .await
            .unwrap();
        let addr = listener.local_addr();
        assert_eq!(
            addr.ip(),
            std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)
        );
        assert_ne!(addr.port(), 0);
    }

    #[tokio::test]
    async fn send_batch_delivers_in_order_across_flushes() {
        let transport = TcpTransport::new();
        let listener = transport
            .listen("127.0.0.1:0".parse().unwrap())
            .await
            .unwrap();
        let addr = listener.local_addr();
        // ~650 KB of frames: one batch spans several mid-batch flushes.
        let count = 3000u64;
        let server = tokio::spawn(async move {
            let mut conn = listener.accept().await.unwrap();
            let mut ids = Vec::new();
            for _ in 0..=count {
                ids.push(conn.recv().await.unwrap().request_id);
            }
            ids
        });
        let frame = |request_id| Frame {
            version: 1,
            msg_type: MsgType::Send,
            request_id,
            header: rmpv::Value::Nil,
            payload: rmpv::Value::Binary(vec![7; 200]),
        };
        let mut client = transport.connect(addr).await.unwrap();
        let batch: Vec<Frame> = (0..count).map(frame).collect();
        client.send_batch(&batch).await.unwrap();
        // An empty batch writes nothing; the next frame still arrives intact.
        client.send_batch(&[]).await.unwrap();
        client.send(&frame(count)).await.unwrap();
        assert_eq!(server.await.unwrap(), (0..=count).collect::<Vec<_>>());
    }

    #[tokio::test]
    async fn recv_resumes_after_cancellation_mid_frame() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut conn = TcpTransport::new()
            .connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let (mut peer, _) = listener.accept().await.unwrap();
        let mut wire = Vec::new();
        for request_id in [1, 2] {
            Frame {
                version: 1,
                msg_type: MsgType::Send,
                request_id,
                header: rmpv::Value::Nil,
                payload: rmpv::Value::Binary(vec![5; 1000]),
            }
            .encode_into(&mut wire, true)
            .unwrap();
        }
        // The first frame's prefix and part of its body, then cancel the recv
        // still waiting for the rest.
        peer.write_all(&wire[..600]).await.unwrap();
        let cancelled =
            tokio::time::timeout(std::time::Duration::from_millis(50), conn.recv()).await;
        assert!(
            cancelled.is_err(),
            "recv must still be waiting for the body"
        );
        peer.write_all(&wire[600..]).await.unwrap();
        assert_eq!(conn.recv().await.unwrap().request_id, 1);
        assert_eq!(conn.recv().await.unwrap().request_id, 2);
    }
}
