use std::net::SocketAddr;
use std::pin::pin;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use crate::protocol::frame::{BATCH_FLUSH_BYTES, release_oversized};
use crate::protocol::{Frame, MAX_FRAME_SIZE};
use crate::transport::traits::{TransportConnection, TransportError, TransportListener};
use async_trait::async_trait;
use bytes::Bytes;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use sha2::{Digest, Sha256};

/// SHA-256 fingerprint of a DER-encoded certificate.
pub type CertHash = [u8; 32];

/// Datagram each side sends when its connection comes up, announcing that its
/// receive path reads any number of frames per stream.
///
/// A sender starts out with one frame per finished stream, the layout every
/// release reads, and moves to one long-lived stream only after the peer's
/// announcement arrives. Releases without persistent streams never announce,
/// so they keep receiving exactly the layout they understand: no frame is lost
/// and none is ever sent twice.
const PERSISTENT_STREAMS_ANNOUNCEMENT: &[u8] = b"rebar: persistent frame streams";

/// Re-announcements a receiver may send while the peer keeps opening one
/// stream per frame: datagrams are unreliable, so the first announcement can
/// be lost. Bounded, because a peer on an older release never switches.
const ANNOUNCEMENT_RETRIES: u8 = 8;

/// How long `close` waits for the peer to acknowledge frames already written:
/// closing a QUIC connection discards stream data still in flight.
const CLOSE_FLUSH_TIMEOUT: Duration = Duration::from_secs(1);

/// Generate a self-signed certificate for node-to-node QUIC transport.
///
/// Returns the DER-encoded certificate, its PKCS8 private key, and a SHA-256
/// fingerprint, or a [`TransportError`] if the underlying key/certificate
/// generation fails.
///
/// # Errors
///
/// Returns `TransportError::Io` if certificate generation fails.
pub fn try_generate_self_signed_cert()
-> Result<(CertificateDer<'static>, PrivateKeyDer<'static>, CertHash), TransportError> {
    let certified_key = rcgen::generate_simple_self_signed(vec!["rebar-node".to_string()])
        .map_err(|e| TransportError::Io(std::io::Error::other(e)))?;

    let cert_der = certified_key.cert.der().clone();
    let key_der = PrivatePkcs8KeyDer::from(certified_key.key_pair.serialize_der());

    let hash = cert_fingerprint(&cert_der);

    Ok((cert_der, PrivateKeyDer::Pkcs8(key_der), hash))
}

/// Generate a self-signed certificate for node-to-node QUIC transport.
///
/// Returns the DER-encoded certificate, its PKCS8 private key, and a SHA-256 fingerprint.
///
/// This is a convenience wrapper around [`try_generate_self_signed_cert`] for
/// callers (e.g. tests, startup paths) that treat key generation failure as
/// fatal. Prefer [`try_generate_self_signed_cert`] on any peer-facing path.
///
/// # Panics
///
/// Panics if certificate generation fails.
#[must_use]
pub fn generate_self_signed_cert() -> (CertificateDer<'static>, PrivateKeyDer<'static>, CertHash) {
    try_generate_self_signed_cert().expect("certificate generation failed")
}

/// Compute the SHA-256 fingerprint of a DER-encoded certificate.
#[must_use]
pub fn cert_fingerprint(cert: &CertificateDer<'_>) -> CertHash {
    let mut hasher = Sha256::new();
    hasher.update(cert.as_ref());
    hasher.finalize().into()
}

// ---------------------------------------------------------------------------
// QUIC Transport
// ---------------------------------------------------------------------------

/// QUIC transport carrying length-prefixed frames between nodes.
///
/// Connections start with one frame per stream and move to one long-lived
/// stream per direction once the peer announces support (see
/// [`QuicConnection`]), so nodes on older releases interoperate.
///
/// Connections this transport dials share one client endpoint (a UDP socket
/// and its driver task), bound by the first [`connect`](Self::connect). The
/// driver task runs on the Tokio runtime current at that call, so dial only
/// while that runtime is alive: once it shuts down, the endpoint stops and
/// later dials through this transport fail.
pub struct QuicTransport {
    cert: CertificateDer<'static>,
    key: PrivateKeyDer<'static>,
    /// Client endpoint shared by every connection this transport dials, bound
    /// on first use: one UDP socket and driver task rather than one per peer.
    client_endpoint: Mutex<Option<quinn::Endpoint>>,
}

impl QuicTransport {
    #[must_use]
    pub const fn new(cert: CertificateDer<'static>, key: PrivateKeyDer<'static>) -> Self {
        Self {
            cert,
            key,
            client_endpoint: Mutex::new(None),
        }
    }

    /// Create a QUIC server endpoint bound to `addr`.
    ///
    /// # Errors
    ///
    /// Returns `TransportError::Io` if the TLS configuration is invalid or
    /// the endpoint cannot be bound to `addr`.
    pub async fn listen(&self, addr: SocketAddr) -> Result<QuicListener, TransportError> {
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let server_crypto = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|e| TransportError::Io(std::io::Error::other(e)))?
            .with_no_client_auth()
            .with_single_cert(vec![self.cert.clone()], self.key.clone_key())
            .map_err(|e| TransportError::Io(std::io::Error::other(e)))?;

        let server_config = quinn::ServerConfig::with_crypto(Arc::new(
            quinn::crypto::rustls::QuicServerConfig::try_from(server_crypto)
                .map_err(|e| TransportError::Io(std::io::Error::other(e)))?,
        ));

        let socket = tokio::net::UdpSocket::bind(addr)
            .await
            .map_err(TransportError::Io)?;
        let endpoint = quinn::Endpoint::new(
            quinn::EndpointConfig::default(),
            Some(server_config),
            socket.into_std().map_err(TransportError::Io)?,
            Arc::new(quinn::TokioRuntime),
        )
        .map_err(TransportError::Io)?;

