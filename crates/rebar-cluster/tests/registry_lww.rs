//! Characterization of the registry's last-writer-wins `(timestamp, node_id)` key.
//!
//! `Registry::lookup` returns the entry with the greatest `(timestamp, node_id)`
//! and `Registry::merge_delta` orders a `NameConflict` by the same key, but
//! neither breaks a full tie (same timestamp *and* same node). The TLA+ model
//! `specs/registry/Registry.tla` therefore states the caller precondition
//! `NoTsTie`: every node passes strictly increasing timestamps to `register`.
//! `Registry.tie.cfg` and `Registry.tie_conflict.cfg` show the precondition is
//! load-bearing.
//!
//! The `full_tie_*` tests pin today's behavior when the precondition is broken:
//! the winner follows `Vec` insertion order (`max_by` returns the last maximum)
//! and a merge-time conflict can name a different winner than `lookup`. If a
//! release adds a tag tiebreaker, update those tests and the spec and drop the
//! tie probes. The other tests are the contract while the precondition holds.

use rebar_cluster::registry::{Registry, RegistryDelta, RegistryEntry};
use rebar_core::process::ProcessId;
use uuid::Uuid;

const NAME: &str = "leader";
const NODE: u64 = 1;
const TS: u64 = 500;

const fn pid(local: u64) -> ProcessId {
    ProcessId::new(NODE, local)
}

fn add(pid: ProcessId, tag: Uuid, timestamp: u64, node_id: u64) -> RegistryDelta {
    RegistryDelta::Add(RegistryEntry {
        name: NAME.to_string(),
        pid,
        tag,
        timestamp,
        node_id,
    })
}

fn winner(registry: &Registry) -> ProcessId {
    registry.lookup(NAME).expect("name is registered").pid
}

/// Two registrations with the same `(timestamp, node_id)`: the winner is
/// whichever was inserted last, not a property of the entries.
#[test]
fn full_tie_lookup_winner_follows_insertion_order() {
    let mut forward = Registry::new();
    forward.register(NAME, pid(1), NODE, TS);
    forward.register(NAME, pid(2), NODE, TS);

    let mut reverse = Registry::new();
    reverse.register(NAME, pid(2), NODE, TS);
    reverse.register(NAME, pid(1), NODE, TS);

    assert_eq!(winner(&forward), pid(2));
    assert_eq!(winner(&reverse), pid(1));
}

/// A merged Add that fully ties the live winner records a conflict that keeps
/// the prior winner, while `lookup` returns the entry pushed last: the
/// `NameConflict::winner` contract ("the registration that `lookup` resolves
/// to") does not hold under a tie. Same trace as `Registry.tie_conflict.cfg`.
#[test]
fn full_tie_conflict_winner_differs_from_lookup() {
    let mut origin = Registry::new();
    let first = origin.register(NAME, pid(1), NODE, TS);
    let second = origin.register(NAME, pid(2), NODE, TS);

    let mut replica = Registry::new();
    replica.merge_delta(add(pid(1), first, TS, NODE));
    replica.merge_delta(add(pid(2), second, TS, NODE));

    let conflicts = replica.take_conflicts();
    assert_eq!(conflicts.len(), 1, "same name, different tag and PID");
    assert_eq!(conflicts[0].winner.pid, pid(1));
    assert_eq!(conflicts[0].loser.pid, pid(2));
    assert_eq!(winner(&replica), pid(2));
}

/// Replicas holding the same tied entries disagree on the winner when the
/// deltas arrived in different orders, so lookup convergence needs `NoTsTie`.
#[test]
fn full_tie_replicas_disagree_after_full_exchange() {
    let mut origin = Registry::new();
    let first = origin.register(NAME, pid(1), NODE, TS);
    let second = origin.register(NAME, pid(2), NODE, TS);

    let mut reordered = Registry::new();
    reordered.merge_delta(add(pid(2), second, TS, NODE));
    reordered.merge_delta(add(pid(1), first, TS, NODE));

    let held = reordered.generate_deltas();
    let sent = origin.generate_deltas();
    assert_eq!(held.len(), sent.len());
    assert!(sent.iter().all(|d| held.contains(d)), "same live entries");
    assert_eq!(winner(&origin), pid(2));
    assert_eq!(winner(&reordered), pid(1));
}

/// With strictly increasing timestamps per node (`NoTsTie`) every delivery
/// order yields the same lookup winner, and each merge-time conflict names it.
#[test]
fn strict_timestamps_make_winner_and_conflict_order_independent() {
    let mut origin = Registry::new();
    let older = origin.register(NAME, pid(1), NODE, TS);
    let newer = origin.register(NAME, pid(2), NODE, TS + 1);
    let older_add = add(pid(1), older, TS, NODE);
    let newer_add = add(pid(2), newer, TS + 1, NODE);

    let mut in_order = Registry::new();
    in_order.merge_delta(older_add.clone());
    in_order.merge_delta(newer_add.clone());
    let mut reordered = Registry::new();
    reordered.merge_delta(newer_add);
    reordered.merge_delta(older_add);

    assert_eq!(winner(&origin), pid(2));
    for replica in [&mut in_order, &mut reordered] {
        assert_eq!(winner(replica), pid(2));
        let conflicts = replica.take_conflicts();
        assert_eq!(conflicts.len(), 1);
        assert_eq!(conflicts[0].winner.pid, pid(2));
        assert_eq!(conflicts[0].loser.pid, pid(1));
    }
}

/// Equal timestamps from different nodes are not a tie: the higher `node_id`
/// wins on both replicas and in both recorded conflicts.
#[test]
fn equal_timestamps_on_different_nodes_resolve_by_node_id() {
    let low_pid = ProcessId::new(1, 1);
    let high_pid = ProcessId::new(2, 1);
    let mut low = Registry::new();
    let low_tag = low.register(NAME, low_pid, 1, TS);
    let mut high = Registry::new();
    let high_tag = high.register(NAME, high_pid, 2, TS);

    low.merge_delta(add(high_pid, high_tag, TS, 2));
    high.merge_delta(add(low_pid, low_tag, TS, 1));

    for replica in [&mut low, &mut high] {
        assert_eq!(winner(replica), high_pid);
        let conflicts = replica.take_conflicts();
        assert_eq!(conflicts.len(), 1);
        assert_eq!(conflicts[0].winner.pid, high_pid);
        assert_eq!(conflicts[0].loser.pid, low_pid);
    }
}
