------------------------------ MODULE Process ------------------------------
\* Process-table lifecycle and monitor micro-step model (v1): rebar@891ac55 plus the S5 fix to
\* ProcessTable::monitor (watcher liveness check and re-check).
\*
\* Rust sources (crates/rebar-core/src/):
\*   process/table.rs:119-122  allocate_pid: AtomicU64 fetch_add, ids start at 1.
\*   process/table.rs:213-259  register_inner: liveness check (219), names.entry claim
\*                             (222-243), names_by_pid push (244), re-check + rollback (250-257).
\*   process/table.rs:269-275  unregister.
\*   process/table.rs:286-318  monitor: watcher check (288-290), target check / noproc (291-294),
\*                             inserts (295-303), watcher re-check (309-310), target re-check +
\*                             noproc (311-316); unlink_monitor (322-333) undoes the inserts.
\*   process/table.rs:339-349  demonitor: monitor_index.remove arbitrates.
\*   process/table.rs:351-354  send_down -> send (152-166): DOWN dropped if watcher is gone.
\*   process/table.rs:378-430  cleanup_process: processes.remove (379), names (382-386),
\*                             target snapshot + index-gated DOWN (389-403), watcher refs (406-414).
\*   runtime.rs:219-244        CleanupGuard: every runtime exit runs cleanup_process.
\*   runtime.rs:134-136        ProcessContext::monitor: watcher = the calling process.
\*   runtime.rs:272-274, 305-307  Runtime::register(name, pid) / Runtime::monitor(watcher, target).
\*   Oracles: process/table.rs:459-499 (single DOWN; no DOWN after demonitor; a dead watcher's
\*   monitor registers nothing).
\*
\* Properties (canonical mapping, mirrored in meta.json):
\*   PidMonotone                 allocate_pid hands out strictly increasing ids, never reused
\*                               (transition witness badPid, not a history max).
\*   NameNeverDeadAtQuiescence   outside an in-flight registration, a name points to a live pid or
\*                               to a pid whose cleanup has not yet run its names step (the
\*                               irreducible window between table.rs:379 and :382). The register
\*                               re-check/rollback (250-257) makes this hold.
\*   DownExactlyOnce             at most one send_down per ref; monitor_index.remove is the arbiter
\*                               (cleanup 396, monitor re-checks 309 and 312).
\*   NoDownAfterDemonitor        no send_down for a ref after a successful demonitor (339-349).
\*   MonitorsCleanedOnExit       after cleanup_process(p): no ref watching p or held by p remains in
\*                               monitors_by_watcher/monitor_index/monitors_by_target, except the
\*                               in-flight monitor() call's own ref between its insert and re-check.
\*   MonitorEventuallyDown       liveness: a monitor whose target is dead delivers its DOWN to the
\*                               watcher's mailbox unless the watcher exited or demonitored first.
\*
\* Mutation (seeded bugs; detectors are updated from effective transitions, never from Mutation):
\*   skip_recheck          register returns without the re-check rollback.
\*   duplicate_down        cleanup fires a DOWN even when monitor_index.remove fails.
\*   demonitor_ignored     demonitor leaves the monitor maps untouched.
\*   skip_watcher_cleanup  cleanup skips the "drop monitors this process held" block.
\*   pid_reuse             allocation may hand out an already-allocated id.
\*   no_down               a fired DOWN never reaches the mailbox.
\*   skip_watcher_recheck  monitor() omits the watcher re-check (309-310); under the external API a
\*                         watcher exiting between its check and the inserts leaks its monitor.
\*
\* MonitorApi (environment, not a bug switch; both are pass configurations):
\*   "context"   ProcessContext::monitor: the watcher is the live caller for the whole synchronous
\*               call (its CleanupGuard cannot drop mid-call). Process.cfg.
\*   "external"  Runtime::monitor(watcher, target): the watcher may exit at any point of the call.
\*               Process.external_watcher.cfg. Before the S5 fix monitor() never checked the
\*               watcher, so a monitor created for a dead watcher stayed in monitor_index and
\*               monitors_by_target until the target exited (this config was an expected violation).
\*   A call whose watcher is already dead returns an inert ref and touches no map, so it changes no
\*   modeled state and is omitted.
\* Registration always uses the external Runtime::register(name, pid) environment: the registered
\* pid may exit mid-call, which is the race the re-check guards.
\*
\* Assumption note: the register check/insert/re-check transient (a dead pid visible via whereis
\* until the rollback) is accepted, so no RegisterRace probe: it is the same race as
\* whereis -> send, a concurrent claim overwrites a dead holder (table.rs:228-233), and the
\* rollback's remove_if (251) never removes another pid's claim.
\*
\* Abstraction: Pids {1,2}; refs {1,2} issued in order (global counter); one name "n"; at most one
\* registration and one monitor() call in flight. SelfMonitors (bound): TRUE in the context configs;
\* FALSE in the external configs, which keeps them at ~25k states (83,171 with self-monitors). A
\* self-monitor's watcher re-check is the same code path as any other's. The monitor_index value of
\* ref r is fixed at creation as (refW[r], refT[r]), so idx is the set of indexed refs and the
\* by_target/by_watcher maps hold refs. reregister's force path, exit hooks and the DOWN reason are
\* not modeled (no property depends on them). Steps follow the design 2.4 split: MonitorInsert does
\* the three inserts, RegisterInsert includes the names_by_pid push, and CleanupName includes the
\* monitors_by_target snapshot (names and monitor maps are disjoint, so no interleaving is lost).
\* monitor()'s two liveness checks are one step, and so are its two re-checks: a death between them
\* yields the same maps as one just before or after (only a DOWN to a dead watcher may differ).
EXTENDS Naturals

