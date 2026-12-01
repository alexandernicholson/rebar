---- MODULE Supervisor ----
\* Supervisor restart engine model.
\*
\* Models crates/rebar-core/src/supervisor/spec.rs (RestartType/ChildSpec) and
\* crates/rebar-core/src/supervisor/engine.rs (supervisor_loop,
\* SupervisorState::handle_child_exit, check_restart_limit,
\* shutdown_all_children) at SHA 891ac55.
\*
\* Identity contract (design B2): the code keeps ChildState.pid = Some until the
\* queued ChildExited message is handled, so group membership is computed at
\* handling time from the still-registered slots. The model therefore keeps
\* registered[i] TRUE after the task ends (taskEnded[i]) until HandleExit*
\* processes the event, and drops stale events by incarnation epoch (the code's
\* PID guard). A stale event is never treated as current.
\*
\* Finding (finished-sibling race, fixed in engine.rs): a child whose task has
\* already ended but whose ChildExited is still queued still holds its PID, so
\* the original pid.is_some() group at handling time included it and re-ran it
\* (a Temporary child that had exited normally was started again). With that
\* group rule this model violates NoRestartOfFinishedSibling at depth 4 (Exit 1,
\* Exit 2, HandleExit 1) under one_for_all and rest_for_one. The code now uses
\* ChildState::is_running (PID held and done_rx not yet fired), modeled by
\* excluding taskEnded siblings from the group: a finished child's own exit
\* event owns its restart decision. Rust regression test: engine.rs
\* tests::group_restart_skips_finished_sibling_awaiting_exit_event.
\* Supervisor.finished_sibling.cfg pins the invariant as a pass case.
\*
\* Code fidelity: events are handled only while sup = "running" (the loop
\* returns after Shutdown/escalation), and a group restart that stops a running
\* sibling queues that incarnation's ChildExited, which the epoch check drops.
\* MaxEpoch bounds incarnations; no pass config ever needs a restart past it.
\*
\* Mutation is a string constant selecting a seeded bug; history detectors are
\* updated from the effective transition, never from Mutation.
EXTENDS Naturals, Sequences, FiniteSets

CONSTANTS N, Strategy, MaxRestarts, Window, TMax, MaxEpoch, Permanent, Transient, Temporary, Mutation
Children == 1..N

VARIABLES status, registered, taskEnded, epoch, pending, triggerCauses,
          restartLog, now, sup, stopSeq, groupOk, staleAccepted, finishedSiblingRestarted

vars == <<status, registered, taskEnded, epoch, pending, triggerCauses,
          restartLog, now, sup, stopSeq, groupOk, staleAccepted, finishedSiblingRestarted>>

TypeOf(i) == IF i \in Permanent THEN "permanent"
             ELSE IF i \in Transient THEN "transient"
             ELSE "temporary"

\* RestartType::should_restart (spec.rs): Permanent always, Transient only on
\* abnormal exits, Temporary never. Mutations seed the corresponding bug.
ShouldTrigger(i, reason) ==
    \/ (TypeOf(i) = "permanent" /\ Mutation /= "never_restart_permanent")
    \/ (TypeOf(i) = "transient" /\ reason = "abnormal")
    \/ (TypeOf(i) = "temporary" /\ Mutation = "restart_temporary")
    \/ (TypeOf(i) = "transient" /\ reason = "normal" /\ Mutation = "restart_normal")

Recent(log) == Len(SelectSeq(log, LAMBDA t: now - t <= Window))

SortDesc(S) ==
    IF S = {} THEN <<>>
    ELSE LET m == CHOOSE x \in S: \A y \in S: x >= y
         IN <<m>> \o SortDesc(S \ {m})

Init ==
    /\ status = [i \in Children |-> "running"]
    /\ registered = [i \in Children |-> TRUE]
    /\ taskEnded = [i \in Children |-> FALSE]
    /\ epoch = [i \in Children |-> 1]
    /\ pending = {}
    /\ triggerCauses = [i \in Children |-> {}]
    /\ restartLog = <<>>
    /\ now = 0
    /\ sup = "running"
    /\ stopSeq = <<>>
    /\ groupOk = TRUE
    /\ staleAccepted = FALSE
    /\ finishedSiblingRestarted = FALSE