        // Cache the bound address now so `local_addr` is infallible.
        let local_addr = endpoint.local_addr().map_err(TransportError::Io)?;

        Ok(QuicListener {
            endpoint,
            local_addr,
        })
    }

    /// Connect to a remote QUIC endpoint, verifying the server certificate fingerprint.
    ///
    /// # Errors
    ///
    /// Returns `TransportError::Io` if the TLS configuration is invalid, the
    /// connection cannot be initiated, or the handshake fails (including a
    /// certificate fingerprint mismatch).
    pub async fn connect(
        &self,
        addr: SocketAddr,
        expected_cert_hash: CertHash,
    ) -> Result<QuicConnection, TransportError> {
        self.dial(addr, fingerprint_client_config(expected_cert_hash)?)
            .await
    }

    /// Dial `addr` from the shared client endpoint.
    async fn dial(
        &self,
        addr: SocketAddr,
        config: quinn::ClientConfig,
    ) -> Result<QuicConnection, TransportError> {
        let endpoint = self.client_endpoint()?;
        let connection = endpoint
            .connect_with(config, addr, "rebar-node")
            .map_err(|e| TransportError::Io(std::io::Error::other(e)))?
            .await
            .map_err(|e| TransportError::Io(std::io::Error::other(e)))?;
        Ok(QuicConnection::new(connection, Some(endpoint)))
    }

    /// The shared client endpoint, bound on first use.
    fn client_endpoint(&self) -> Result<quinn::Endpoint, TransportError> {
        let mut slot = self
            .client_endpoint
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(endpoint) = slot.as_ref() {
            return Ok(endpoint.clone());
        }
        let local_addr = SocketAddr::from((std::net::Ipv4Addr::UNSPECIFIED, 0));
        let endpoint = quinn::Endpoint::client(local_addr)
            .map_err(|e| TransportError::Io(std::io::Error::other(e)))?;
        Ok(slot.insert(endpoint).clone())
    }
}

/// Client TLS configuration that accepts only a server presenting the
/// certificate with `expected_cert_hash` and proving possession of its key.
fn fingerprint_client_config(
    expected_cert_hash: CertHash,
) -> Result<quinn::ClientConfig, TransportError> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let verifier = Arc::new(FingerprintVerifier {
        expected_cert_hash,
        provider: provider.clone(),
    });

    let client_crypto = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| TransportError::Io(std::io::Error::other(e)))?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth();

    Ok(quinn::ClientConfig::new(Arc::new(
        quinn::crypto::rustls::QuicClientConfig::try_from(client_crypto)
            .map_err(|e| TransportError::Io(std::io::Error::other(e)))?,
    )))
}

// ---------------------------------------------------------------------------
// QuicTransportConnector
// ---------------------------------------------------------------------------

/// A [`crate::connection::manager::TransportConnector`] implementation backed
/// by QUIC.
///
/// Every connection is dialed from one shared client endpoint (a single UDP
/// socket) with one TLS client configuration, both created on first use;
/// each dial verifies the remote certificate fingerprint. As with
/// [`QuicTransport`], the endpoint's driver task runs on the Tokio runtime of
/// the first dial, so the connector must only dial while that runtime is
/// alive.
pub struct QuicTransportConnector {
    transport: QuicTransport,
    expected_cert_hash: CertHash,
    /// Client TLS configuration for `expected_cert_hash`, built on first use.
    client_config: OnceLock<quinn::ClientConfig>,
}

impl QuicTransportConnector {
    #[must_use]
    pub const fn new(
        cert: CertificateDer<'static>,
        key: PrivateKeyDer<'static>,
        expected_cert_hash: CertHash,
    ) -> Self {
        Self {
            transport: QuicTransport::new(cert, key),
            expected_cert_hash,
            client_config: OnceLock::new(),
        }
    }

    /// The client TLS configuration, built on first use.
    fn client_config(&self) -> Result<quinn::ClientConfig, TransportError> {
        if let Some(config) = self.client_config.get() {
            return Ok(config.clone());
        }
        let config = fingerprint_client_config(self.expected_cert_hash)?;
        Ok(self.client_config.get_or_init(|| config).clone())
    }
}

#[async_trait]
impl crate::connection::manager::TransportConnector for QuicTransportConnector {
    async fn connect(
        &self,
        addr: SocketAddr,
    ) -> Result<Box<dyn TransportConnection>, TransportError> {
        let conn = self.transport.dial(addr, self.client_config()?).await?;
        Ok(Box::new(conn))
    }
}

// ---------------------------------------------------------------------------
// QuicListener
// ---------------------------------------------------------------------------

pub struct QuicListener {
    endpoint: quinn::Endpoint,
    local_addr: SocketAddr,
}

#[async_trait]
impl TransportListener for QuicListener {
    type Connection = QuicConnection;

    fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    async fn accept(&self) -> Result<Self::Connection, TransportError> {
        let incoming = self
            .endpoint
            .accept()
            .await
            .ok_or(TransportError::ConnectionClosed)?;

        let connection = incoming
            .await
            .map_err(|e| TransportError::Io(std::io::Error::other(e)))?;

        Ok(QuicConnection::new(connection, None))
    }
}

// ---------------------------------------------------------------------------
// QuicConnection
// ---------------------------------------------------------------------------

