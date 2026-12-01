//! Message-passing benchmarks.
//!
//! Each benchmark runs its timed loop inside a task on the benchmark's tokio
//! runtime and reports the time measured there through `iter_custom`, so
//! criterion's thread blocks once per sample instead of once per iteration.
//! A `block_on` per iteration from criterion's thread adds two cross-thread
//! wake-ups (over 10 µs on a 4-vCPU KVM guest), which swamped the small
//! benchmarks.
//! Every benchmark also has a `_current_thread` twin on a single-threaded
//! runtime: the same work without cross-worker wake-ups or work stealing.
//!
//! Not timed: building the runtimes, and waiting after each sample until every
//! process has left the process table, so cleanup never spills into the next
//! sample.
//!
//! - `ping_pong/N`: spawn a receiver, send it N messages from outside any
//!   process, await its signal once it has received all N. Despite the
//!   historical name this is a one-way stream, not a request/reply round trip.
//!   The receiver only runs once the sending task awaits (on the multi-thread
//!   runtime it waits in the sending worker's LIFO slot), so this times N
//!   sends followed by N receives, not a pipelined producer and consumer.
//! - `fan_out/N`: spawn N receivers, send one message to each, await N signals.
//! - `fan_in/N`: spawn a receiver and N processes that each send it one
//!   message; await the receiver's signal once it has received all N.
//! - `message_size/send_recv/<payload>`: one message carrying `<payload>` per
//!   iteration, streamed in chunks to one receiver that lives for the whole
//!   sample. Each chunk's payload copies are built before its timed window and
//!   the receiver hands the messages back to be freed after it, so neither the
//!   copy nor the free is timed. Local delivery moves the payload without
//!   touching its bytes; large payloads still read higher because building a
//!   chunk's copies (up to 16 MiB) evicts the caches and churns the allocator
//!   right before the timed window.

use std::sync::Arc;
use std::time::{Duration, Instant};

use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use tokio::runtime::Runtime as TokioRuntime;
use tokio::sync::{mpsc, oneshot};

use rebar_core::process::Message;
use rebar_core::process::table::ProcessTable;
use rebar_core::runtime::Runtime;

/// Longest a sample waits for processes to leave the table before failing.
const TEARDOWN_TIMEOUT: Duration = Duration::from_secs(5);

/// `message_size` sends at most this many payload bytes per timed chunk.
/// The chunk's payload copies are built, untimed, before the chunk is sent.
const CHUNK_BYTES: usize = 16 << 20;

/// `message_size` sends at most this many messages per timed chunk.
const MAX_CHUNK: usize = 4096;

/// One `message_size` chunk handed to the receiver: how many messages to
/// collect, the buffer to collect them in, and where to return the buffer.
type Chunk = (usize, Vec<Message>, oneshot::Sender<Vec<Message>>);

/// Tokio scheduler a benchmark runs on.
#[derive(Clone, Copy)]
enum Flavor {
    /// `tokio::runtime::Runtime::new()`: one worker thread per CPU.
    MultiThread,
    /// `Builder::new_current_thread()`: everything on one thread.
    CurrentThread,
}

impl Flavor {
    const ALL: [Self; 2] = [Self::MultiThread, Self::CurrentThread];

    /// Benchmark name for this flavor: `base`, or `base_current_thread`.
    fn name(self, base: &str) -> String {
        match self {
            Self::MultiThread => base.to_owned(),
            Self::CurrentThread => format!("{base}_current_thread"),
        }
    }

    fn runtime(self) -> TokioRuntime {
        match self {
            Self::MultiThread => TokioRuntime::new(),
            Self::CurrentThread => tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build(),
        }
        .unwrap()
    }
}

/// Run one sample as a task on `tokio_rt`; returns the time the sample measured.
fn run_sample(
    tokio_rt: &TokioRuntime,
    sample: impl Future<Output = Duration> + Send + 'static,
) -> Duration {
    tokio_rt.block_on(tokio_rt.spawn(sample)).unwrap()
}

