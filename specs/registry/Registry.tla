------------------------------- MODULE Registry -------------------------------
\* OR-Set global name registry model.
\*
\* Models crates/rebar-cluster/src/registry/orset.rs (semantics unchanged
\* since SHA 891ac55; line numbers refer to the current file):
\*   Registry::register            :273      Register(n)
\*   Registry::lookup              :290      LookupWinner, post-insert lookup
\*   Registry::unregister          :304      Unregister(n)
\*   Registry::tombstone           :125-144  CapAdd (retained tombstones)
\*   Registry::enforce_tombstone_cap :212-219 CapAdd (oldest-first eviction)
\*   Registry::reap_tag            :188-198  ApplyRemove (reap by tag, via the
\*                                           tag_names index kept by
\*                                           insert_live/unindex_tag :147-185)
\*   Registry::merge_delta Add     :377-412  ApplyAdd (tombstone check :379,
\*                                           idempotent :382-386, conflict
\*                                           :390-393, NameConflict :395-411)
\*   Registry::merge_delta Remove  :413-418  ApplyRemove
\*   Registry::lww_cmp             :424-428  LwwGt
\*   Registry::generate_deltas     :443-462  SendAdd/SendRemove, SyncAll
\* Not modeled: remove_by_pid/remove_by_node (unregister-shaped tombstoning
\* by filter), expire_tombstones (v2), more than one name, take_conflicts
\* (draining records does not affect entries or tombstones).
\*
\* Abstraction function:
\*   entries[n]      replica n's live Vec for the single name "n", as a set
\*                   of [tag, pid, ts, node]; dups[n] are tags that have a
\*                   second (identical) Vec copy.
\*   tomb[n]         retained tombstone tags of replica n.
\*   removedAny      every tag ever tombstoned at any replica, including
\*                   cap-evicted ones (UUIDs are never reused).
\*   everRemoved[n]  every tag ever tombstoned at n; recorded only in Mode
\*                   "cap", the only mode that checks NoResurrectionEver.
\*   everLive        every registered entry; recorded only in Mode "cap",
\*                   where DelayedAdd replays an original Add delta.
\*   lastTs[n]       last timestamp node n passed to register.
\*   inflight        per-delta replication messages, at most MaxInflight,
\*                   delivered in any order to any replica, arbitrarily late.
\*                   Messages carry no sender, so a Remove for any tag in
\*                   removedAny may be (re)sent: a sound over-approximation
\*                   of unregister's returned deltas and full-sync Removes.
\*   pending[n]      full-sync deltas queued at n (Mode "converge" only).
\*   conflicts[n]    NameConflict records produced by merge_delta at n.
\*   conflictWinnerOk, conflictRecordedOk, reapByTagOk: merge-time history
\*                   detectors, updated from the effective transition only,
\*                   never from Mutation.
\*
\* Assumptions and bounds:
\*   - Tags are globally unique (UUID v4) and never reused after removal,
\*     except by the modeled delayed Add replay (Mode "cap"). Tags are only
\*     compared for equality, so Register takes the least unused tag: a
\*     sound symmetry reduction for these tag-symmetric properties.
\*   - NoTsTie, caller precondition: each node passes strictly increasing
\*     timestamps to register. The Rust API accepts any u64, and lookup and
\*     lww_cmp do not break a full (timestamp, node_id) tie, so the winner
\*     then depends on Vec order (max_by returns the last maximum).
\*     Registry.tie.cfg relaxes only that guard (Mutation "allow_tie") and
\*     fails NoTsTie; Registry.tie_conflict.cfg shows the recorded conflict
\*     winner then diverges from lookup. Characterized in
\*     crates/rebar-cluster/tests/registry_lww.rs. Pass configs assume it.
\*   - Cap eviction: Rust evicts the oldest generation, and a re-tombstoned
\*     tag keeps its generation. Retained tombstones are therefore always
\*     older than newly added ones, which the model honors. The order inside
\*     one retained set or one unregister batch (Vec order) is not tracked,
\*     so any eviction consistent with oldest-first is allowed (a sound
\*     over-approximation; exact for MaxTomb = 1 and single-tag adds).
\*   - NoLiveRetainedTombstoneTag is CONDITIONAL: it covers retained
\*     tombstones only. Cap-evicted tombstones are outside it by design.
\*   - Known limitation, expected violation (design M4): after cap eviction a
\*     delayed Add for a removed tag is accepted again. NoResurrectionEver
\*     fails in Registry.cap.cfg (exit 12). v1 does not change the CRDT.
\*   - Remove deltas carry the registered name or an unknown/wrong one
\*     (Unknown, e.g. an empty full-sync tombstone name). reap_tag ignores
\*     the name, so unless Mutation "remove_by_name" makes it observable
\*     only Unknown is sent: an exact quotient that still exercises the
\*     unknown-name path of RemoveReapsByTag.
\*   - Converge mode is a coarse fair-delivery environment: SyncAll(i, j)
\*     queues all of i's deltas at j (generate_deltas), DrainAll(n) applies
\*     every pending delta at once (tombstones dominate adds), and SyncAll in
\*     both directions plus DrainAll are weakly fair. Safety configs cover
\*     per-delta merge semantics; the converge config covers CRDT union and
\*     tombstone convergence, not per-message scheduling fairness. Its bounds
\*     keep MaxTomb >= |Tags|, so no eviction happens there.
\*   - Mode gates the delayed-Add probe ("cap") and the convergence actions
\*     ("converge"); Mutation only seeds bugs or environment variants.
\* Baseline: rebar@891ac55, everystate 0.4.5. No Print: the runner parses the
\* last non-empty stdout line as JSON.