/// A framed QUIC connection.
///
/// Frames travel length-prefixed on unidirectional streams. A connection
/// starts out sending one frame per finished stream, the layout every release
/// reads. Once the peer announces, in a datagram, that it reads many frames
/// per stream, later frames share one long-lived stream, which avoids
/// per-frame stream setup. Peers on older releases never announce and keep
/// receiving one frame per stream, so mixed-version clusters lose nothing.
///
/// Receiving reads each inbound stream to its end before taking the next, so
/// frames arrive in order whichever layout the peer sends.
/// [`recv`](TransportConnection::recv) is cancel-safe: a call dropped
/// mid-frame resumes where it stopped. [`close`](TransportConnection::close)
/// first waits, for at most one second, for the peer to acknowledge frames
/// already written.
pub struct QuicConnection {
    connection: quinn::Connection,
    /// Whether the peer announced that it reads many frames per stream.
    peer_reads_persistent: bool,
    /// Long-lived outbound stream, opened by the first send after the peer's
    /// announcement.
    send_stream: Option<quinn::SendStream>,
    /// Most recent single-frame stream, kept so `close` can wait for its
    /// delivery.
    last_single_stream: Option<quinn::SendStream>,
    /// Inbound frame stream currently being read.
    recv_stream: Option<quinn::RecvStream>,
    /// Re-announcements still allowed; see [`ANNOUNCEMENT_RETRIES`].
    announcements_left: u8,
    /// Reused encode buffer holding the length-prefixed frames of one write.
    write_buf: Vec<u8>,
    /// Set while a write to `send_stream` is in flight, so it is still set at
    /// the next send if that write's future was dropped part-way through a
    /// frame.
    send_interrupted: bool,
    /// Length prefix of the frame being received.
    read_prefix: [u8; 4],
    /// Reused buffer for the body of the frame being received.
    read_buf: Vec<u8>,
    /// Bytes of the frame being received (prefix, then body) read so far.
    read_filled: usize,
    /// Keeps a dialed connection's client endpoint alive.
    _endpoint: Option<quinn::Endpoint>,
}

impl QuicConnection {
    fn new(connection: quinn::Connection, endpoint: Option<quinn::Endpoint>) -> Self {
        let conn = Self {
            connection,
            peer_reads_persistent: false,
            send_stream: None,
            last_single_stream: None,
            recv_stream: None,
            announcements_left: ANNOUNCEMENT_RETRIES,
            write_buf: Vec::new(),
            send_interrupted: false,
            read_prefix: [0; 4],
            read_buf: Vec::new(),
            read_filled: 0,
            _endpoint: endpoint,
        };
        conn.announce_persistent_streams();
        conn
    }

    /// Tell the peer this side reads many frames per stream. A lost or
    /// refused datagram only keeps the peer on one frame per stream.
    fn announce_persistent_streams(&self) {
        let _ = self
            .connection
            .send_datagram(Bytes::from_static(PERSISTENT_STREAMS_ANNOUNCEMENT));
    }

    /// Whether the peer reads many frames per stream, recording its
    /// announcement if one has arrived since the last check. Never waits.
    fn check_peer_announcement(&mut self) -> bool {
        if self.peer_reads_persistent {
            return true;
        }
        let mut cx = Context::from_waker(Waker::noop());
        loop {
            let read = pin!(self.connection.read_datagram());
            match read.poll(&mut cx) {
                Poll::Ready(Ok(datagram)) if datagram == PERSISTENT_STREAMS_ANNOUNCEMENT => {
                    self.peer_reads_persistent = true;
                    return true;
                }
                // Not ours to interpret; keep looking.
                Poll::Ready(Ok(_)) => {}
                Poll::Ready(Err(_)) | Poll::Pending => return false,
            }
        }
    }

    /// Drop the inbound stream after it failed or lost its framing; the next
    /// `recv` starts a fresh frame on the peer's next stream.
    fn abandon_recv_stream(&mut self) {
        self.recv_stream = None;
        self.read_filled = 0;
        release_oversized(&mut self.read_buf);
    }

    /// Write out, then clear, the frames encoded into `write_buf`.
    async fn write_pending(&mut self) -> Result<(), TransportError> {
        if self.write_buf.is_empty() {
            return Ok(());
        }
        let written = if self.check_peer_announcement() {
            self.write_persistent_stream().await
        } else {
            self.write_single_frame_streams().await
        };
        self.write_buf.clear();
        release_oversized(&mut self.write_buf);
        written
    }

    /// Send each frame in `write_buf` on its own stream, finished after the
    /// frame: the layout every release reads.
    async fn write_single_frame_streams(&mut self) -> Result<(), TransportError> {
        let mut unsent = self.write_buf.as_slice();
        while let Some(prefix) = unsent.first_chunk::<4>() {
            let (frame, rest) = unsent.split_at(4 + u32::from_be_bytes(*prefix) as usize);
            let mut stream = self
                .connection
                .open_uni()
                .await
                .map_err(|e| TransportError::Io(std::io::Error::other(e)))?;
            stream
                .write_all(frame)
                .await
                .map_err(|e| TransportError::Io(std::io::Error::other(e)))?;
            stream
                .finish()
                .map_err(|e| TransportError::Io(std::io::Error::other(e)))?;
            self.last_single_stream = Some(stream);
            unsent = rest;
        }
        Ok(())
    }

    /// Write `write_buf` to the long-lived outbound stream, opening it on
    /// first use.
    async fn write_persistent_stream(&mut self) -> Result<(), TransportError> {
        if self.send_interrupted {
            // The previous send was cancelled part-way through a frame.
            // Finishing its stream still delivers every complete frame before
            // that one (the peer rejects only the truncated frame); carry on
            // with a fresh stream.
            if let Some(mut stream) = self.send_stream.take() {
                let _ = stream.finish();
            }
            self.send_interrupted = false;
        }
        let stream = match &mut self.send_stream {
            Some(stream) => stream,
            None => self.send_stream.insert(
                self.connection
                    .open_uni()
                    .await
                    .map_err(|e| TransportError::Io(std::io::Error::other(e)))?,
            ),
        };
        self.send_interrupted = true;
        let written = stream.write_all(&self.write_buf).await;
        self.send_interrupted = false;
        if let Err(e) = written {
            // A partly written frame would corrupt the framing of everything
            // after it on this stream: abandon the stream so the next send
            // opens a fresh one.
            if let Some(mut stream) = self.send_stream.take() {
                let _ = stream.reset(0u32.into());
            }
            return Err(TransportError::Io(std::io::Error::other(e)));
        }
        Ok(())
    }
}