CONSTANTS Mutation, MonitorApi, SelfMonitors

Pids == {1, 2}
Refs == {1, 2}
Names == {"n"}
MaxPid == 2
MaxRef == 2
NoPid == 0

VARIABLES
  table, nextPid, allocated, badPid, cpc, fireSet,
  names, byPid, regPid, regPc,
  idx, byTarget, byWatcher, nextRef, refW, refT, monRef, monStep,
  demonitored, fired, sendQ, delivered, downAfterDemonitor

\* table: live pids (processes); cpc: cleanup_process program counter per pid;
\* fireSet: cleanup's monitors_by_target snapshot; byPid: names_by_pid;
\* regPid/regPc: in-flight registration; idx: monitor_index keys; monRef/monStep: in-flight
\* monitor() call; fired: send_down calls per ref (history); sendQ: DOWNs on the way to the
\* mailbox; delivered: refs whose DOWN reached a live watcher's mailbox.
procVars == <<table, nextPid, allocated, badPid, cpc, fireSet>>
nameVars == <<names, byPid, regPid, regPc>>
monVars == <<idx, byTarget, byWatcher, nextRef, refW, refT, monRef, monStep>>
downVars == <<demonitored, fired, sendQ, delivered, downAfterDemonitor>>
vars == <<procVars, nameVars, monVars, downVars>>

Init ==
  /\ table = {}
  /\ nextPid = 1
  /\ allocated = {}
  /\ badPid = FALSE
  /\ cpc = [p \in Pids |-> "none"]
  /\ fireSet = [p \in Pids |-> {}]
  /\ names = [n \in Names |-> NoPid]
  /\ byPid = [p \in Pids |-> {}]
  /\ regPid = NoPid
  /\ regPc = "idle"
  /\ idx = {}
  /\ byTarget = [p \in Pids |-> {}]
  /\ byWatcher = [p \in Pids |-> {}]
  /\ nextRef = 1
  /\ refW = [r \in Refs |-> NoPid]
  /\ refT = [r \in Refs |-> NoPid]
  /\ monRef = 0
  /\ monStep = "none"
  /\ demonitored = {}
  /\ fired = [r \in Refs |-> 0]
  /\ sendQ = [r \in Refs |-> 0]
  /\ delivered = {}
  /\ downAfterDemonitor = FALSE

Inc2(x) == IF x < 2 THEN x + 1 ELSE 2

