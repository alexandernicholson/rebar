//! Process-table micro-benchmarks (no tokio runtime).
//!
//! - `allocate_pid/single_thread`: one `allocate_pid` call.
//! - `allocate_pid/contended/T`: T threads each call `allocate_pid` 100 times
//!   per iteration, concurrently.
//! - `insert/N`: insert N prebuilt `(pid, handle)` pairs into a fresh table.
//!   Building the table and the handles, and dropping the filled table, are
//!   not timed (they used to be, which made this a malloc/free benchmark).
//! - `lookup/get/N`: one `get` on a table of N processes, cycling through the
//!   pids without the per-call modulo the bench loop used to pay.
//! - `send/send/N`: one `ProcessTable::send` to one of N processes whose
//!   receivers stay alive. The old bench dropped the receivers, so it timed
//!   the closed-mailbox error path. Queued messages are drained, untimed,
//!   after every 64 sends per process.
//! - `concurrent_rw/T`: T threads each run 100 table operations per iteration
//!   concurrently, cycling insert, get, remove, get. Each thread removes the
//!   entry it inserted, so the table stays at about 100 entries for any sample
//!   length; inserted handles clone a per-thread sender instead of allocating
//!   a mailbox.
//!
//! The contended benchmarks start their threads once per sample and release
//! them together through a barrier: thread spawn and join are not timed (they
//! used to dominate, at 100 operations per thread per spawn).

use std::hint::black_box;
use std::sync::Barrier;
use std::time::{Duration, Instant};

use criterion::{BatchSize, BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};

use rebar_core::process::mailbox::{Mailbox, MailboxRx, MailboxTx};
use rebar_core::process::table::{ProcessHandle, ProcessTable};
use rebar_core::process::{Message, ProcessId};

/// Table operations per thread per iteration in the contended benchmarks.
const OPS_PER_THREAD: usize = 100;

/// Processes in the table `concurrent_rw` reads from.
const RW_TABLE_SIZE: usize = 100;

/// `send` drains the mailboxes, untimed, after this many sends per process.
const SEND_DRAIN_DEPTH: usize = 64;

/// A table of `n` processes, with their pids and live receivers.
fn populated_table(n: usize) -> (ProcessTable, Vec<ProcessId>, Vec<MailboxRx>) {
    let table = ProcessTable::new(1);
    let mut pids = Vec::with_capacity(n);
    let mut receivers = Vec::with_capacity(n);
    for _ in 0..n {
        let pid = table.allocate_pid();
        let (tx, rx) = Mailbox::unbounded();
        table.insert(pid, ProcessHandle::new(tx));
        pids.push(pid);
        receivers.push(rx);
    }
    (table, pids, receivers)
}

/// Run `work(thread_index)` on `n_threads` threads released together; returns
/// the time from the release until the last thread has finished.
fn run_threads(n_threads: usize, work: impl Fn(usize) + Sync) -> Duration {
    let start = Barrier::new(n_threads + 1);
    let finish = Barrier::new(n_threads + 1);
    std::thread::scope(|s| {
        for t in 0..n_threads {
            let (start, finish, work) = (&start, &finish, &work);
            s.spawn(move || {
                start.wait();
                work(t);
                finish.wait();
            });
        }
        start.wait();
        let begin = Instant::now();
        finish.wait();
        begin.elapsed()
    })
}

/// Benchmark: `allocate_pid` throughput (`AtomicU64` contention).
fn bench_allocate_pid(c: &mut Criterion) {
    let mut group = c.benchmark_group("process_table/allocate_pid");

    group.bench_function("single_thread", |b| {
        let table = ProcessTable::new(1);
        b.iter(|| table.allocate_pid());
    });

    for n_threads in [2, 4, 8] {
        group.throughput(Throughput::Elements(
            u64::try_from(n_threads * OPS_PER_THREAD).unwrap(),
        ));
        group.bench_with_input(
            BenchmarkId::new("contended", n_threads),
            &n_threads,
            |b, &n_threads| {
                let table = ProcessTable::new(1);
                b.iter_custom(|iters| {
                    let ops = usize::try_from(iters).unwrap() * OPS_PER_THREAD;
                    run_threads(n_threads, |_| {
                        for _ in 0..ops {
                            black_box(table.allocate_pid());
                        }
                    })
                });
            },
        );
    }
    group.finish();
}