Tick ==
    /\ now < TMax
    /\ now' = now + 1
    /\ UNCHANGED <<status, registered, taskEnded, epoch, pending, triggerCauses,
                   restartLog, sup, stopSeq, groupOk, staleAccepted, finishedSiblingRestarted>>

\* The child's task completes and queues a ChildExited event. The slot stays
\* registered until the supervisor handles the event (code: pid stays Some).
Exit(i, reason) ==
    /\ status[i] = "running"
    /\ registered[i]
    /\ ~taskEnded[i]
    /\ ~\E ev \in pending: ev.child = i /\ ev.epoch = epoch[i]
    /\ taskEnded' = [taskEnded EXCEPT ![i] = TRUE]
    /\ status' = [status EXCEPT ![i] = "exited"]
    /\ pending' = pending \union {[child |-> i, epoch |-> epoch[i], reason |-> reason]}
    /\ UNCHANGED <<registered, epoch, triggerCauses, restartLog, now, sup,
                   stopSeq, groupOk, staleAccepted, finishedSiblingRestarted>>

\* Group membership at handling time. liveBefore excludes the trigger and any
\* sibling whose task already ended (finished but unhandled): that child's own
\* queued event owns its restart decision, matching the code's is_running()
\* filter (pid.is_some() and the task has not completed).
GroupOf(i, live) ==
    IF Strategy = "one_for_one" THEN {i}
    ELSE IF Strategy = "one_for_all" THEN {i} \cup {j \in Children : j /= i /\ live[j]}
    ELSE {j \in Children : j >= i /\ (j = i \/ live[j])}

\* The supervisor loop handles ChildExited only while running: after
\* escalation or Shutdown it returns and never processes queued events.
HandleExitCurrent(ev) ==
    /\ sup = "running"
    /\ ev \in pending
    /\ ev.epoch = epoch[ev.child]
    /\ registered[ev.child]
    /\ LET liveBefore == [j \in Children |->
                          registered[j] /\ ~taskEnded[j] /\ j /= ev.child]
           group == GroupOf(ev.child, liveBefore)
           liveSet == IF Mutation = "wrong_group" THEN Children ELSE group
           triggerOk == ShouldTrigger(ev.child, ev.reason)
           within == IF Mutation = "ignore_limit" THEN TRUE
                     ELSE Len(SelectSeq(restartLog \o <<now>>,
                                        LAMBDA t: now - t <= Window)) <= MaxRestarts
           stopSet == {j \in liveSet : j /= ev.child /\ registered[j]}
           startSet == liveSet
           \* stop_child aborts a running sibling; its old incarnation still
           \* sends ChildExited (old PID, reason normal), which is stale once
           \* the group restart bumps its epoch. A sibling whose task already
           \* ended has queued its event already and sends nothing new.
           stopEvents == {[child |-> j, epoch |-> epoch[j], reason |-> "normal"] :
                          j \in {k \in stopSet : ~taskEnded[k]}}
           restarting == triggerOk /\ within /\ \A j \in startSet: epoch[j] < MaxEpoch
           escalating == triggerOk /\ ~within
       IN (
       /\ pending' = IF escalating THEN {}
                     ELSE IF restarting THEN (pending \ {ev}) \cup stopEvents
                     ELSE pending \ {ev}
       /\ status' = [j \in Children |->
            IF escalating /\ registered[j] THEN "stopped"
            ELSE IF restarting /\ j \in startSet THEN "running"
            ELSE IF restarting /\ j \in stopSet THEN "stopped"
            ELSE status[j]]
       /\ registered' = [j \in Children |->
            IF escalating THEN
                (IF Mutation = "leave_running_on_escalate" THEN registered[j] ELSE FALSE)
            ELSE IF restarting /\ j \in startSet THEN TRUE
            ELSE IF restarting /\ j \in stopSet THEN FALSE
            ELSE IF j = ev.child THEN FALSE
            ELSE registered[j]]
       /\ taskEnded' = [j \in Children |->
            IF restarting /\ j \in startSet THEN FALSE ELSE taskEnded[j]]
       /\ epoch' = [j \in Children |->
            IF restarting /\ j \in startSet THEN epoch[j] + 1 ELSE epoch[j]]
       /\ triggerCauses' = IF restarting
                           THEN [triggerCauses EXCEPT ![ev.child] = @ \union {ev.reason}]
                           ELSE triggerCauses
       /\ restartLog' = IF restarting THEN Append(restartLog, now) ELSE restartLog
       /\ groupOk' = IF restarting THEN groupOk /\ (liveSet = group) ELSE groupOk
       /\ sup' = IF escalating THEN "escalated" ELSE sup
       /\ stopSeq' = IF escalating THEN stopSeq \o SortDesc({j \in Children : registered[j]})
                     ELSE stopSeq
       /\ staleAccepted' = staleAccepted
       /\ finishedSiblingRestarted' = (finishedSiblingRestarted \/
            (restarting /\ \E j \in startSet \ {ev.child}: taskEnded[j]))
       /\ UNCHANGED <<now>>)