#[async_trait]
impl TransportConnection for QuicConnection {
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
            let stream = match &mut self.recv_stream {
                Some(stream) => stream,
                None => self.recv_stream.insert(
                    self.connection
                        .accept_uni()
                        .await
                        .map_err(|e| TransportError::Io(std::io::Error::other(e)))?,
                ),
            };
            if self.read_filled >= 4 {
                let len = u32::from_be_bytes(self.read_prefix) as usize;
                // Reject an oversized length prefix BEFORE allocating, so a
                // peer cannot force a multi-gigabyte allocation (remote
                // OOM/DoS). The stream's framing is lost, so it is abandoned.
                if len > MAX_FRAME_SIZE {
                    self.abandon_recv_stream();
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
            match stream.read(unread).await {
                Ok(Some(n)) => self.read_filled += n,
                // The peer finished this stream cleanly between frames, as a
                // peer still sending one frame per stream does after every
                // frame: re-announce (bounded) in case our announcement was
                // lost, and continue on its next stream.
                Ok(None) if self.read_filled == 0 => {
                    self.recv_stream = None;
                    if self.announcements_left > 0 {
                        self.announcements_left -= 1;
                        self.announce_persistent_streams();
                    }
                }
                Ok(None) => {
                    self.abandon_recv_stream();
                    return Err(TransportError::Io(std::io::ErrorKind::UnexpectedEof.into()));
                }
                Err(e) => {
                    self.abandon_recv_stream();
                    return Err(TransportError::Io(std::io::Error::other(e)));
                }
            }
        }
    }

