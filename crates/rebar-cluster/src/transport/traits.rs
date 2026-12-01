use std::net::SocketAddr;

use async_trait::async_trait;

use crate::protocol::Frame;

#[derive(Debug, thiserror::Error)]
pub enum TransportError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("connection closed")]
    ConnectionClosed,
    #[error("declared frame length {declared} exceeds maximum {max}")]
    FrameTooLarge { declared: usize, max: usize },
    #[error("frame error: {0}")]
    Frame(#[from] crate::protocol::FrameError),
}

#[async_trait]
pub trait TransportConnection: Send + Sync {
    async fn send(&mut self, frame: &Frame) -> Result<(), TransportError>;

    /// Send `frames` in order, coalescing them into as few writes as the
    /// transport allows.
    ///
    /// Prefer this over repeated [`Self::send`] calls when several frames are
    /// queued for the same peer: TCP connections disable Nagle's algorithm,
    /// so every `send` leaves as its own segment, while a batch shares one
    /// write. The default implementation sends each frame individually.
    ///
    /// # Errors
    ///
    /// Returns the first error encountered; frames before the failing one may
    /// already have been written.
    async fn send_batch(&mut self, frames: &[Frame]) -> Result<(), TransportError> {
        for frame in frames {
            self.send(frame).await?;
        }
        Ok(())
    }

    async fn recv(&mut self) -> Result<Frame, TransportError>;
    async fn close(&mut self) -> Result<(), TransportError>;
}

#[async_trait]
pub trait TransportListener: Send + Sync {
    type Connection: TransportConnection;
    fn local_addr(&self) -> SocketAddr;
    async fn accept(&self) -> Result<Self::Connection, TransportError>;
}