EXTENDS Naturals, FiniteSets

CONSTANTS Nodes, Tags, Pids, Timestamps, MaxTomb, MaxInflight, Mode, Mutation

VARIABLES entries, tomb, removedAny, everRemoved, everLive, lastTs, inflight,
          pending, quiesced, conflicts, dups, conflictWinnerOk,
          conflictRecordedOk, reapByTagOk

vars == << entries, tomb, removedAny, everRemoved, everLive, lastTs, inflight,
           pending, quiesced, conflicts, dups, conflictWinnerOk,
           conflictRecordedOk, reapByTagOk >>

Mutations == {"none", "remove_by_name", "ignore_cap", "ignore_tombstone",
              "allow_duplicate_add", "bad_conflict_winner",
              "skip_conflict_record", "allow_tie", "drop_sync"}

ASSUME /\ Mode \in {"safety", "cap", "converge"}
       /\ Mutation \in Mutations
       /\ MaxTomb \in Nat /\ MaxTomb >= 1
       /\ MaxInflight \in Nat
       /\ \A x \in Nodes \cup Tags \cup Pids : x \in Nat
       /\ \A t \in Timestamps : t \in Nat /\ t > 0

Name == "n"
Unknown == "other"

\* ---------------------------------------------------------------------------
\* Helpers
\* ---------------------------------------------------------------------------

AddMsg(e) == [kind |-> "add", tag |-> e.tag, pid |-> e.pid, ts |-> e.ts,
              node |-> e.node, name |-> Name]

RemoveMsg(t, nm) == [kind |-> "remove", tag |-> t, pid |-> 0, ts |-> 0,
                     node |-> 0, name |-> nm]

EntryOf(m) == [tag |-> m.tag, pid |-> m.pid, ts |-> m.ts, node |-> m.node]

CarriedNames ==
  IF Mutation = "remove_by_name" THEN {Name, Unknown} ELSE {Unknown}

\* lww_cmp(a, b).is_gt()
LwwGt(a, b) == a.ts > b.ts \/ (a.ts = b.ts /\ a.node > b.node)

\* A maximal entry; unique when NoTsTie holds. Callers guard S /= {}.
LookupWinner(S) == CHOOSE w \in S : \A x \in S : ~LwwGt(x, w)

LiveTags(n) == { e.tag : e \in entries[n] }

UsedTags == removedAny \cup UNION { LiveTags(n) : n \in Nodes }

\* Least unused tag. Callers guard Tags \ UsedTags /= {}.
FreshTag == CHOOSE t \in Tags \ UsedTags : \A u \in Tags \ UsedTags : t <= u

TsOk(n, ts) ==
  IF Mutation = "allow_tie" THEN ts >= lastTs[n] ELSE ts > lastTs[n]