    async fn close(&mut self) -> Result<(), TransportError> {
        // Closing the connection discards stream data still in flight, so
        // first give the peer a bounded chance to acknowledge what was
        // written. Finishing the long-lived stream also completes it when a
        // cancelled send left a truncated frame (the peer rejects just that
        // frame).
        if let Some(stream) = &mut self.send_stream {
            let _ = stream.finish();
        }
        if let Some(stream) = self
            .send_stream
            .take()
            .or_else(|| self.last_single_stream.take())
        {
            let _ = tokio::time::timeout(CLOSE_FLUSH_TIMEOUT, stream.stopped()).await;
        }
        self.connection.close(0u32.into(), b"done");
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// FingerprintVerifier — custom rustls ServerCertVerifier
// ---------------------------------------------------------------------------

/// Verifies a server certificate by pinning its SHA-256 fingerprint AND proving
/// that the peer possesses the corresponding private key.
///
/// The fingerprint is computed over the *public* certificate, which is sent in
/// the clear during the handshake; pinning it alone is NOT authentication, since
/// an attacker can replay that public cert with a different key pair. We
/// therefore also delegate the handshake-signature checks to the real rustls
/// crypto provider (`verify_tls12_signature` / `verify_tls13_signature`), which
/// verify the signature against the certificate's public key — proving
/// possession of the matching private key and closing the MITM bypass.
#[derive(Debug)]
struct FingerprintVerifier {
    expected_cert_hash: CertHash,
    provider: Arc<rustls::crypto::CryptoProvider>,
}

impl rustls::client::danger::ServerCertVerifier for FingerprintVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        let fingerprint = cert_fingerprint(end_entity);
        if fingerprint == self.expected_cert_hash {
            Ok(rustls::client::danger::ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::General(
                "certificate fingerprint mismatch".to_string(),
            ))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generate_cert_returns_valid_cert() {
        let (cert, key, hash) = generate_self_signed_cert();
        assert!(!cert.is_empty());
        match &key {
            PrivateKeyDer::Pkcs8(k) => assert_ne!(k.secret_pkcs8_der(), []),
            _ => panic!("expected PKCS8 key"),
        }
        assert_ne!(hash, [0u8; 32]);
    }

    #[test]
    fn cert_fingerprint_is_deterministic() {
        let (cert, _, hash1) = generate_self_signed_cert();
        let hash2 = cert_fingerprint(&cert);
        assert_eq!(hash1, hash2);
    }

    #[test]
    fn different_certs_have_different_fingerprints() {
        let (_, _, hash1) = generate_self_signed_cert();
        let (_, _, hash2) = generate_self_signed_cert();
        assert_ne!(hash1, hash2);
    }

    #[tokio::test]
    async fn quic_send_recv_single_frame() {
        use crate::protocol::{Frame, MsgType};
        use crate::transport::traits::{TransportConnection, TransportListener};

        let (cert, key, hash) = generate_self_signed_cert();
        let transport = QuicTransport::new(cert, key);
        let listener = transport
            .listen("127.0.0.1:0".parse().unwrap())
            .await
            .unwrap();
        let addr = listener.local_addr();

        let server = tokio::spawn(async move {
            let mut conn = listener.accept().await.unwrap();
            conn.recv().await.unwrap()
        });

        let mut client = transport.connect(addr, hash).await.unwrap();
        let frame = Frame {
            version: 1,
            msg_type: MsgType::Heartbeat,
            request_id: 0,
            header: rmpv::Value::Nil,
            payload: rmpv::Value::Nil,
        };
        client.send(&frame).await.unwrap();

        let received = server.await.unwrap();
        assert_eq!(received.msg_type, MsgType::Heartbeat);
        assert_eq!(received.version, 1);
    }

    #[tokio::test]
    async fn quic_send_recv_multiple_frames() {
        use crate::protocol::{Frame, MsgType};
        use crate::transport::traits::{TransportConnection, TransportListener};

        let (cert, key, hash) = generate_self_signed_cert();
        let transport = QuicTransport::new(cert, key);
        let listener = transport
            .listen("127.0.0.1:0".parse().unwrap())
            .await
            .unwrap();
        let addr = listener.local_addr();

        let server = tokio::spawn(async move {
            let mut conn = listener.accept().await.unwrap();
            let mut frames = Vec::new();
            for _ in 0..3 {
                frames.push(conn.recv().await.unwrap());
            }
            frames
        });

        let mut client = transport.connect(addr, hash).await.unwrap();
        for i in 0..3u64 {
            client
                .send(&Frame {
                    version: 1,
                    msg_type: MsgType::Send,
                    request_id: i,
                    header: rmpv::Value::Nil,
                    payload: rmpv::Value::Nil,
                })
                .await
                .unwrap();
        }

        let frames = server.await.unwrap();
        assert_eq!(frames.len(), 3);
        for (i, f) in frames.iter().enumerate() {
            assert_eq!(f.request_id, i as u64);
        }
    }

    #[tokio::test]
    async fn quic_large_payload() {
        use crate::protocol::{Frame, MsgType};
        use crate::transport::traits::{TransportConnection, TransportListener};

        let (cert, key, hash) = generate_self_signed_cert();
        let transport = QuicTransport::new(cert, key);
        let listener = transport
            .listen("127.0.0.1:0".parse().unwrap())
            .await
            .unwrap();
        let addr = listener.local_addr();

        let big_payload: Vec<u8> = (0..=u8::MAX).cycle().take(65536).collect();
        let big_payload_clone = big_payload.clone();

        let server = tokio::spawn(async move {
            let mut conn = listener.accept().await.unwrap();
            conn.recv().await.unwrap()
        });

        let mut client = transport.connect(addr, hash).await.unwrap();
        client
            .send(&Frame {
                version: 1,
                msg_type: MsgType::Send,
                request_id: 0,
                header: rmpv::Value::Nil,
                payload: rmpv::Value::Binary(big_payload),
            })
            .await
            .unwrap();

        let received = server.await.unwrap();
        assert_eq!(received.payload, rmpv::Value::Binary(big_payload_clone));
    }

    #[tokio::test]
    async fn quic_connection_close() {
        use crate::transport::traits::{TransportConnection, TransportListener};
        use std::time::Duration;

        let (cert, key, hash) = generate_self_signed_cert();
        let transport = QuicTransport::new(cert, key);
        let listener = transport
            .listen("127.0.0.1:0".parse().unwrap())
            .await
            .unwrap();
        let addr = listener.local_addr();

        let server = tokio::spawn(async move {
            let mut conn = listener.accept().await.unwrap();
            // Server tries to receive — should error because client closes
            conn.recv().await
        });

        let mut client = transport.connect(addr, hash).await.unwrap();
        // Close the connection immediately
        client.close().await.unwrap();

        let result = tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("server task timed out")
            .expect("server task panicked");

        assert!(
            result.is_err(),
            "server recv should fail after client close"
        );
    }

    #[tokio::test]
    async fn quic_concurrent_streams() {
        use crate::protocol::{Frame, MsgType};
        use crate::transport::traits::{TransportConnection, TransportListener};
        use std::time::Duration;

        let (cert, key, hash) = generate_self_signed_cert();
        let transport = QuicTransport::new(cert, key);
        let listener = transport
            .listen("127.0.0.1:0".parse().unwrap())
            .await
            .unwrap();
        let addr = listener.local_addr();

        let server = tokio::spawn(async move {
            let mut conn = listener.accept().await.unwrap();
            let mut frames = Vec::new();
            for _ in 0..10 {
                frames.push(conn.recv().await.unwrap());
            }
            frames
        });

        let mut client = transport.connect(addr, hash).await.unwrap();
        // Send 10 frames as fast as possible (each send opens a new stream)
        for i in 0..10u64 {
            client
                .send(&Frame {
                    version: 1,
                    msg_type: MsgType::Send,
                    request_id: i,
                    header: rmpv::Value::Nil,
                    payload: rmpv::Value::Nil,
                })
                .await
                .unwrap();
        }

        let frames = tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("server task timed out")
            .expect("server task panicked");

        assert_eq!(frames.len(), 10);
        let mut ids: Vec<u64> = frames.iter().map(|f| f.request_id).collect();
        ids.sort_unstable();
        assert_eq!(ids, (0..10).collect::<Vec<u64>>());
    }

    #[tokio::test]
    async fn quic_connector_works_with_connection_manager() {
        use crate::connection::manager::ConnectionManager;
        use crate::protocol::{Frame, MsgType};
        use crate::transport::traits::TransportListener;

        // Server setup
        let (server_cert, server_key, server_hash) = generate_self_signed_cert();
        let server = QuicTransport::new(server_cert.clone(), server_key);
        let listener = server.listen("127.0.0.1:0".parse().unwrap()).await.unwrap();
        let server_addr = listener.local_addr();

        // Client connector
        let (client_cert, client_key, _) = generate_self_signed_cert();
        let connector = QuicTransportConnector::new(client_cert, client_key, server_hash);
        let mut mgr = ConnectionManager::new(Box::new(connector));

        // Server accepts in background, receives frame
        let server_handle = tokio::spawn(async move {
            let mut conn = listener.accept().await.unwrap();
            conn.recv().await.unwrap()
        });

        // Client connects via ConnectionManager and routes a frame
        mgr.connect(1, server_addr).await.unwrap();
        assert!(mgr.is_connected(1));

        let frame = Frame {
            version: 1,
            msg_type: MsgType::Heartbeat,
            request_id: 0,
            header: rmpv::Value::Nil,
            payload: rmpv::Value::Nil,
        };
        mgr.route(1, &frame).await.unwrap();

        let received = tokio::time::timeout(std::time::Duration::from_secs(5), server_handle)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(received.msg_type, MsgType::Heartbeat);
    }

    #[test]
    fn tls_signature_verifier_is_not_a_stub() {
        // Regression for the MITM-bypass bug: verify_tls{12,13}_signature used to
        // return HandshakeSignatureValid::assertion() unconditionally, so a
        // garbage signature was "valid" and possession of the private key was
        // never proven. With a real verifier, a bogus signature over a real cert
        // must be REJECTED. Constructing the wrong-key-correct-fingerprint MITM
        // in a unit test requires forging a TLS transcript, so we instead assert
        // the verifier actually checks the signature (rejects a known-bad one).
        use rustls::client::danger::ServerCertVerifier;
        use rustls::internal::msgs::codec::{Codec, Reader};

        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let (cert, _key, hash) = generate_self_signed_cert();
        let verifier = FingerprintVerifier {
            expected_cert_hash: hash,
            provider,
        };

        // Build a DigitallySignedStruct on the wire: scheme (u16) + sig (u16-len
        // prefixed). ECDSA_NISTP256_SHA256 = 0x0403, with an all-zero signature.
        let mut wire = Vec::new();
        wire.extend_from_slice(&0x0403u16.to_be_bytes()); // scheme
        wire.extend_from_slice(&8u16.to_be_bytes()); // sig len
        wire.extend_from_slice(&[0u8; 8]); // bogus signature bytes
        let mut reader = Reader::init(&wire);
        let dss = rustls::DigitallySignedStruct::read(&mut reader)
            .expect("DigitallySignedStruct should decode");

        let message = b"transcript bytes that were never actually signed";
        let result13 = verifier.verify_tls13_signature(message, &cert, &dss);
        assert!(
            result13.is_err(),
            "TLS 1.3 verifier accepted a bogus signature — it is still the stub"
        );
        let result12 = verifier.verify_tls12_signature(message, &cert, &dss);
        assert!(
            result12.is_err(),
            "TLS 1.2 verifier accepted a bogus signature — it is still the stub"
        );
    }

    #[tokio::test]
    async fn quic_cert_fingerprint_mismatch() {
        use crate::transport::traits::TransportListener;
        use std::time::Duration;

        let (cert, key, _hash) = generate_self_signed_cert();
        let transport = QuicTransport::new(cert, key);
        let listener = transport
            .listen("127.0.0.1:0".parse().unwrap())
            .await
            .unwrap();
        let addr = listener.local_addr();

        // Server must accept so the TLS handshake can proceed
        let _server = tokio::spawn(async move {
            let _ = listener.accept().await;
        });

        // Use a wrong cert hash
        let wrong_hash: CertHash = [0xFF; 32];

        let result =
            tokio::time::timeout(Duration::from_secs(5), transport.connect(addr, wrong_hash))
                .await
                .expect("connect timed out");

        assert!(
            result.is_err(),
            "connection with wrong cert hash should fail"
        );
    }

    #[tokio::test]
    async fn quic_send_batch_delivers_in_order_across_flushes() {
        use crate::protocol::{Frame, MsgType};
        use crate::transport::traits::{TransportConnection, TransportListener};
        use std::time::Duration;

        let (cert, key, hash) = generate_self_signed_cert();
        let transport = QuicTransport::new(cert, key);
        let listener = transport
            .listen("127.0.0.1:0".parse().unwrap())
            .await
            .unwrap();
        let addr = listener.local_addr();
        // ~220 KB of frames: one batch spans several mid-batch flushes.
        let count = 1000u64;
        let server = tokio::spawn(async move {
            let mut conn = listener.accept().await.unwrap();
            let mut ids = Vec::new();
            for _ in 0..count {
                ids.push(conn.recv().await.unwrap().request_id);
            }
            ids
        });
        let mut client = transport.connect(addr, hash).await.unwrap();
        let batch: Vec<Frame> = (0..count)
            .map(|request_id| Frame {
                version: 1,
                msg_type: MsgType::Send,
                request_id,
                header: rmpv::Value::Nil,
                payload: rmpv::Value::Binary(vec![7; 200]),
            })
            .collect();
        client.send_batch(&batch).await.unwrap();
        let ids = tokio::time::timeout(Duration::from_secs(10), server)
            .await
            .expect("server task timed out")
            .unwrap();
        assert_eq!(ids, (0..count).collect::<Vec<_>>());
    }

    #[tokio::test]
    async fn quic_recv_reads_peer_sending_one_stream_per_frame() {
        use crate::protocol::{Frame, MsgType};
        use crate::transport::traits::TransportConnection;
        use std::time::Duration;

        let (cert, key, hash) = generate_self_signed_cert();
        let endpoint = raw_server(&cert, &key);
        let addr = endpoint.local_addr().unwrap();
        // A peer on the previous transport: every frame on its own finished stream.
        let peer = tokio::spawn(async move {
            let conn = endpoint.accept().await.unwrap().await.unwrap();
            for request_id in 0..3u64 {
                let body = Frame {
                    version: 1,
                    msg_type: MsgType::Send,
                    request_id,
                    header: rmpv::Value::Nil,
                    payload: rmpv::Value::Nil,
                }
                .encode();
                let mut stream = conn.open_uni().await.unwrap();
                let len = u32::try_from(body.len()).unwrap();
                stream.write_all(&len.to_be_bytes()).await.unwrap();
                stream.write_all(&body).await.unwrap();
                stream.finish().unwrap();
            }
            (conn, endpoint)
        });

        let mut client = QuicTransport::new(cert, key)
            .connect(addr, hash)
            .await
            .unwrap();
        for request_id in 0..3u64 {
            let frame = tokio::time::timeout(Duration::from_secs(5), client.recv())
                .await
                .expect("recv timed out")
                .unwrap();
            assert_eq!(frame.request_id, request_id);
        }
        peer.await.unwrap();
    }

    #[tokio::test]
    async fn quic_recv_resumes_after_cancellation_mid_frame() {
        use crate::protocol::{Frame, MsgType};
        use crate::transport::traits::TransportConnection;
        use std::time::Duration;

        let (cert, key, hash) = generate_self_signed_cert();
        let endpoint = raw_server(&cert, &key);
        let addr = endpoint.local_addr().unwrap();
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
        let (resume_tx, resume_rx) = tokio::sync::oneshot::channel::<()>();
        let peer = tokio::spawn(async move {
            let conn = endpoint.accept().await.unwrap().await.unwrap();
            let mut stream = conn.open_uni().await.unwrap();
            // The first frame's prefix and part of its body, then the rest
            // only after the receiver's first recv has been cancelled.
            stream.write_all(&wire[..600]).await.unwrap();
            resume_rx.await.unwrap();
            stream.write_all(&wire[600..]).await.unwrap();
            (conn, endpoint, stream)
        });

        let mut client = QuicTransport::new(cert, key)
            .connect(addr, hash)
            .await
            .unwrap();
        let cancelled = tokio::time::timeout(Duration::from_millis(100), client.recv()).await;
        assert!(
            cancelled.is_err(),
            "recv must still be waiting for the body"
        );
        resume_tx.send(()).unwrap();
        assert_eq!(client.recv().await.unwrap().request_id, 1);
        assert_eq!(client.recv().await.unwrap().request_id, 2);
        peer.await.unwrap();
    }

    #[tokio::test]
    async fn quic_send_cancelled_mid_frame_costs_only_that_frame() {
        use crate::protocol::{Frame, MsgType};
        use crate::transport::traits::{TransportConnection, TransportListener};
        use std::time::Duration;

        let (cert, key, hash) = generate_self_signed_cert();
        let transport = QuicTransport::new(cert, key);
        let listener = transport
            .listen("127.0.0.1:0".parse().unwrap())
            .await
            .unwrap();
        let addr = listener.local_addr();
        let (read_tx, read_rx) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            let mut conn = listener.accept().await.unwrap();
            read_rx.await.unwrap();
            let first = conn.recv().await.unwrap().request_id;
            // The cancelled frame arrives truncated and is rejected...
            assert!(conn.recv().await.is_err());
            // ...while the frame sent after it still arrives intact.
            let third = conn.recv().await.unwrap().request_id;
            (first, third, conn, listener)
        });
        let frame = |request_id, payload_len| Frame {
            version: 1,
            msg_type: MsgType::Send,
            request_id,
            header: rmpv::Value::Nil,
            payload: rmpv::Value::Binary(vec![9; payload_len]),
        };
        let mut client = transport.connect(addr, hash).await.unwrap();
        // The listener's connection announces persistent streams; from then on
        // every frame shares one stream, which is what this test exercises.
        await_peer_announcement(&mut client).await;
        client.send(&frame(1, 10)).await.unwrap();
        // 4 MiB is more than the peer's stream flow-control window: with the
        // peer not reading yet, the write stalls part-way and is cancelled.
        let cancelled =
            tokio::time::timeout(Duration::from_millis(200), client.send(&frame(2, 4 << 20))).await;
        assert!(cancelled.is_err(), "send should stall on flow control");
        // Without recovery this frame would queue behind the truncated one on
        // the stalled stream.
        tokio::time::timeout(Duration::from_secs(5), client.send(&frame(3, 10)))
            .await
            .expect("send after a cancelled send stalled")
            .unwrap();
        read_tx.send(()).unwrap();
        let (first, third, _conn, _listener) =
            tokio::time::timeout(Duration::from_secs(10), server)
                .await
                .expect("server task timed out")
                .unwrap();
        assert_eq!((first, third), (1, 3));
    }