/// Yield until every process has left `table`.
async fn wait_until_empty(table: &ProcessTable) {
    let deadline = Instant::now() + TEARDOWN_TIMEOUT;
    while !table.is_empty() {
        assert!(
            Instant::now() < deadline,
            "processes still in the table after {TEARDOWN_TIMEOUT:?}"
        );
        tokio::task::yield_now().await;
    }
}

/// Register group `name` and its `_current_thread` twin, one benchmark per
/// size, with a throughput of `size` elements per iteration.
fn bench_sized<F, Fut>(c: &mut Criterion, name: &str, sizes: &[usize], sample: F)
where
    F: Fn(Arc<Runtime>, u64, usize) -> Fut,
    Fut: Future<Output = Duration> + Send + 'static,
{
    for flavor in Flavor::ALL {
        let mut group = c.benchmark_group(flavor.name(name));
        for &size in sizes {
            let tokio_rt = flavor.runtime();
            let rt = Arc::new(Runtime::new(1));
            group.throughput(Throughput::Elements(u64::try_from(size).unwrap()));
            group.bench_with_input(BenchmarkId::from_parameter(size), &size, |b, &size| {
                b.iter_custom(|iters| run_sample(&tokio_rt, sample(Arc::clone(&rt), iters, size)));
            });
        }
        group.finish();
    }
}

async fn ping_pong(rt: Arc<Runtime>, iters: u64, count: usize) -> Duration {
    let start = Instant::now();
    for _ in 0..iters {
        let (done_tx, done_rx) = oneshot::channel();
        let receiver = rt
            .spawn(move |mut ctx| async move {
                for _ in 0..count {
                    ctx.recv().await.unwrap();
                }
                let _ = done_tx.send(());
            })
            .await;
        for _ in 0..count {
            rt.send(receiver, rmpv::Value::Nil).await.unwrap();
        }
        done_rx.await.unwrap();
    }
    let elapsed = start.elapsed();
    wait_until_empty(rt.table()).await;
    elapsed
}

async fn fan_out(rt: Arc<Runtime>, iters: u64, n_receivers: usize) -> Duration {
    let mut receivers = Vec::with_capacity(n_receivers);
    let start = Instant::now();
    for _ in 0..iters {
        let (done_tx, mut done_rx) = mpsc::channel::<()>(n_receivers);
        for _ in 0..n_receivers {
            let tx = done_tx.clone();
            let pid = rt
                .spawn(move |mut ctx| async move {
                    ctx.recv().await.unwrap();
                    let _ = tx.send(()).await;
                })
                .await;
            receivers.push(pid);
        }
        drop(done_tx);
        for &pid in &receivers {
            rt.send(pid, rmpv::Value::Nil).await.unwrap();
        }
        receivers.clear();
        for _ in 0..n_receivers {
            done_rx.recv().await.unwrap();
        }
    }
    let elapsed = start.elapsed();
    wait_until_empty(rt.table()).await;
    elapsed
}

async fn fan_in(rt: Arc<Runtime>, iters: u64, n_senders: usize) -> Duration {
    let start = Instant::now();
    for _ in 0..iters {
        let (done_tx, done_rx) = oneshot::channel();
        let receiver = rt
            .spawn(move |mut ctx| async move {
                for _ in 0..n_senders {
                    ctx.recv().await.unwrap();
                }
                let _ = done_tx.send(());
            })
            .await;
        for _ in 0..n_senders {
            rt.spawn(move |ctx| async move {
                ctx.send(receiver, rmpv::Value::Nil).await.unwrap();
            })
            .await;
        }
        done_rx.await.unwrap();
    }
    let elapsed = start.elapsed();
    wait_until_empty(rt.table()).await;
    elapsed
}

