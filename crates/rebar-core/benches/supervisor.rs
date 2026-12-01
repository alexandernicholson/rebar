//! Supervisor benchmarks.
//!
//! Each benchmark runs its loop inside a task on the benchmark's tokio runtime
//! and reports the time measured there through `iter_custom`, so criterion's
//! thread does not `block_on` (two cross-thread wake-ups) per iteration. Every
//! benchmark also has a `_current_thread` twin on a single-threaded runtime.
//!
//! The benchmark children use `ShutdownStrategy::BrutalKill`. Under the
//! default `Timeout(5s)` a child that never exits holds shutdown up for 5 s,
//! and since the old benches never waited for shutdown, stopping supervisors
//! piled up in the runtime across iterations. Every iteration now shuts its
//! supervisor down and waits, untimed, until the supervisor and all its
//! children have left the process table. The rebar runtime lives as long as
//! the benchmark; building child entries is not timed.
//!
//! - `startup/N`: from `start_supervisor` with N children until every child's
//!   body is running.
//! - `add_child/N`: N sequential `add_child` calls on a running supervisor.
//!   Starting the supervisor is not timed.
//! - `add_children_batch/N`: one `add_children` call adding N children to a
//!   running supervisor. Starting the supervisor is not timed.
//! - `restart_one_for_one`: from a child's abnormal exit until its restarted
//!   incarnation's body is running, timestamped inside the child.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use tokio::runtime::Runtime as TokioRuntime;
use tokio::sync::{Notify, oneshot};

use rebar_core::process::ExitReason;
use rebar_core::process::table::ProcessTable;
use rebar_core::runtime::Runtime;
use rebar_core::supervisor::{
    ChildEntry, ChildSpec, RestartStrategy, RestartType, ShutdownStrategy, SupervisorHandle,
    SupervisorSpec, start_supervisor,
};