    #[tokio::test]
    async fn quic_peer_on_older_release_receives_every_frame() {
        use crate::protocol::{Frame, MsgType};
        use crate::transport::traits::TransportConnection;
        use std::time::Duration;

        let (cert, key, hash) = generate_self_signed_cert();
        let endpoint = raw_server(&cert, &key);
        let addr = endpoint.local_addr().unwrap();
        let total = 60;
        // A receiver on a release without persistent streams: it never
        // announces, reads one frame from each stream it accepts, then drops
        // the stream.
        let peer = tokio::spawn(async move {
            let conn = endpoint.accept().await.unwrap().await.unwrap();
            let mut ids = Vec::new();
            while ids.len() < total {
                let mut stream = conn.accept_uni().await.unwrap();
                let mut len = [0u8; 4];
                stream.read_exact(&mut len).await.unwrap();
                let mut body = vec![0u8; u32::from_be_bytes(len) as usize];
                stream.read_exact(&mut body).await.unwrap();
                ids.push(Frame::decode(&body).unwrap().request_id);
            }
            (ids, conn, endpoint)
        });
        let frame = |request_id| Frame {
            version: 1,
            msg_type: MsgType::Send,
            request_id,
            header: rmpv::Value::Nil,
            payload: rmpv::Value::Binary(vec![1; 100]),
        };
        let mut client = QuicTransport::new(cert, key)
            .connect(addr, hash)
            .await
            .unwrap();
        for request_id in 0..30 {
            client.send(&frame(request_id)).await.unwrap();
        }
        // Plenty of time for an announcement, had the peer sent one.
        tokio::time::sleep(Duration::from_millis(50)).await;
        let batch: Vec<Frame> = (30..60).map(frame).collect();
        client.send_batch(&batch).await.unwrap();
        let (ids, _conn, _endpoint) = tokio::time::timeout(Duration::from_secs(10), peer)
            .await
            .expect("the older-release peer did not receive every frame")
            .unwrap();
        assert_eq!(ids, (0..60).collect::<Vec<u64>>());
        assert!(!client.check_peer_announcement());
    }