InFlight(r) == monStep = "inserted" /\ monRef = r

\* p is the watcher of the in-flight monitor() call (action-level disjunctions do not short-circuit).
InCall(p) == monStep # "none" /\ refW[monRef] = p

\* send_down: every call is counted; the DOWN heads for the mailbox unless no_down drops it.
SendDown(r) ==
  /\ fired' = [fired EXCEPT ![r] = Inc2(fired[r])]
  /\ sendQ' = (IF Mutation = "no_down" THEN sendQ ELSE [sendQ EXCEPT ![r] = Inc2(sendQ[r])])
  /\ downAfterDemonitor' = (downAfterDemonitor \/ (r \in demonitored))

NoSend == UNCHANGED <<fired, sendQ, downAfterDemonitor>>

---------------------------------------------------------------------------
\* Safety properties

PidMonotone == ~badPid

NameNeverDeadAtQuiescence ==
  regPc = "idle" =>
    \A n \in Names :
      IF names[n] = NoPid THEN TRUE ELSE (names[n] \in table \/ cpc[names[n]] = "names")

DownExactlyOnce == \A r \in Refs : fired[r] <= 1

NoDownAfterDemonitor == ~downAfterDemonitor

\* Only the in-flight monitor() call's own ref (between its insert and its re-check) is exempt:
\* the re-check, not cleanup, owns that ref. Every other ref must be gone once p is cleaned up.
MonitorsCleanedOnExit ==
  \A p \in Pids : cpc[p] = "done" =>
    /\ \A r \in byWatcher[p] : InFlight(r)
    /\ \A r \in idx : (refW[r] = p \/ refT[r] = p) => InFlight(r)
    /\ \A r \in byTarget[p] : InFlight(r)
    /\ \A q \in Pids : \A r \in byTarget[q] : refW[r] = p => InFlight(r)

\* Liveness property

Owed(r) == refT[r] # NoPid /\ refT[r] \notin table
Settled(r) == r \in delivered \/ refW[r] \notin table \/ r \in demonitored

\* One temporal formula (not \A r : [] ...) so the checker reports this property by name.
MonitorEventuallyDown == [](\A r \in Refs : (Owed(r) => <>Settled(r)))

---------------------------------------------------------------------------
\* Spawn and exit

\* allocate_pid + insert (spawn): fetch_add hands out the next id; pid_reuse may re-issue one.
Allocate(p) ==
  /\ p \notin table
  /\ \/ (p = nextPid /\ nextPid <= MaxPid)
     \/ (Mutation = "pid_reuse" /\ p \in allocated)
  /\ table' = table \cup {p}
  /\ allocated' = allocated \cup {p}
  /\ nextPid' = (IF p = nextPid THEN nextPid + 1 ELSE nextPid)
  /\ badPid' = (badPid \/ (\E q \in allocated : q >= p))
  /\ UNCHANGED <<cpc, fireSet>>
  /\ UNCHANGED <<nameVars, monVars, downVars>>

\* CleanupGuard -> cleanup_process: processes.remove (table.rs:379). Under the context API a
\* watcher cannot exit inside its own synchronous monitor() call.
Exit(p) ==
  /\ p \in table
  /\ (MonitorApi = "external" \/ ~InCall(p))
  /\ table' = table \ {p}
  /\ cpc' = [cpc EXCEPT ![p] = "names"]
  /\ UNCHANGED <<nextPid, allocated, badPid, fireSet>>
  /\ UNCHANGED <<nameVars, monVars, downVars>>

\* names_by_pid.remove + names.remove_if(== p) (table.rs:382-386), then the monitors_by_target
\* snapshot (table.rs:389). Names and monitor maps are disjoint, so one step loses no interleaving.
\* A name claimed for p after this step is the register re-check's job; a monitor inserted after
\* the snapshot is the monitor re-check's job.
CleanupName(p) ==
  /\ cpc[p] = "names"
  /\ names' = [n \in Names |-> IF n \in byPid[p] /\ names[n] = p THEN NoPid ELSE names[n]]
  /\ byPid' = [byPid EXCEPT ![p] = {}]
  /\ fireSet' = [fireSet EXCEPT ![p] = byTarget[p]]
  /\ byTarget' = [byTarget EXCEPT ![p] = {}]
  /\ cpc' = [cpc EXCEPT ![p] = "fire"]
  /\ UNCHANGED <<table, nextPid, allocated, badPid, regPid, regPc>>
  /\ UNCHANGED <<idx, byWatcher, nextRef, refW, refT, monRef, monStep>>
  /\ UNCHANGED downVars