\* Code's PID guard: a stale incarnation (or an unregistered slot) is dropped
\* without changing restart state.
HandleStaleDrop(ev) ==
    /\ sup = "running"
    /\ ev \in pending
    /\ ~(ev.epoch = epoch[ev.child] /\ registered[ev.child])
    /\ Mutation /= "accept_stale"
    /\ pending' = pending \ {ev}
    /\ UNCHANGED <<status, registered, taskEnded, epoch, triggerCauses,
                   restartLog, now, sup, stopSeq, groupOk, staleAccepted,
                   finishedSiblingRestarted>>

HandleStaleAccept(ev) ==
    /\ sup = "running"
    /\ ev \in pending
    /\ ~(ev.epoch = epoch[ev.child] /\ registered[ev.child])
    /\ Mutation = "accept_stale"
    /\ pending' = pending \ {ev}
    /\ registered' = [registered EXCEPT ![ev.child] = FALSE]
    /\ staleAccepted' = TRUE
    /\ UNCHANGED <<status, taskEnded, epoch, triggerCauses,
                   restartLog, now, sup, stopSeq, groupOk, finishedSiblingRestarted>>

HandleAny ==
    \E ev \in pending: HandleExitCurrent(ev) \/ HandleStaleDrop(ev) \/ HandleStaleAccept(ev)

\* Shutdown can be received before queued ChildExited events; the code then
\* never processes them, so they are dropped here too.
StartShutdown ==
    /\ sup = "running"
    /\ sup' = IF \E i \in Children: registered[i] THEN "shutting_down" ELSE "stopped"
    /\ pending' = {}
    /\ UNCHANGED <<status, registered, taskEnded, epoch, triggerCauses,
                   restartLog, now, stopSeq, groupOk, staleAccepted, finishedSiblingRestarted>>

StopNext(j) ==
    /\ sup = "shutting_down"
    /\ registered[j]
    /\ (Mutation = "ignore_shutdown_order" \/
        \A k \in Children: registered[k] => k <= j)
    /\ registered' = [registered EXCEPT ![j] = FALSE]
    /\ status' = [status EXCEPT ![j] = "stopped"]
    /\ stopSeq' = Append(stopSeq, j)
    /\ sup' = IF \A k \in Children: ~registered[k] THEN "stopped" ELSE "shutting_down"
    /\ UNCHANGED <<taskEnded, epoch, pending, triggerCauses, restartLog, now,
                   groupOk, staleAccepted, finishedSiblingRestarted>>

Next ==
    \/ \E i \in Children, r \in {"normal", "abnormal"}: Exit(i, r)
    \/ HandleAny
    \/ StartShutdown
    \/ \E j \in Children: StopNext(j)
    \/ Tick

Spec == Init /\ [][Next]_vars /\ WF_vars(Tick) /\ WF_vars(HandleAny)

TemporaryNeverTriggered ==
    \A i \in Temporary: triggerCauses[i] = {}

TransientOnlyAbnormalTrigger ==
    \A i \in Transient: triggerCauses[i] \subseteq {"abnormal"}

RestartIntensity ==
    Recent(restartLog) <= MaxRestarts

GroupCorrect == groupOk

StaleEventsIgnored == ~staleAccepted

ShutdownDescending ==
    \A k \in 1..(Len(stopSeq) - 1): stopSeq[k] > stopSeq[k + 1]

NoRestartOfFinishedSibling == ~finishedSiblingRestarted

TerminalStopsAll ==
    sup \in {"stopped", "escalated"} => \A i \in Children: ~registered[i]

PermanentEventuallyRunning ==
    \A i \in Permanent:
        [](taskEnded[i] /\ sup = "running" => <>(status[i] = "running" \/ sup /= "running"))

====
