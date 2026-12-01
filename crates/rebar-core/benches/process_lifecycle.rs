//! Process spawn/exit benchmarks.
//!
//! Each benchmark runs its timed loop inside a task on the benchmark's tokio
//! runtime and reports the time measured there through `iter_custom`, so
//! criterion's thread blocks once per sample instead of once per iteration.
//! A `block_on` per iteration from criterion's thread adds two cross-thread
//! wake-ups: `spawn_single` read 14–27 µs that way (4-vCPU KVM guest, varying
//! with load) for about 1.2 µs of rebar work.
//! Every benchmark also has a `_current_thread` twin on a single-threaded
//! runtime: the same work without cross-worker wake-ups or work stealing.
//!
//! Not timed: building the runtimes, and waiting after each sample until every
//! process has left the process table, so cleanup never spills into the next
//! sample. All benchmarks share one long-lived process table per benchmark.
//!
//! - `spawn_single`: spawn a process that completes a oneshot; await it.
//! - `spawn_batch/N`: spawn N processes that each signal a shared mpsc
//!   channel; await all N signals.
//! - `spawn_teardown/N`: spawn N empty processes, then yield until all N have
//!   left the process table, so death-time cleanup is timed. The wait scans
//!   the table and yields to the scheduler, a fixed cost per iteration that
//!   matters only for small N.
//! - `spawn_and_send`: spawn a process, send it one message, await its signal.
//! - `spawn_teardown_pg/GxM`: `spawn_teardown/100` on a runtime with an
//!   attached pg scope of G groups of M members each. None of the spawned
//!   processes joins a group, but every exit runs the scope's exit hook.

use std::sync::Arc;
use std::time::{Duration, Instant};

use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use tokio::runtime::Runtime as TokioRuntime;
use tokio::sync::{mpsc, oneshot};

use rebar_core::pg::PgScope;
use rebar_core::process::ProcessId;
use rebar_core::process::table::ProcessTable;
use rebar_core::runtime::Runtime;

/// Longest a sample waits for processes to leave the table before failing.
const TEARDOWN_TIMEOUT: Duration = Duration::from_secs(5);

/// Processes spawned per iteration by `spawn_teardown_pg`.
const PG_TEARDOWN_COUNT: usize = 100;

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

/// Register `name` and its `_current_thread` twin.
fn bench_single<F, Fut>(c: &mut Criterion, name: &str, sample: F)
where
    F: Fn(Arc<Runtime>, u64) -> Fut,
    Fut: Future<Output = Duration> + Send + 'static,
{
    for flavor in Flavor::ALL {
        let tokio_rt = flavor.runtime();
        let rt = Arc::new(Runtime::new(1));
        c.bench_function(&flavor.name(name), |b| {
            b.iter_custom(|iters| run_sample(&tokio_rt, sample(Arc::clone(&rt), iters)));
        });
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

async fn spawn_single(rt: Arc<Runtime>, iters: u64) -> Duration {
    let start = Instant::now();
    for _ in 0..iters {
        let (done_tx, done_rx) = oneshot::channel();
        rt.spawn(move |_ctx| async move {
            let _ = done_tx.send(());
        })
        .await;
        done_rx.await.unwrap();
    }
    let elapsed = start.elapsed();
    wait_until_empty(rt.table()).await;
    elapsed
}

async fn spawn_batch(rt: Arc<Runtime>, iters: u64, count: usize) -> Duration {
    let start = Instant::now();
    for _ in 0..iters {
        let (done_tx, mut done_rx) = mpsc::channel::<()>(count);
        for _ in 0..count {
            let tx = done_tx.clone();
            rt.spawn(move |_ctx| async move {
                let _ = tx.send(()).await;
            })
            .await;
        }
        drop(done_tx);
        for _ in 0..count {
            done_rx.recv().await.unwrap();
        }
    }
    let elapsed = start.elapsed();
    wait_until_empty(rt.table()).await;
    elapsed
}

async fn spawn_teardown(rt: Arc<Runtime>, iters: u64, count: usize) -> Duration {
    let start = Instant::now();
    for _ in 0..iters {
        for _ in 0..count {
            rt.spawn(|_ctx| async {}).await;
        }
        wait_until_empty(rt.table()).await;
    }
    start.elapsed()
}

async fn spawn_and_send(rt: Arc<Runtime>, iters: u64) -> Duration {
    let start = Instant::now();
    for _ in 0..iters {
        let (done_tx, done_rx) = oneshot::channel();
        let pid = rt
            .spawn(move |mut ctx| async move {
                ctx.recv().await.unwrap();
                let _ = done_tx.send(());
            })
            .await;
        rt.send(pid, rmpv::Value::Nil).await.unwrap();
        done_rx.await.unwrap();
    }
    let elapsed = start.elapsed();
    wait_until_empty(rt.table()).await;
    elapsed
}

/// Benchmark: single process spawn latency.
fn bench_spawn_single(c: &mut Criterion) {
    bench_single(c, "process_lifecycle/spawn_single", spawn_single);
}

/// Benchmark: batch spawn N processes.
fn bench_spawn_batch(c: &mut Criterion) {
    bench_sized(
        c,
        "process_lifecycle/spawn_batch",
        &[10, 100, 1_000],
        spawn_batch,
    );
}

/// Benchmark: spawn + teardown (process exits and is cleaned from the table).
fn bench_spawn_teardown(c: &mut Criterion) {
    bench_sized(
        c,
        "process_lifecycle/spawn_teardown",
        &[10, 100, 500],
        spawn_teardown,
    );
}

/// Benchmark: spawn with an immediate message send (realistic usage).
fn bench_spawn_and_send(c: &mut Criterion) {
    bench_single(c, "process_lifecycle/spawn_and_send", spawn_and_send);
}

/// Benchmark: spawn + teardown with a pg scope attached to the runtime.
fn bench_spawn_teardown_pg(c: &mut Criterion) {
    for flavor in Flavor::ALL {
        let mut group = c.benchmark_group(flavor.name("process_lifecycle/spawn_teardown_pg"));
        group.throughput(Throughput::Elements(
            u64::try_from(PG_TEARDOWN_COUNT).unwrap(),
        ));
        for (groups, members) in [(10, 10), (1_000, 10)] {
            let tokio_rt = flavor.runtime();
            let rt = Arc::new(Runtime::new(1));
            // Members are pids on node 2: no spawned process is a member, so
            // each exit pays only for the scope's lookup.
            let scope = PgScope::new();
            for g in 0..groups {
                let name = format!("group-{g}");
                for m in 0..members {
                    scope.join(&name, ProcessId::new(2, g * members + m));
                }
            }
            rt.attach_pg_scope(&scope);
            group.bench_function(format!("{groups}x{members}"), |b| {
                b.iter_custom(|iters| {
                    let sample = spawn_teardown(Arc::clone(&rt), iters, PG_TEARDOWN_COUNT);
                    run_sample(&tokio_rt, sample)
                });
            });
        }
        group.finish();
    }
}

criterion_group!(
    benches,
    bench_spawn_single,
    bench_spawn_batch,
    bench_spawn_teardown,
    bench_spawn_and_send,
    bench_spawn_teardown_pg
);
criterion_main!(benches);