    #[tokio::test]
    async fn quic_shares_one_stream_once_peer_announces() {
        use crate::protocol::{Frame, MsgType};
        use crate::transport::traits::TransportConnection;
        use std::time::Duration;

        let (cert, key, hash) = generate_self_signed_cert();
        let endpoint = raw_server(&cert, &key);
        let addr = endpoint.local_addr().unwrap();
        let total = 20;
        // A current peer: announces, then counts the frames on each stream.
        let peer = tokio::spawn(async move {
            let conn = endpoint.accept().await.unwrap().await.unwrap();
            conn.send_datagram(Bytes::from_static(PERSISTENT_STREAMS_ANNOUNCEMENT))
                .unwrap();
            let mut frames_per_stream = Vec::new();
            let mut received = 0;
            while received < total {
                let mut stream = conn.accept_uni().await.unwrap();
                let mut frames = 0;
                while received < total {
                    let mut len = [0u8; 4];
                    match stream.read_exact(&mut len).await {
                        Ok(()) => {}
                        Err(quinn::ReadExactError::FinishedEarly(0)) => break,
                        Err(e) => panic!("stream read failed: {e}"),
                    }
                    let mut body = vec![0u8; u32::from_be_bytes(len) as usize];
                    stream.read_exact(&mut body).await.unwrap();
                    frames += 1;
                    received += 1;
                }
                frames_per_stream.push(frames);
            }
            (frames_per_stream, conn, endpoint)
        });
        let mut client = QuicTransport::new(cert, key)
            .connect(addr, hash)
            .await
            .unwrap();
        await_peer_announcement(&mut client).await;
        for request_id in 0..20 {
            client
                .send(&Frame {
                    version: 1,
                    msg_type: MsgType::Send,
                    request_id,
                    header: rmpv::Value::Nil,
                    payload: rmpv::Value::Nil,
                })
                .await
                .unwrap();
        }
        let (frames_per_stream, _conn, _endpoint) =
            tokio::time::timeout(Duration::from_secs(10), peer)
                .await
                .expect("peer task timed out")
                .unwrap();
        assert_eq!(frames_per_stream, [total]);
    }