\* One snapshot entry (table.rs:390-401): fire only if monitor_index.remove succeeds.
\* duplicate_down fires even when the removal fails.
FireDown(p, r) ==
  /\ cpc[p] = "fire"
  /\ r \in fireSet[p]
  /\ fireSet' = [fireSet EXCEPT ![p] = fireSet[p] \ {r}]
  /\ IF r \in idx
       THEN ( /\ idx' = idx \ {r}
              /\ byWatcher' = [byWatcher EXCEPT ![refW[r]] = byWatcher[refW[r]] \ {r}]
              /\ SendDown(r) )
       ELSE ( /\ UNCHANGED <<idx, byWatcher>>
              /\ IF Mutation = "duplicate_down" THEN SendDown(r) ELSE NoSend )
  /\ UNCHANGED <<table, nextPid, allocated, badPid, cpc>>
  /\ UNCHANGED <<byTarget, nextRef, refW, refT, monRef, monStep>>
  /\ UNCHANGED <<demonitored, delivered>>
  /\ UNCHANGED nameVars

\* monitors_by_watcher.remove, then per ref monitor_index.remove and, if that succeeded, the
\* target-side retain (table.rs:406-414). skip_watcher_cleanup skips the whole block.
DropWatcherMonitors(p) ==
  /\ cpc[p] = "fire"
  /\ fireSet[p] = {}
  /\ cpc' = [cpc EXCEPT ![p] = "done"]
  /\ IF Mutation = "skip_watcher_cleanup"
       THEN UNCHANGED <<idx, byTarget, byWatcher>>
       ELSE ( /\ byWatcher' = [byWatcher EXCEPT ![p] = {}]
              /\ idx' = idx \ byWatcher[p]
              /\ byTarget' = [q \in Pids |-> byTarget[q] \ (byWatcher[p] \cap idx)] )
  /\ UNCHANGED <<table, nextPid, allocated, badPid, fireSet>>
  /\ UNCHANGED <<nextRef, refW, refT, monRef, monStep>>
  /\ UNCHANGED <<nameVars, downVars>>

\* send_down -> send (table.rs:152-166): the DOWN reaches the mailbox only if the watcher is
\* still in the table; otherwise the send error is ignored.
DeliverDown(r) ==
  /\ sendQ[r] > 0
  /\ sendQ' = [sendQ EXCEPT ![r] = sendQ[r] - 1]
  /\ delivered' = (IF refW[r] \in table THEN delivered \cup {r} ELSE delivered)
  /\ UNCHANGED <<demonitored, fired, downAfterDemonitor>>
  /\ UNCHANGED <<procVars, nameVars, monVars>>

---------------------------------------------------------------------------
\* Name registration (Runtime::register(name, pid) -> register_inner) and unregister

\* Liveness check (table.rs:219-221).
RegisterCheck(p) ==
  /\ regPc = "idle"
  /\ p \in table
  /\ regPid' = p
  /\ regPc' = "checked"
  /\ UNCHANGED <<names, byPid>>
  /\ UNCHANGED <<procVars, monVars, downVars>>

\* names.entry (table.rs:222-243) and the names_by_pid push (244) as one step (design 2.4):
\* ours -> Ok; live holder -> NameTaken; dead holder or vacant -> claim, retaining the name away
\* from the previous holder's names_by_pid entry.
RegisterInsert ==
  /\ regPc = "checked"
  /\ LET e == names["n"]
     IN ( \/ ( /\ (e = regPid \/ e \in table)
               /\ regPid' = NoPid
               /\ regPc' = "idle"
               /\ UNCHANGED <<names, byPid>> )
          \/ ( /\ e # regPid
               /\ e \notin table
               /\ names' = [names EXCEPT !["n"] = regPid]
               /\ byPid' = [q \in Pids |->
                              IF q = regPid THEN byPid[q] \cup {"n"}
                              ELSE IF q = e THEN byPid[q] \ {"n"}
                              ELSE byPid[q]]
               /\ regPc' = "inserted"
               /\ UNCHANGED regPid ) )
  /\ UNCHANGED <<procVars, monVars, downVars>>

