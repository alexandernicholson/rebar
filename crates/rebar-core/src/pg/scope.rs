use std::sync::Arc;

use dashmap::DashMap;
use dashmap::mapref::entry::Entry;
use dashmap::mapref::one::RefMut;
use rustc_hash::FxBuildHasher;

use crate::process::{ProcessId, SendError};
use crate::router::MessageRouter;

/// Errors from process group operations.
#[derive(Debug, thiserror::Error)]
pub enum PgError {
    /// The process is not a member of the specified group.
    #[error("process not a member of group")]
    NotJoined,
}

/// Events delivered to group monitors.
#[derive(Debug, Clone)]
pub enum PgEvent {
    /// One or more processes joined a group.
    Join {
        /// The group name.
        group: String,
        /// PIDs that joined.
        pids: Vec<ProcessId>,
    },
    /// One or more processes left a group.
    Leave {
        /// The group name.
        group: String,
        /// PIDs that left.
        pids: Vec<ProcessId>,
    },
}

/// A process group scope.
///
/// Groups are organized into scopes to partition the namespace.
/// Equivalent to Erlang's `pg` module.
#[derive(Default)]
pub struct PgScope {
    /// Group name -> members; a PID appears once per join.
    ///
    /// Keyed by caller-supplied names, so it keeps the default randomly keyed
    /// `SipHash`: names cannot be chosen to collide.
    groups: DashMap<Arc<str>, Vec<ProcessId>>,
    /// Reverse index: PID -> the groups it belongs to, with a membership
    /// count per group.
    ///
    /// Lets [`remove_pid`](Self::remove_pid), which an attached scope runs on
    /// every process exit, touch only the exiting process's groups instead of
    /// scanning the whole scope. Every `(group, pid)` membership change updates
    /// both maps while that group's entry is locked, so they never disagree.
    /// Lock order is always `groups` before `groups_by_pid`. Keyed by
    /// runtime-allocated PIDs, so the faster `FxHash` is safe here.
    groups_by_pid: DashMap<ProcessId, Memberships, FxBuildHasher>,
}

impl PgScope {
    /// Create a new empty scope.
    #[must_use]
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    // --- Membership ---

    /// Add a process to a group. A process can join the same group multiple times.
    ///
    /// Equivalent to Erlang's `pg:join/3`.
    pub fn join(&self, group: &str, pid: ProcessId) {
        let mut members = self.group_mut(group);
        members.push(pid);
        self.index_add(members.key(), pid);
    }

    /// Add multiple processes to a group.
    pub fn join_many(&self, group: &str, pids: &[ProcessId]) {
        if pids.is_empty() {
            return;
        }
        let mut members = self.group_mut(group);
        members.extend_from_slice(pids);
        for &pid in pids {
            self.index_add(members.key(), pid);
        }
    }

    /// Remove one membership of a process from a group.
    ///
    /// If the process joined multiple times, only one membership is removed.
    /// Equivalent to Erlang's `pg:leave/3`.
    ///
    /// # Errors
    ///
    /// Returns `PgError::NotJoined` if the process is not a member of the group.
    pub fn leave(&self, group: &str, pid: ProcessId) -> Result<(), PgError> {
        let mut members = self.groups.get_mut(group).ok_or(PgError::NotJoined)?;
        let pos = members
            .iter()
            .position(|&p| p == pid)
            .ok_or(PgError::NotJoined)?;
        members.swap_remove(pos);
        self.index_remove(group, pid, false);
        if members.is_empty() {
            drop(members);
            // Re-check under the write lock: a concurrent join may have refilled it.
            self.groups.remove_if(group, |_, v| v.is_empty());
        }
        Ok(())
    }

    // --- Queries ---

    /// Get all members of a group.
    ///
    /// Equivalent to Erlang's `pg:get_members/2`.
    #[must_use]
    pub fn get_members(&self, group: &str) -> Vec<ProcessId> {
        self.groups
            .get(group)
            .map_or_else(Vec::new, |entry| entry.value().clone())
    }

    /// Get members of a group on a specific node.
    ///
    /// Equivalent to Erlang's `pg:get_local_members/2`.
    #[must_use]
    pub fn get_local_members(&self, group: &str, node_id: u64) -> Vec<ProcessId> {
        self.groups.get(group).map_or_else(Vec::new, |entry| {
            entry
                .value()
                .iter()
                .filter(|p| p.node_id() == node_id)
                .copied()
                .collect()
        })
    }

    /// List all groups in this scope.
    ///
    /// Equivalent to Erlang's `pg:which_groups/1`.
    #[must_use]
    pub fn which_groups(&self) -> Vec<String> {
        self.groups
            .iter()
            .map(|e| String::from(&**e.key()))
            .collect()
    }

    // --- Lifecycle ---