/// Longest an iteration waits for a restart or a teardown before failing.
const TIMEOUT: Duration = Duration::from_secs(5);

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
    let deadline = Instant::now() + TIMEOUT;
    while !table.is_empty() {
        assert!(
            Instant::now() < deadline,
            "processes still in the table after {TIMEOUT:?}"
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

/// A child that runs until it is killed.
fn idle_child(id: String) -> ChildEntry {
    ChildEntry::new(
        ChildSpec::new(id).shutdown(ShutdownStrategy::BrutalKill),
        std::future::pending::<ExitReason>,
    )
}

/// Counts children whose bodies have started running.
struct Started {
    count: AtomicUsize,
    expected: usize,
    all: Notify,
}

impl Started {
    fn new(expected: usize) -> Arc<Self> {
        Arc::new(Self {
            count: AtomicUsize::new(0),
            expected,
            all: Notify::new(),
        })
    }

    /// A child that reports to `self` once its body runs, then runs until it
    /// is killed.
    fn child(self: &Arc<Self>, id: String) -> ChildEntry {
        let started = Arc::clone(self);
        ChildEntry::new(
            ChildSpec::new(id).shutdown(ShutdownStrategy::BrutalKill),
            move || {
                let started = Arc::clone(&started);
                async move {
                    if started.count.fetch_add(1, Ordering::AcqRel) + 1 == started.expected {
                        started.all.notify_one();
                    }
                    std::future::pending::<ExitReason>().await
                }
            },
        )
    }

    /// Wait until all expected children have started.
    async fn wait(&self) {
        self.all.notified().await;
    }
}

/// State shared by the incarnations of the crashing child.
struct Crasher {
    /// When the first incarnation exited abnormally.
    crashed_at: Mutex<Option<Instant>>,
    /// Receives the restart latency from the restarted incarnation.
    restarted: Mutex<Option<oneshot::Sender<Duration>>>,
}

impl Crasher {
    /// First incarnation: exit abnormally. Restarted incarnation: report the
    /// time since that exit, then run until killed.
    async fn run(self: Arc<Self>) -> ExitReason {
        let started = Instant::now();
        let crashed_at = *self.crashed_at.lock().unwrap();
        if let Some(crashed_at) = crashed_at {
            let restarted = self.restarted.lock().unwrap().take();
            if let Some(restarted) = restarted {
                let _ = restarted.send(started - crashed_at);
            }
            return std::future::pending().await;
        }
        let reason = ExitReason::Abnormal("crash".into());
        *self.crashed_at.lock().unwrap() = Some(Instant::now());
        reason
    }
}

/// Shut the supervisor down and wait until it and its children have left
/// the process table.
async fn shutdown_and_wait(handle: &SupervisorHandle, table: &ProcessTable) {
    handle.shutdown();
    wait_until_empty(table).await;
}

/// Start a supervisor without children and wait until its loop serves
/// requests.
async fn running_supervisor(rt: &Arc<Runtime>) -> SupervisorHandle {
    let spec = SupervisorSpec::new(RestartStrategy::OneForOne);
    let handle = start_supervisor(Arc::clone(rt), spec, Vec::new()).await;
    // An empty batch is a round trip through the supervisor's loop.
    assert!(
        handle.add_children(Vec::new()).await.is_empty(),
        "supervisor did not start"
    );
    handle
}

async fn startup(rt: Arc<Runtime>, iters: u64, n_children: usize) -> Duration {
    let mut elapsed = Duration::ZERO;
    for _ in 0..iters {
        let started = Started::new(n_children);
        let children: Vec<ChildEntry> = (0..n_children)
            .map(|i| started.child(format!("child-{i}")))
            .collect();
        let spec = SupervisorSpec::new(RestartStrategy::OneForOne);
        let runtime = Arc::clone(&rt);

        let start = Instant::now();
        let handle = start_supervisor(runtime, spec, children).await;
        started.wait().await;
        elapsed += start.elapsed();

        shutdown_and_wait(&handle, rt.table()).await;
    }
    elapsed
}

async fn add_child(rt: Arc<Runtime>, iters: u64, count: usize) -> Duration {
    let mut elapsed = Duration::ZERO;
    for _ in 0..iters {
        let handle = running_supervisor(&rt).await;
        let entries: Vec<ChildEntry> = (0..count)
            .map(|i| idle_child(format!("dynamic-{i}")))
            .collect();

        let start = Instant::now();
        for entry in entries {
            handle.add_child(entry).await.unwrap();
        }
        elapsed += start.elapsed();

        shutdown_and_wait(&handle, rt.table()).await;
    }
    elapsed
}

async fn add_children_batch(rt: Arc<Runtime>, iters: u64, count: usize) -> Duration {
    let mut elapsed = Duration::ZERO;
    for _ in 0..iters {
        let handle = running_supervisor(&rt).await;
        let entries: Vec<ChildEntry> = (0..count)
            .map(|i| idle_child(format!("batch-{i}")))
            .collect();

        let start = Instant::now();
        let results = handle.add_children(entries).await;
        elapsed += start.elapsed();

        assert!(results.iter().all(Result::is_ok), "add_children failed");
        shutdown_and_wait(&handle, rt.table()).await;
    }
    elapsed
}

async fn restart_one_for_one(rt: Arc<Runtime>, iters: u64) -> Duration {
    let mut elapsed = Duration::ZERO;
    for _ in 0..iters {
        let (restarted_tx, restarted_rx) = oneshot::channel();
        let crasher = Arc::new(Crasher {
            crashed_at: Mutex::new(None),
            restarted: Mutex::new(Some(restarted_tx)),
        });
        let child = ChildEntry::new(
            ChildSpec::new("crasher")
                .restart(RestartType::Permanent)
                .shutdown(ShutdownStrategy::BrutalKill),
            move || Arc::clone(&crasher).run(),
        );
        let spec = SupervisorSpec::new(RestartStrategy::OneForOne)
            .max_restarts(100)
            .max_seconds(60);

        let handle = start_supervisor(Arc::clone(&rt), spec, vec![child]).await;
        elapsed += tokio::time::timeout(TIMEOUT, restarted_rx)
            .await
            .expect("child was not restarted in time")
            .unwrap();

        shutdown_and_wait(&handle, rt.table()).await;
    }
    elapsed
}

/// Benchmark: supervisor startup with N children.
fn bench_supervisor_startup(c: &mut Criterion) {
    bench_sized(c, "supervisor/startup", &[1, 5, 10, 50], startup);
}

/// Benchmark: dynamic `add_child` on a running supervisor (one at a time).
fn bench_add_child(c: &mut Criterion) {
    bench_sized(c, "supervisor/add_child", &[1, 10, 50], add_child);
}

/// Benchmark: batch `add_children` on a running supervisor.
fn bench_add_children_batch(c: &mut Criterion) {
    bench_sized(
        c,
        "supervisor/add_children_batch",
        &[1, 10, 50],
        add_children_batch,
    );
}

/// Benchmark: restart latency (`OneForOne`: a child crashes, measured until
/// its replacement runs).
fn bench_restart_one_for_one(c: &mut Criterion) {
    bench_single(c, "supervisor/restart_one_for_one", restart_one_for_one);
}

criterion_group!(
    benches,
    bench_supervisor_startup,
    bench_add_child,
    bench_add_children_batch,
    bench_restart_one_for_one
);
criterion_main!(benches);