\* Re-check passes (table.rs:250): the pid is alive, the registration stands.
RegisterRecheck ==
  /\ regPc = "inserted"
  /\ regPid \in table
  /\ regPid' = NoPid
  /\ regPc' = "idle"
  /\ UNCHANGED <<names, byPid>>
  /\ UNCHANGED <<procVars, monVars, downVars>>

\* Re-check fails (table.rs:250-257): names.remove_if(== pid) and names_by_pid retain.
\* skip_recheck returns without the rollback.
RegisterRollback ==
  /\ regPc = "inserted"
  /\ regPid \notin table
  /\ regPid' = NoPid
  /\ regPc' = "idle"
  /\ IF Mutation = "skip_recheck"
       THEN UNCHANGED <<names, byPid>>
       ELSE ( /\ names' = [n \in Names |-> IF names[n] = regPid THEN NoPid ELSE names[n]]
              /\ byPid' = [byPid EXCEPT ![regPid] = byPid[regPid] \ {"n"}] )
  /\ UNCHANGED <<procVars, monVars, downVars>>

\* unregister (table.rs:269-275).
Unregister ==
  /\ names["n"] # NoPid
  /\ names' = [names EXCEPT !["n"] = NoPid]
  /\ byPid' = [byPid EXCEPT ![names["n"]] = byPid[names["n"]] \ {"n"}]
  /\ UNCHANGED <<regPid, regPc>>
  /\ UNCHANGED <<procVars, monVars, downVars>>

---------------------------------------------------------------------------
\* Monitors

Issue(w, t) ==
  /\ refW' = [refW EXCEPT ![nextRef] = w]
  /\ refT' = [refT EXCEPT ![nextRef] = t]
  /\ nextRef' = nextRef + 1

\* MonitorRef::new + watcher and target liveness checks see both alive (table.rs:287-291).
MonitorCheck(w, t) ==
  /\ monStep = "none"
  /\ nextRef <= MaxRef
  /\ w \in table
  /\ (IF SelfMonitors THEN TRUE ELSE w # t)
  /\ t \in table
  /\ Issue(w, t)
  /\ monRef' = nextRef
  /\ monStep' = "checked"
  /\ UNCHANGED <<idx, byTarget, byWatcher>>
  /\ UNCHANGED <<procVars, nameVars, downVars>>

\* Live watcher, dead target: immediate noproc DOWN, nothing inserted (table.rs:288-294).
MonitorNoproc(w, t) ==
  /\ monStep = "none"
  /\ nextRef <= MaxRef
  /\ w \in table
  /\ (IF SelfMonitors THEN TRUE ELSE w # t)
  /\ t \in allocated \ table
  /\ Issue(w, t)
  /\ SendDown(nextRef)
  /\ UNCHANGED <<idx, byTarget, byWatcher, monRef, monStep>>
  /\ UNCHANGED <<demonitored, delivered>>
  /\ UNCHANGED <<procVars, nameVars>>

\* monitor_index.insert + monitors_by_target push + monitors_by_watcher push (table.rs:295-303).
MonitorInsert ==
  /\ monStep = "checked"
  /\ idx' = idx \cup {monRef}
  /\ byTarget' = [byTarget EXCEPT ![refT[monRef]] = byTarget[refT[monRef]] \cup {monRef}]
  /\ byWatcher' = [byWatcher EXCEPT ![refW[monRef]] = byWatcher[refW[monRef]] \cup {monRef}]
  /\ monStep' = "inserted"
  /\ UNCHANGED <<nextRef, refW, refT, monRef>>
  /\ UNCHANGED <<procVars, nameVars, downVars>>

\* unlink_monitor (table.rs:322-333): drop ref r from both per-pid indexes.
Unlink(r) ==
  /\ byTarget' = [byTarget EXCEPT ![refT[r]] = byTarget[refT[r]] \ {r}]
  /\ byWatcher' = [byWatcher EXCEPT ![refW[r]] = byWatcher[refW[r]] \ {r}]

\* Re-checks (table.rs:309-316): if the watcher died and monitor_index.remove succeeds, unlink with
\* no DOWN; else if the target died and the removal succeeds, unlink and fire noproc; otherwise
\* monitor() returns. skip_watcher_recheck omits the watcher branch.
MonitorRecheck ==
  /\ monStep = "inserted"
  /\ monStep' = "none"
  /\ monRef' = 0
  /\ IF Mutation # "skip_watcher_recheck" /\ refW[monRef] \notin table /\ monRef \in idx
       THEN ( /\ idx' = idx \ {monRef}
              /\ Unlink(monRef)
              /\ NoSend )
       ELSE IF refT[monRef] \notin table /\ monRef \in idx
       THEN ( /\ idx' = idx \ {monRef}
              /\ Unlink(monRef)
              /\ SendDown(monRef) )
       ELSE ( /\ UNCHANGED <<idx, byTarget, byWatcher>>
              /\ NoSend )
  /\ UNCHANGED <<nextRef, refW, refT>>
  /\ UNCHANGED <<demonitored, delivered>>
  /\ UNCHANGED <<procVars, nameVars>>

\* demonitor (table.rs:339-349) succeeds when monitor_index.remove finds the ref; the caller holds
\* the ref only after monitor() returned. demonitor_ignored records the call, maps stay live.
Demonitor(r) ==
  /\ r \in idx
  /\ (monStep = "none" \/ monRef # r)
  /\ demonitored' = demonitored \cup {r}
  /\ IF Mutation = "demonitor_ignored"
       THEN UNCHANGED <<idx, byTarget, byWatcher>>
       ELSE ( /\ idx' = idx \ {r}
              /\ byTarget' = [byTarget EXCEPT ![refT[r]] = byTarget[refT[r]] \ {r}]
              /\ byWatcher' = [byWatcher EXCEPT ![refW[r]] = byWatcher[refW[r]] \ {r}] )
  /\ UNCHANGED <<nextRef, refW, refT, monRef, monStep>>
  /\ UNCHANGED <<fired, sendQ, delivered, downAfterDemonitor>>
  /\ UNCHANGED <<procVars, nameVars>>

---------------------------------------------------------------------------

Next ==
  \/ \E p \in Pids :
       \/ Allocate(p)
       \/ Exit(p)
       \/ CleanupName(p)
       \/ DropWatcherMonitors(p)
       \/ RegisterCheck(p)
  \/ \E p \in Pids, r \in Refs : FireDown(p, r)
  \/ RegisterInsert
  \/ RegisterRecheck
  \/ RegisterRollback
  \/ Unregister
  \/ \E w, t \in Pids : MonitorCheck(w, t) \/ MonitorNoproc(w, t)
  \/ MonitorInsert
  \/ MonitorRecheck
  \/ \E r \in Refs : Demonitor(r) \/ DeliverDown(r)

\* Fair completion of in-flight monitor() calls, exit cleanup, and mailbox delivery. Spawn, exit,
\* registration, monitor() calls and demonitor are environment choices and are not fair.
Fairness ==
  /\ WF_vars(MonitorInsert)
  /\ WF_vars(MonitorRecheck)
  /\ \A p \in Pids : WF_vars(CleanupName(p))
  /\ \A p \in Pids : WF_vars(\E r \in Refs : FireDown(p, r))
  /\ \A p \in Pids : WF_vars(DropWatcherMonitors(p))
  /\ \A r \in Refs : WF_vars(DeliverDown(r))

Spec == Init /\ [][Next]_vars /\ Fairness

=============================================================================