/// Stream `iters` messages carrying copies of `payload` to one receiver, in
/// chunks of at most `chunk` messages. Only sending a chunk and the receiver
/// collecting it are timed.
async fn message_size(
    rt: Arc<Runtime>,
    payload: rmpv::Value,
    iters: u64,
    chunk: usize,
) -> Duration {
    let (chunk_tx, mut chunk_rx) = mpsc::unbounded_channel::<Chunk>();
    let receiver = rt
        .spawn(move |mut ctx| async move {
            while let Some((len, mut collected, reply)) = chunk_rx.recv().await {
                for _ in 0..len {
                    collected.push(ctx.recv().await.unwrap());
                }
                let _ = reply.send(collected);
            }
        })
        .await;

    let mut payloads = Vec::with_capacity(chunk);
    let mut collected = Vec::with_capacity(chunk);
    let mut remaining = usize::try_from(iters).unwrap();
    let mut elapsed = Duration::ZERO;
    while remaining > 0 {
        let len = remaining.min(chunk);
        remaining -= len;
        // Untimed: free the previous chunk's messages, copy this chunk's
        // payloads, and hand the receiver its buffer.
        collected.clear();
        payloads.resize(len, payload.clone());
        let (reply_tx, reply_rx) = oneshot::channel();
        chunk_tx.send((len, collected, reply_tx)).unwrap();

        let start = Instant::now();
        while let Some(copy) = payloads.pop() {
            rt.send(receiver, copy).await.unwrap();
        }
        collected = reply_rx.await.unwrap();
        elapsed += start.elapsed();
    }
    drop(chunk_tx);
    drop(collected);
    wait_until_empty(rt.table()).await;
    elapsed
}

/// Size in bytes of the data a payload points to.
fn payload_bytes(payload: &rmpv::Value) -> usize {
    match payload {
        rmpv::Value::Binary(bytes) => bytes.len(),
        rmpv::Value::String(s) => s.as_bytes().len(),
        _ => 0,
    }
}

/// Benchmark: one-way stream of N messages to a freshly spawned receiver.
fn bench_ping_pong(c: &mut Criterion) {
    bench_sized(
        c,
        "message_passing/ping_pong",
        &[100, 1_000, 10_000],
        ping_pong,
    );
}

/// Benchmark: fan-out (1 sender -> N freshly spawned receivers).
fn bench_fan_out(c: &mut Criterion) {
    bench_sized(c, "message_passing/fan_out", &[10, 50, 100], fan_out);
}

/// Benchmark: fan-in (N freshly spawned senders -> 1 receiver).
fn bench_fan_in(c: &mut Criterion) {
    bench_sized(c, "message_passing/fan_in", &[10, 50, 100], fan_in);
}

/// Benchmark: per-message cost by payload size.
fn bench_message_sizes(c: &mut Criterion) {
    let payloads = [
        ("nil", rmpv::Value::Nil),
        ("small_string", rmpv::Value::String("hello".into())),
        ("1kb_binary", rmpv::Value::Binary(vec![0u8; 1024])),
        ("64kb_binary", rmpv::Value::Binary(vec![0u8; 64 * 1024])),
    ];

    for flavor in Flavor::ALL {
        let mut group = c.benchmark_group(flavor.name("message_passing/message_size"));
        for (name, payload) in &payloads {
            let tokio_rt = flavor.runtime();
            let rt = Arc::new(Runtime::new(1));
            let chunk = (CHUNK_BYTES / payload_bytes(payload).max(1)).clamp(1, MAX_CHUNK);
            group.bench_with_input(
                BenchmarkId::new("send_recv", name),
                payload,
                |b, payload| {
                    b.iter_custom(|iters| {
                        let sample = message_size(Arc::clone(&rt), payload.clone(), iters, chunk);
                        run_sample(&tokio_rt, sample)
                    });
                },
            );
        }
        group.finish();
    }
}

criterion_group!(
    benches,
    bench_ping_pong,
    bench_fan_out,
    bench_fan_in,
    bench_message_sizes
);
criterion_main!(benches);