    /// Remove all memberships for a process (called on process death).
    ///
    /// A process in no group costs one hash probe; otherwise only the groups
    /// the process belongs to are touched.
    pub fn remove_pid(&self, pid: ProcessId) {
        let Some((_, memberships)) = self.groups_by_pid.remove(&pid) else {
            return;
        };
        for group in memberships.into_groups() {
            let Entry::Occupied(mut members) = self.groups.entry(group) else {
                continue;
            };
            members.get_mut().retain(|&p| p != pid);
            // A join racing with this call may have re-indexed the group after
            // the index entry was taken above. The group is locked, so forget
            // it now to keep both maps in agreement.
            if self.groups_by_pid.contains_key(&pid) {
                self.index_remove(members.key(), pid, true);
            }
            if members.get().is_empty() {
                members.remove();
            }
        }
    }

    /// Remove all memberships for a node (called on node disconnect).
    pub fn remove_node(&self, node_id: u64) {
        let mut empty_groups = Vec::new();
        for mut entry in self.groups.iter_mut() {
            let (group, members) = entry.pair_mut();
            members.retain(|&pid| {
                let keep = pid.node_id() != node_id;
                if !keep {
                    self.index_remove(group, pid, true);
                }
                keep
            });
            if members.is_empty() {
                empty_groups.push(Arc::clone(group));
            }
        }
        for group in empty_groups {
            self.groups.remove_if(&group, |_, v| v.is_empty());
        }
    }

    // --- Messaging convenience ---

    /// Send a message to all members of a group.
    ///
    /// Returns a result for each member send attempt.
    pub fn broadcast(
        &self,
        group: &str,
        from: ProcessId,
        payload: &rmpv::Value,
        router: &dyn MessageRouter,
    ) -> Vec<Result<(), SendError>> {
        let members = self.get_members(group);
        members
            .iter()
            .map(|&dest| router.route(from, dest, payload.clone()))
            .collect()
    }

    /// Get the number of members in a group.
    #[must_use]
    pub fn member_count(&self, group: &str) -> usize {
        self.groups.get(group).map_or(0, |e| e.value().len())
    }

    // --- Index maintenance ---

    /// Lock `group`'s member list, creating the group if it does not exist.
    fn group_mut(&self, group: &str) -> RefMut<'_, Arc<str>, Vec<ProcessId>> {
        if let Some(members) = self.groups.get_mut(group) {
            return members;
        }
        self.groups.entry(Arc::from(group)).or_default()
    }

    /// Record one more membership of `pid` in `group`.
    ///
    /// Call with `group`'s entry locked so both maps change together.
    fn index_add(&self, group: &Arc<str>, pid: ProcessId) {
        match self.groups_by_pid.entry(pid) {
            Entry::Occupied(mut memberships) => memberships.get_mut().add(group),
            Entry::Vacant(slot) => {
                slot.insert(Memberships::new(group));
            }
        }
    }

    /// Forget one membership of `pid` in `group`, or all of them if `all`.
    ///
    /// Call with `group`'s entry locked so both maps change together.
    fn index_remove(&self, group: &str, pid: ProcessId, all: bool) {
        if let Entry::Occupied(mut memberships) = self.groups_by_pid.entry(pid)
            && memberships.get_mut().remove(group, all)
        {
            memberships.remove();
        }
    }
}

/// The groups one process belongs to, each with its membership count.
///
/// The first group is stored inline, so a process in a single group costs no
/// allocation beyond its index entry.
struct Memberships {
    first: (Arc<str>, usize),
    rest: Vec<(Arc<str>, usize)>,
}

impl Memberships {
    fn new(group: &Arc<str>) -> Self {
        Self {
            first: (Arc::clone(group), 1),
            rest: Vec::new(),
        }
    }

    fn add(&mut self, group: &Arc<str>) {
        if self.first.0 == *group {
            self.first.1 += 1;
        } else if let Some((_, count)) = self.rest.iter_mut().find(|(g, _)| g == group) {
            *count += 1;
        } else {
            self.rest.push((Arc::clone(group), 1));
        }
    }

    /// Forget one membership in `group`, or all of them if `all`. Returns
    /// whether the process is left in no group.
    fn remove(&mut self, group: &str, all: bool) -> bool {
        if *self.first.0 == *group {
            if !all && self.first.1 > 1 {
                self.first.1 -= 1;
                return false;
            }
            return match self.rest.pop() {
                Some(next) => {
                    self.first = next;
                    false
                }
                None => true,
            };
        }
        if let Some(pos) = self.rest.iter().position(|(g, _)| **g == *group) {
            if !all && self.rest[pos].1 > 1 {
                self.rest[pos].1 -= 1;
            } else {
                self.rest.swap_remove(pos);
            }
        }
        false
    }

