# QUIC Transport Internals

This document describes the QUIC transport implementation in `crates/rebar-cluster/src/transport/quic.rs`.

## Overview

Rebar's QUIC transport provides encrypted, multiplexed node-to-node communication. It uses:
- **quinn 0.11** — Rust QUIC implementation
- **rustls** — TLS 1.3 for the QUIC handshake
- **rcgen** — self-signed certificate generation
- **sha2** — SHA-256 certificate fingerprinting

The transport integrates with Rebar's existing `TransportConnection` and `TransportListener` traits, making it a drop-in replacement for the TCP transport.

## Certificate Generation

```rust
pub fn generate_self_signed_cert() -> (CertificateDer<'static>, PrivateKeyDer<'static>, CertHash)
```

Uses `rcgen::generate_simple_self_signed` with subject alt name `"rebar-node"`. Returns:
1. **DER-encoded certificate** — the X.509 certificate bytes
2. **PKCS8 private key** — for the TLS handshake
3. **CertHash** — `[u8; 32]` SHA-256 fingerprint

The fingerprint is computed by `cert_fingerprint()`:

```rust
pub fn cert_fingerprint(cert: &CertificateDer<'_>) -> CertHash {
    let mut hasher = Sha256::new();
    hasher.update(cert.as_ref());
    hasher.finalize().into()
}
```

Fingerprints are deterministic: the same certificate always produces the same hash.

## Certificate Verification

Instead of a CA trust chain, Rebar uses fingerprint-based verification. The `FingerprintVerifier` struct implements `rustls::client::danger::ServerCertVerifier`:

```rust
struct FingerprintVerifier {
    expected_cert_hash: CertHash,
    provider: Arc<rustls::crypto::CryptoProvider>,
}
```

The `verify_server_cert` method computes the SHA-256 fingerprint of the presented certificate and compares it to the expected hash. If they match, the certificate is accepted. If not, a `rustls::Error::General("certificate fingerprint mismatch")` is returned.

The fingerprint covers only the public certificate, which is sent in the clear, so pinning it alone would not prove the peer's identity. The TLS 1.2 and 1.3 handshake-signature checks are therefore delegated to the rustls crypto provider. They verify the signature against the certificate's public key, proving the peer holds the matching private key.

## Frame Streams

Frames travel on unidirectional QUIC streams as a 4-byte big-endian length followed by the encoded frame. Two layouts exist:

- **One frame per stream.** The sender opens a stream, writes one frame, and finishes the stream. Every release reads this layout.
- **One long-lived stream.** The sender opens one stream and writes every later frame to it, avoiding per-frame stream setup and its flow-control bookkeeping.

A receiver on an older release reads only the first frame of each stream it accepts. A sender therefore uses the long-lived stream only after its peer has said it can read it:

```mermaid
sequenceDiagram
    participant A as Sender
    participant B as Receiver

    Note over A,B: connection established
    B-->>A: datagram "rebar: persistent frame streams"
    A->>B: frame 1 on stream S1, S1 finished
    Note over A: send() sees B's announcement
    A->>B: frames 2, 3, ... on long-lived stream S2
    Note over B: reads S1 to its end, then S2 in order
```

- Each `QuicConnection` sends the announcement datagram when it is created, dialed or accepted.
- A sender starts with one frame per stream. Before each write it checks, without waiting, whether the peer's announcement has arrived. It then switches to the long-lived stream and stays on it.
- Older releases never send the announcement, so they keep receiving one frame per stream: no frame is lost and none is sent twice.
- Datagrams are unreliable. If the announcement is lost, the connection simply stays on one frame per stream. A receiver re-announces when a peer's stream ends after a single frame, up to 8 times per connection.
- The receiver reads each stream to its end before accepting the next. Stream IDs are accepted in order, so frames sent before the switch arrive before those sent after it.
- ALPN cannot carry this capability. rustls treats ALPN strictly for QUIC: a handshake fails when one side offers or requires ALPN and the other does not, which would break connections between old and new nodes.

### Wire Format

```text
+------------------+------------------+
| length: u32 (BE) | frame: [u8; len] |
+------------------+------------------+
```

The `frame` bytes are produced by `Frame::encode_into()` (identical to `Frame::encode()`) and consumed by `Frame::decode()`.

## Transport Types

### QuicTransport

The main transport struct. Holds the certificate, the private key, and the client endpoint shared by every connection it dials.

```rust
pub struct QuicTransport {
    cert: CertificateDer<'static>,
    key: PrivateKeyDer<'static>,
    client_endpoint: Mutex<Option<quinn::Endpoint>>,
}
```

- `listen(addr)` — creates a quinn `Endpoint` with server config, returns `QuicListener`
- `connect(addr, expected_cert_hash)` — dials from the shared client endpoint with a `FingerprintVerifier`, returns `QuicConnection`

The client endpoint (one UDP socket and its driver task) is bound by the first `connect`. Its driver task runs on the Tokio runtime current at that call, so the transport must only dial while that runtime is alive.

### QuicListener

Wraps a quinn `Endpoint` for accepting incoming connections.

- `local_addr()` — returns the bound address
- `accept()` — waits for and accepts an incoming QUIC connection

### QuicConnection

Wraps a quinn `Connection`. Implements `TransportConnection`.

- `send(frame)` — writes the length-prefixed frame: on its own finished stream until the peer announces persistent streams, then on the long-lived stream
- `send_batch(frames)` — the same, writing the whole batch at once on the long-lived stream
- `recv()` — reads the next length-prefixed frame, continuing on the peer's next stream when one ends cleanly between frames; cancel-safe
- `close()` — finishes the long-lived stream, waits up to one second for the peer to acknowledge what was written, then sends QUIC close with code 0 and reason `b"done"`

## QuicTransportConnector

Integrates QUIC with the `ConnectionManager`:

```rust
pub struct QuicTransportConnector {
    transport: QuicTransport,
    expected_cert_hash: CertHash,
    client_config: OnceLock<quinn::ClientConfig>,
}
```

Every `connect()` dials from the same client endpoint (one UDP socket for all peers) with the same TLS client configuration, built on first use. As with `QuicTransport`, the endpoint is bound to the runtime of the first dial.

**Implements:** `TransportConnector` — used by `ConnectionManager::connect()` and `on_node_discovered()`.

## SWIM Certificate Exchange

The `cert_hash` field flows through SWIM gossip:

1. `Member.cert_hash: Option<[u8; 32]>` — stored in the membership list
2. `GossipUpdate::Alive { cert_hash, .. }` — carried in gossip messages

When a node joins and advertises its `cert_hash`, other nodes can automatically establish verified QUIC connections. This eliminates the need for a PKI or manual certificate distribution.

## Configuration

The QUIC transport uses `ring` as its crypto provider:

```rust
let provider = Arc::new(rustls::crypto::ring::default_provider());
```

Server config: no client auth, single cert.
Client config: custom `FingerprintVerifier`, no client auth.