\* Candidate retained sets after tombstoning the new tags B (B \cap R = {})
\* on top of the retained set R: oldest-first eviction, intra-set order free.
CapAdd(R, B) ==
  LET U == R \cup B
  IN IF Mutation = "ignore_cap" \/ Cardinality(U) <= MaxTomb
     THEN {U}
     ELSE IF Cardinality(U) - MaxTomb <= Cardinality(R)
          THEN { (R \ X) \cup B :
                   X \in { Y \in SUBSET R : Cardinality(Y) = Cardinality(U) - MaxTomb } }
          ELSE { W \in SUBSET B : Cardinality(W) = MaxTomb }

RecordLive(e) == IF Mode = "cap" THEN everLive \cup {e} ELSE everLive

RecordRemoved(n, S) ==
  IF Mode = "cap" THEN [everRemoved EXCEPT ![n] = @ \cup S] ELSE everRemoved

\* ---------------------------------------------------------------------------
\* Properties
\* ---------------------------------------------------------------------------

\* Conditional: retained tombstones only (evicted ones: NoResurrectionEver).
NoLiveRetainedTombstoneTag ==
  \A n \in Nodes : \A e \in entries[n] : e.tag \notin tomb[n]

\* A Remove delta with an unknown/wrong carried name still reaps by tag.
RemoveReapsByTag == reapByTagOk

TombstoneBound == \A n \in Nodes : Cardinality(tomb[n]) <= MaxTomb

NoDuplicateTags ==
  \A n \in Nodes :
    /\ dups[n] = {}
    /\ \A a, b \in entries[n] : a.tag = b.tag => a = b

\* Strict-timestamp caller precondition, checked on every replica.
NoTsTie ==
  \A n \in Nodes : \A a, b \in entries[n] :
    a.tag /= b.tag => ~(a.ts = b.ts /\ a.node = b.node)

ConflictWinnerIsLww ==
  \A n \in Nodes : \A c \in conflicts[n] :
    /\ c.winner.tag /= c.loser.tag
    /\ c.winner.pid /= c.loser.pid
    /\ LwwGt(c.winner, c.loser)

\* At merge time the recorded winner equals the post-insert lookup winner.
ConflictWinnerIsLookupWinner == conflictWinnerOk

\* An accepted merged Add that brings a PID not yet live under the name, while
\* other registrations are live, records a NameConflict (the code's rule,
\* "the prior lookup winner has another tag and PID", is checked against this
\* independent condition). Local register records none.
ConflictRecorded == conflictRecordedOk

\* Expected-violation probe (Mode "cap"): a tag removed at n is never live at
\* n again.
NoResurrectionEver ==
  \A n \in Nodes : \A e \in entries[n] : e.tag \notin everRemoved[n]

Converged ==
  \A i, j \in Nodes : entries[i] = entries[j] /\ tomb[i] = tomb[j]

ConvergesWhenQuiescent == [](quiesced => <>Converged)

\* ---------------------------------------------------------------------------
\* Initial state
\* ---------------------------------------------------------------------------

Init ==
  /\ entries = [n \in Nodes |-> {}]
  /\ tomb = [n \in Nodes |-> {}]
  /\ removedAny = {}
  /\ everRemoved = [n \in Nodes |-> {}]
  /\ everLive = {}
  /\ lastTs = [n \in Nodes |-> 0]
  /\ inflight = {}
  /\ pending = [n \in Nodes |-> {}]
  /\ quiesced = FALSE
  /\ conflicts = [n \in Nodes |-> {}]
  /\ dups = [n \in Nodes |-> {}]
  /\ conflictWinnerOk = TRUE
  /\ conflictRecordedOk = TRUE
  /\ reapByTagOk = TRUE

\* ---------------------------------------------------------------------------
\* Local operations
\* ---------------------------------------------------------------------------