/// Benchmark: insert throughput into a fresh table.
fn bench_insert(c: &mut Criterion) {
    let mut group = c.benchmark_group("process_table/insert");
    // Every handle clones this sender: `insert` never touches the channel.
    let (tx, _rx) = Mailbox::unbounded();

    for count in [100, 1_000, 10_000] {
        group.throughput(Throughput::Elements(u64::try_from(count).unwrap()));
        group.bench_with_input(BenchmarkId::from_parameter(count), &count, |b, &count| {
            b.iter_batched(
                || {
                    let table = ProcessTable::new(1);
                    let entries: Vec<_> = (0..count)
                        .map(|_| (table.allocate_pid(), ProcessHandle::new(tx.clone())))
                        .collect();
                    (table, entries)
                },
                |(table, mut entries)| {
                    while let Some((pid, handle)) = entries.pop() {
                        table.insert(pid, handle);
                    }
                    // Dropped after the timed region.
                    (table, entries)
                },
                BatchSize::LargeInput,
            );
        });
    }
    group.finish();
}

/// Benchmark: lookup (get) latency.
fn bench_lookup(c: &mut Criterion) {
    let mut group = c.benchmark_group("process_table/lookup");

    for table_size in [100, 1_000, 10_000] {
        let (table, pids, _receivers) = populated_table(table_size);
        group.bench_with_input(BenchmarkId::new("get", table_size), &pids, |b, pids| {
            let mut targets = pids.iter().cycle();
            b.iter(|| table.get(targets.next().unwrap()).is_some());
        });
    }
    group.finish();
}

/// Benchmark: send to a live process through the table.
fn bench_send(c: &mut Criterion) {
    let mut group = c.benchmark_group("process_table/send");

    for table_size in [100, 1_000] {
        let (table, pids, mut receivers) = populated_table(table_size);
        group.bench_with_input(BenchmarkId::new("send", table_size), &pids, |b, pids| {
            let from = ProcessId::new(1, 0);
            let chunk = pids.len() * SEND_DRAIN_DEPTH;
            let mut targets = pids.iter().copied().cycle();
            b.iter_custom(|iters| {
                let mut remaining = usize::try_from(iters).unwrap();
                let mut elapsed = Duration::ZERO;
                while remaining > 0 {
                    let len = remaining.min(chunk);
                    remaining -= len;
                    let start = Instant::now();
                    for pid in targets.by_ref().take(len) {
                        table
                            .send(pid, Message::new_internal(from, rmpv::Value::Nil))
                            .unwrap();
                    }
                    elapsed += start.elapsed();
                    for rx in &mut receivers {
                        while rx.try_recv().is_some() {}
                    }
                }
                elapsed
            });
        });
    }
    group.finish();
}

/// Benchmark: concurrent read/write (insert, get, remove mixed).
fn bench_concurrent_rw(c: &mut Criterion) {
    let mut group = c.benchmark_group("process_table/concurrent_rw");

    for n_threads in [2, 4, 8] {
        group.throughput(Throughput::Elements(
            u64::try_from(n_threads * OPS_PER_THREAD).unwrap(),
        ));
        group.bench_with_input(
            BenchmarkId::from_parameter(n_threads),
            &n_threads,
            |b, &n_threads| {
                let (table, pids, _receivers) = populated_table(RW_TABLE_SIZE);
                let (senders, _sender_rxs): (Vec<MailboxTx>, Vec<MailboxRx>) =
                    (0..n_threads).map(|_| Mailbox::unbounded()).unzip();
                b.iter_custom(|iters| {
                    let ops = usize::try_from(iters).unwrap() * OPS_PER_THREAD;
                    run_threads(n_threads, |t| {
                        let tx = &senders[t];
                        let mut reads = pids.iter().cycle();
                        let mut inserted = None;
                        for i in 0..ops {
                            match i % 4 {
                                0 => {
                                    let pid = table.allocate_pid();
                                    table.insert(pid, ProcessHandle::new(tx.clone()));
                                    inserted = Some(pid);
                                }
                                2 => {
                                    if let Some(pid) = inserted.take() {
                                        black_box(table.remove(&pid));
                                    }
                                }
                                _ => {
                                    black_box(table.get(reads.next().unwrap()).is_some());
                                }
                            }
                        }
                    })
                });
            },
        );
    }
    group.finish();
}

criterion_group!(
    benches,
    bench_allocate_pid,
    bench_insert,
    bench_lookup,
    bench_send,
    bench_concurrent_rw
);
criterion_main!(benches);