    #[tokio::test]
    async fn quic_connection_announces_persistent_streams() {
        use crate::transport::traits::TransportListener;
        use std::time::Duration;

        let (cert, key, hash) = generate_self_signed_cert();
        let listener = QuicTransport::new(cert, key)
            .listen("127.0.0.1:0".parse().unwrap())
            .await
            .unwrap();
        let addr = listener.local_addr();
        let server = tokio::spawn(async move { (listener.accept().await.unwrap(), listener) });
        let endpoint = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
        let conn = endpoint
            .connect_with(fingerprint_client_config(hash).unwrap(), addr, "rebar-node")
            .unwrap()
            .await
            .unwrap();
        let announcement = tokio::time::timeout(Duration::from_secs(5), conn.read_datagram())
            .await
            .expect("no announcement arrived")
            .unwrap();
        assert_eq!(announcement, PERSISTENT_STREAMS_ANNOUNCEMENT);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn quic_close_delivers_frames_already_sent() {
        use crate::protocol::{Frame, MsgType};
        use crate::transport::traits::{TransportConnection, TransportListener};
        use std::time::Duration;

        let (cert, key, hash) = generate_self_signed_cert();
        let transport = QuicTransport::new(cert, key);
        let listener = transport
            .listen("127.0.0.1:0".parse().unwrap())
            .await
            .unwrap();
        let addr = listener.local_addr();
        let server = tokio::spawn(async move {
            let mut conn = listener.accept().await.unwrap();
            let mut ids = Vec::new();
            while let Ok(frame) = conn.recv().await {
                ids.push(frame.request_id);
            }
            (ids, listener)
        });
        let mut client = transport.connect(addr, hash).await.unwrap();
        await_peer_announcement(&mut client).await;
        // ~200 KiB, far more than goes out before `send_batch` returns.
        let batch: Vec<Frame> = (0..200)
            .map(|request_id| Frame {
                version: 1,
                msg_type: MsgType::Send,
                request_id,
                header: rmpv::Value::Nil,
                payload: rmpv::Value::Binary(vec![3; 1024]),
            })
            .collect();
        client.send_batch(&batch).await.unwrap();
        client.close().await.unwrap();
        let (ids, _listener) = tokio::time::timeout(Duration::from_secs(10), server)
            .await
            .expect("server task timed out")
            .unwrap();
        assert_eq!(ids, (0..200).collect::<Vec<u64>>());
    }

    /// Wait, bounded, until `conn` has seen its peer's persistent-streams
    /// announcement.
    async fn await_peer_announcement(conn: &mut QuicConnection) {
        for _ in 0..500 {
            if conn.check_peer_announcement() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("the peer never announced persistent streams");
    }

    /// A bare quinn server endpoint presenting `cert`, for driving the stream
    /// layer directly the way another peer would.
    fn raw_server(cert: &CertificateDer<'static>, key: &PrivateKeyDer<'static>) -> quinn::Endpoint {
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let server_crypto = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![cert.clone()], key.clone_key())
            .unwrap();
        let server_config = quinn::ServerConfig::with_crypto(Arc::new(
            quinn::crypto::rustls::QuicServerConfig::try_from(server_crypto).unwrap(),
        ));
        quinn::Endpoint::server(server_config, "127.0.0.1:0".parse().unwrap()).unwrap()
    }
}