Register(n) ==
  /\ ~quiesced
  /\ Tags \ UsedTags /= {}
  /\ \E pid \in Pids, ts \in Timestamps :
       ( /\ TsOk(n, ts)
         /\ LET e == [tag |-> FreshTag, pid |-> pid, ts |-> ts, node |-> n]
            IN ( /\ entries' = [entries EXCEPT ![n] = @ \cup {e}]
                 /\ everLive' = RecordLive(e)
                 /\ lastTs' = [lastTs EXCEPT ![n] = ts] ) )
  /\ UNCHANGED << tomb, removedAny, everRemoved, inflight, pending, quiesced,
                  conflicts, dups, conflictWinnerOk, conflictRecordedOk,
                  reapByTagOk >>

Unregister(n) ==
  /\ ~quiesced
  /\ entries[n] /= {}
  /\ \E T \in CapAdd(tomb[n], LiveTags(n) \ tomb[n]) :
       ( /\ tomb' = [tomb EXCEPT ![n] = T]
         /\ removedAny' = removedAny \cup LiveTags(n)
         /\ everRemoved' = RecordRemoved(n, LiveTags(n))
         /\ entries' = [entries EXCEPT ![n] = {}]
         /\ dups' = [dups EXCEPT ![n] = {}] )
  /\ UNCHANGED << everLive, lastTs, inflight, pending, quiesced, conflicts,
                  conflictWinnerOk, conflictRecordedOk, reapByTagOk >>

\* ---------------------------------------------------------------------------
\* Merge semantics shared by per-delta replication and the delayed Add
\* ---------------------------------------------------------------------------

\* merge_delta(Add(e)) at n. Sets entries, dups, conflicts and the two
\* conflict detectors; callers fix every other variable.
ApplyAdd(n, e) ==
  LET blocked == e.tag \in tomb[n] /\ Mutation /= "ignore_tombstone"
      live == e.tag \in LiveTags(n)
      accepted == ~blocked /\ (~live \/ Mutation = "allow_duplicate_add")
      hasPrior == entries[n] /= {}
      pw == IF hasPrior THEN LookupWinner(entries[n]) ELSE e
      \* merge_delta's rule: compare against the prior lookup winner only.
      needConflict == accepted /\ hasPrior /\ pw.tag /= e.tag /\ pw.pid /= e.pid
      \* Semantic obligation used by the ConflictRecorded detector.
      priorPids == { x.pid : x \in entries[n] }
      mustRecord == accepted /\ priorPids /= {} /\ e.pid \notin priorPids
      lwwWin == IF LwwGt(e, pw) THEN e ELSE pw
      lwwLose == IF LwwGt(e, pw) THEN pw ELSE e
      rec == IF Mutation = "bad_conflict_winner"
             THEN [winner |-> lwwLose, loser |-> lwwWin]
             ELSE [winner |-> lwwWin, loser |-> lwwLose]
      newConf == IF needConflict /\ Mutation /= "skip_conflict_record"
                 THEN {rec}
                 ELSE {}
      \* lookup after the push: max_by returns the last maximum, so the new
      \* entry wins a full tie.
      postLookup == IF LwwGt(pw, e) THEN pw ELSE e
  IN ( /\ entries' = (IF accepted
                      THEN [entries EXCEPT ![n] = @ \cup {e}]
                      ELSE entries)
       /\ dups' = (IF accepted /\ live
                   THEN [dups EXCEPT ![n] = @ \cup {e.tag}]
                   ELSE dups)
       /\ conflicts' = [conflicts EXCEPT ![n] = @ \cup newConf]
       /\ conflictRecordedOk' = (conflictRecordedOk /\ (mustRecord => newConf /= {}))
       /\ conflictWinnerOk' = (conflictWinnerOk /\ \A c \in newConf : c.winner = postLookup) )

\* merge_delta(Remove{name: nm, tag: t}) at n. Sets tomb, removedAny,
\* everRemoved, entries, dups and reapByTagOk; callers fix the rest.
ApplyRemove(n, t, nm) ==
  LET kept == IF Mutation = "remove_by_name" /\ nm /= Name
              THEN entries[n]
              ELSE { x \in entries[n] : x.tag /= t }
  IN ( /\ (\E T \in CapAdd(tomb[n], {t} \ tomb[n]) : tomb' = [tomb EXCEPT ![n] = T])
       /\ removedAny' = removedAny \cup {t}
       /\ everRemoved' = RecordRemoved(n, {t})
       /\ entries' = [entries EXCEPT ![n] = kept]
       /\ dups' = [dups EXCEPT ![n] = @ \cap { x.tag : x \in kept }]
       /\ reapByTagOk' = (reapByTagOk /\ \A x \in kept : x.tag /= t) )

\* ---------------------------------------------------------------------------
\* Per-delta replication (Mode "safety" / "cap")
\* ---------------------------------------------------------------------------

Send(m) ==
  /\ Mode /= "converge"
  /\ m \notin inflight
  /\ Cardinality(inflight) < MaxInflight
  /\ inflight' = inflight \cup {m}
  /\ UNCHANGED << entries, tomb, removedAny, everRemoved, everLive, lastTs,
                  pending, quiesced, conflicts, dups, conflictWinnerOk,
                  conflictRecordedOk, reapByTagOk >>

SendAdd(n) == \E e \in entries[n] : Send(AddMsg(e))

SendRemove == \E t \in removedAny, nm \in CarriedNames : Send(RemoveMsg(t, nm))

Merge(n) ==
  /\ Mode /= "converge"
  /\ \E m \in inflight :
       ( /\ inflight' = inflight \ {m}
         /\ IF m.kind = "add"
            THEN ( /\ ApplyAdd(n, EntryOf(m))
                   /\ UNCHANGED << tomb, removedAny, everRemoved,
                                   reapByTagOk >> )
            ELSE ( /\ ApplyRemove(n, m.tag, m.name)
                   /\ UNCHANGED << conflicts, conflictWinnerOk,
                                   conflictRecordedOk >> ) )
  /\ UNCHANGED << everLive, lastTs, pending, quiesced >>

\* Mode "cap": a long-delayed Add for a tag removed at n is delivered. It is
\* merged by the faithful rule, so a retained tombstone still rejects it.
DelayedAdd(n) ==
  /\ Mode = "cap"
  /\ \E e \in everLive :
       ( /\ e.tag \in everRemoved[n]
         /\ ApplyAdd(n, e) )
  /\ UNCHANGED << tomb, removedAny, everRemoved, everLive, lastTs, inflight,
                  pending, quiesced, reapByTagOk >>

\* ---------------------------------------------------------------------------
\* Convergence environment (Mode "converge")
\* ---------------------------------------------------------------------------

DeltasOf(i) ==
  { AddMsg(e) : e \in entries[i] } \cup { RemoveMsg(t, Name) : t \in tomb[i] }

SyncAll(i, j) ==
  /\ Mode = "converge"
  /\ i /= j
  /\ pending' = [pending EXCEPT ![j] =
                   @ \cup (IF Mutation = "drop_sync" THEN {} ELSE DeltasOf(i))]
  /\ UNCHANGED << entries, tomb, removedAny, everRemoved, everLive, lastTs,
                  inflight, quiesced, conflicts, dups, conflictWinnerOk,
                  conflictRecordedOk, reapByTagOk >>

DrainAll(n) ==
  /\ Mode = "converge"
  /\ pending[n] /= {}
  /\ LET removed == { m.tag : m \in { x \in pending[n] : x.kind = "remove" } }
         added == { EntryOf(m) : m \in { x \in pending[n] : x.kind = "add" } }
     IN ( \E T \in CapAdd(tomb[n], removed \ tomb[n]) :
            ( /\ tomb' = [tomb EXCEPT ![n] = T]
              /\ removedAny' = removedAny \cup removed
              /\ everRemoved' = RecordRemoved(n, removed)
              /\ entries' = [entries EXCEPT ![n] =
                               { e \in entries[n] \cup added :
                                   e.tag \notin (tomb[n] \cup removed) }]
              /\ pending' = [pending EXCEPT ![n] = {}] ) )
  /\ UNCHANGED << everLive, lastTs, inflight, quiesced, conflicts, dups,
                  conflictWinnerOk, conflictRecordedOk, reapByTagOk >>

Quiesce ==
  /\ Mode = "converge"
  /\ ~quiesced
  /\ quiesced' = TRUE
  /\ UNCHANGED << entries, tomb, removedAny, everRemoved, everLive, lastTs,
                  inflight, pending, conflicts, dups, conflictWinnerOk,
                  conflictRecordedOk, reapByTagOk >>

\* ---------------------------------------------------------------------------
\* Specification
\* ---------------------------------------------------------------------------

Next ==
  \/ \E n \in Nodes :
       ( \/ Register(n)
         \/ Unregister(n)
         \/ SendAdd(n)
         \/ Merge(n)
         \/ DelayedAdd(n)
         \/ DrainAll(n) )
  \/ SendRemove
  \/ Quiesce
  \/ \E i \in Nodes : \E j \in Nodes : SyncAll(i, j)

Fairness ==
  /\ \A i \in Nodes : \A j \in Nodes \ {i} : WF_vars(SyncAll(i, j))
  /\ \A n \in Nodes : WF_vars(DrainAll(n))

Spec == Init /\ [][Next]_vars /\ Fairness

=============================================================================