    fn into_groups(self) -> impl Iterator<Item = Arc<str>> {
        std::iter::once(self.first.0).chain(self.rest.into_iter().map(|(group, _)| group))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn join_adds_to_group() {
        let scope = PgScope::new();
        let pid = ProcessId::new(1, 1);
        scope.join("workers", pid);
        assert_eq!(scope.get_members("workers"), vec![pid]);
    }

    #[test]
    fn join_same_group_twice() {
        let scope = PgScope::new();
        let pid = ProcessId::new(1, 1);
        scope.join("workers", pid);
        scope.join("workers", pid);
        assert_eq!(scope.get_members("workers").len(), 2);
    }

    #[test]
    fn join_multiple_groups() {
        let scope = PgScope::new();
        let pid = ProcessId::new(1, 1);
        scope.join("a", pid);
        scope.join("b", pid);
        assert_eq!(scope.get_members("a"), vec![pid]);
        assert_eq!(scope.get_members("b"), vec![pid]);
    }

    #[test]
    fn leave_removes_from_group() {
        let scope = PgScope::new();
        let pid = ProcessId::new(1, 1);
        scope.join("workers", pid);
        scope.leave("workers", pid).unwrap();
        assert_eq!(scope.get_members("workers"), Vec::<ProcessId>::new());
    }

    #[test]
    fn leave_one_membership_when_joined_twice() {
        let scope = PgScope::new();
        let pid = ProcessId::new(1, 1);
        scope.join("workers", pid);
        scope.join("workers", pid);
        scope.leave("workers", pid).unwrap();
        assert_eq!(scope.get_members("workers"), vec![pid]);
    }

    #[test]
    fn leave_not_joined_returns_error() {
        let scope = PgScope::new();
        let pid = ProcessId::new(1, 1);
        assert!(matches!(
            scope.leave("workers", pid),
            Err(PgError::NotJoined)
        ));
    }

    #[test]
    fn join_many_adds_all() {
        let scope = PgScope::new();
        let pids = vec![ProcessId::new(1, 1), ProcessId::new(1, 2)];
        scope.join_many("workers", &pids);
        assert_eq!(scope.get_members("workers").len(), 2);
    }

    #[test]
    fn get_members_empty_group() {
        let scope = PgScope::new();
        assert_eq!(scope.get_members("nonexistent"), Vec::<ProcessId>::new());
    }

    #[test]
    fn get_local_members_filters_by_node() {
        let scope = PgScope::new();
        let pid1 = ProcessId::new(1, 1);
        let pid2 = ProcessId::new(2, 1);
        scope.join("workers", pid1);
        scope.join("workers", pid2);
        assert_eq!(scope.get_local_members("workers", 1), vec![pid1]);
        assert_eq!(scope.get_local_members("workers", 2), vec![pid2]);
    }

    #[test]
    fn which_groups_lists_all() {
        let scope = PgScope::new();
        scope.join("a", ProcessId::new(1, 1));
        scope.join("b", ProcessId::new(1, 2));
        let mut groups = scope.which_groups();
        groups.sort();
        assert_eq!(groups, vec!["a", "b"]);
    }

    #[test]
    fn which_groups_empty_scope() {
        let scope = PgScope::new();
        assert_eq!(scope.which_groups(), Vec::<String>::new());
    }

    #[test]
    fn remove_pid_clears_all_memberships() {
        let scope = PgScope::new();
        let pid = ProcessId::new(1, 1);
        scope.join("a", pid);
        scope.join("b", pid);
        scope.remove_pid(pid);
        assert_eq!(scope.get_members("a"), Vec::<ProcessId>::new());
        assert_eq!(scope.get_members("b"), Vec::<ProcessId>::new());
    }

    #[test]
    fn remove_node_clears_all_for_node() {
        let scope = PgScope::new();
        let pid1 = ProcessId::new(1, 1);
        let pid2 = ProcessId::new(1, 2);
        let pid3 = ProcessId::new(2, 1);
        scope.join("workers", pid1);
        scope.join("workers", pid2);
        scope.join("workers", pid3);
        scope.remove_node(1);
        assert_eq!(scope.get_members("workers"), vec![pid3]);
    }

    #[test]
    fn empty_group_removed_after_last_leave() {
        let scope = PgScope::new();
        let pid = ProcessId::new(1, 1);
        scope.join("workers", pid);
        scope.leave("workers", pid).unwrap();
        assert_eq!(scope.which_groups(), Vec::<String>::new());
    }

    #[test]
    fn broadcast_sends_to_all_members() {
        use crate::process::mailbox::Mailbox;
        use crate::process::table::{ProcessHandle, ProcessTable};
        use crate::router::LocalRouter;

        let table = Arc::new(ProcessTable::new(1));
        let pid1 = table.allocate_pid();
        let pid2 = table.allocate_pid();
        let (tx1, mut rx1) = Mailbox::unbounded();
        let (tx2, mut rx2) = Mailbox::unbounded();
        table.insert(pid1, ProcessHandle::new(tx1));
        table.insert(pid2, ProcessHandle::new(tx2));

        let router = LocalRouter::new(table);
        let scope = PgScope::new();
        scope.join("workers", pid1);
        scope.join("workers", pid2);

        let from = ProcessId::new(1, 0);
        let results = scope.broadcast(
            "workers",
            from,
            &rmpv::Value::String("hello".into()),
            &router,
        );
        assert!(results.iter().all(Result::is_ok));

        assert_eq!(rx1.try_recv().unwrap().payload().as_str().unwrap(), "hello");
        assert_eq!(rx2.try_recv().unwrap().payload().as_str().unwrap(), "hello");
    }

    #[test]
    fn broadcast_empty_group() {
        use crate::process::table::ProcessTable;
        use crate::router::LocalRouter;

        let table = Arc::new(ProcessTable::new(1));
        let router = LocalRouter::new(table);
        let scope = PgScope::new();
        let from = ProcessId::new(1, 0);
        let results = scope.broadcast("empty", from, &rmpv::Value::Nil, &router);
        assert!(results.is_empty());
    }

    #[test]
    fn member_count() {
        let scope = PgScope::new();
        assert_eq!(scope.member_count("workers"), 0);
        scope.join("workers", ProcessId::new(1, 1));
        scope.join("workers", ProcessId::new(1, 2));
        assert_eq!(scope.member_count("workers"), 2);
    }

    #[test]
    fn remove_pid_after_partial_leave_clears_remaining_membership() {
        let scope = PgScope::new();
        let pid = ProcessId::new(1, 1);
        scope.join("workers", pid);
        scope.join_many("workers", &[pid]);
        scope.leave("workers", pid).unwrap();
        assert_eq!(scope.get_members("workers"), vec![pid]);
        scope.remove_pid(pid);
        assert_eq!(scope.which_groups(), Vec::<String>::new());
        assert!(scope.groups_by_pid.is_empty());
    }

    #[test]
    fn remove_pid_keeps_other_members_and_their_groups() {
        let scope = PgScope::new();
        let pid1 = ProcessId::new(1, 1);
        let pid2 = ProcessId::new(1, 2);
        scope.join("a", pid1);
        scope.join("a", pid2);
        scope.join("b", pid1);
        scope.remove_pid(pid1);
        assert_eq!(scope.get_members("a"), vec![pid2]);
        assert_eq!(scope.which_groups(), vec!["a"]);
        scope.remove_pid(pid2);
        assert_eq!(scope.which_groups(), Vec::<String>::new());
        assert!(scope.groups_by_pid.is_empty());
    }

    #[test]
    fn remove_node_then_rejoin_is_tracked_for_remove_pid() {
        let scope = PgScope::new();
        let pid = ProcessId::new(1, 1);
        scope.join("a", pid);
        scope.join("a", pid);
        scope.remove_node(1);
        assert_eq!(scope.which_groups(), Vec::<String>::new());
        assert!(scope.groups_by_pid.is_empty());
        scope.join("b", pid);
        scope.remove_pid(pid);
        assert_eq!(scope.which_groups(), Vec::<String>::new());
        assert!(scope.groups_by_pid.is_empty());
    }

    #[test]
    fn join_many_with_no_pids_creates_no_group() {
        let scope = PgScope::new();
        scope.join_many("workers", &[]);
        assert_eq!(scope.which_groups(), Vec::<String>::new());
    }

    #[test]
    fn concurrent_membership_churn_leaves_no_stale_entries() {
        const THREADS: u64 = 4;
        const PIDS_PER_THREAD: u64 = 200;
        let scope = PgScope::new();
        std::thread::scope(|s| {
            for t in 0..THREADS {
                let scope = &scope;
                s.spawn(move || {
                    let pids: Vec<ProcessId> = (0..PIDS_PER_THREAD)
                        .map(|i| ProcessId::new(1, t * PIDS_PER_THREAD + i))
                        .collect();
                    for (i, &pid) in pids.iter().enumerate() {
                        // Groups are shared across threads; every pid joins one
                        // group twice so leave/remove see multiplicity.
                        let shared = format!("g{}", i % 8);
                        scope.join(&shared, pid);
                        scope.join_many(&shared, &[pid]);
                        scope.join(&format!("h{}", i % 3), pid);
                        scope.leave(&shared, pid).unwrap();
                    }
                    for &pid in &pids {
                        scope.remove_pid(pid);
                    }
                });
            }
        });
        assert_eq!(scope.which_groups(), Vec::<String>::new());
        assert!(scope.groups_by_pid.is_empty());
    }
}
