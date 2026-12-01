---------------------------- MODULE Swim ----------------------------
\* SWIM membership / failure-detection safety model (v1).
\* The canonical property -> Rust mapping lives in `meta.json`; this header
\* records the modelled symbols, abstraction, bounds, assumptions, and the
\* stale-timer finding and fix.
\*
\* Rust (source rebar@891ac55; docs/internals/swim-protocol.md disagrees with
\* the source in places, and the model follows the source):
\*   member.rs   Member::{suspect, alive, dead}; MembershipList::
\*               refute_about_self (stale-rumour early return, bump past the
\*               rumour) and apply_update (updates about self only refute).
\*   detector.rs FailureDetector::record_nack (suspect after
\*               1 + indirect_probe_count failures), record_ack,
\*               clear_suspicion, check_suspect_timeouts.
\*   service.rs  SwimService::tick (failed probe -> Suspect gossip; timeout
\*               -> Dead gossip) and handle_envelope (inbound gossip loop).
\*
\* Abstraction:
\*   view[n][m]    n's Member entry for m: [state, inc]; view[n][n] is self.
\*   selfInc[n]    MembershipList::self_incarnation.
\*   failed[n][m]  detector failed_probes; timer[n][m] suspect_timers entry.
\*   localSuspect/localDead  a pending locally originated Suspect/Dead rumour
\*                 (service.rs enqueues these and self-refutations only; it
\*                 never re-gossips inbound updates).
\*   net           in-flight gossip, at most MaxNet updates. Any non-subject
\*                 may consume an update about m (an echo to its originator
\*                 models loss or an echoing peer); the subject may consume
\*                 its own Alive (models a lost refutation).
\*   Nack sets localSuspect whenever the view is Suspect after the failure,
\*   matching service.rs, which re-enqueues Suspect after every failed probe
\*   of a Suspect member, not only on the Alive -> Suspect transition
\*   (failed saturates at Required; further re-gossip would only repeat the
\*   same rumour).
\*
\* Mode = "relay" is an explicit safety over-approximation: RelayDeliver
\* hands an observer n an Alive/Suspect/Dead update about another node from
\* a delayed or third-party sender, at any incarnation in Incs that the
\* subject has reached (inc <= selfInc[about]: only the subject mints
\* incarnations, so honest gossip never runs ahead of it). Delivery is
\* atomic because no property depends on in-flight messages. It makes
\* equal- and lower-incarnation deliveries reachable for
\* AliveStrictlyFresher, DeadSameIncSticks and IncarnationMonotone. It adds
\* behaviours only (sound for safety) and is not used for SWIM liveness,
\* which is deferred.
\*
\* Stale-timer finding (design M1), fixed in Rust: SwimService applied a
\* fresher update for a locally suspected peer but left its detector timer
\* armed, and check_suspect_timeouts marked the peer Dead at its *current*
\* incarnation regardless of state. Fix: an accepted update that advances the
\* incarnation, or that moves the view to Alive/Dead, clears timer and
\* failed (handle_envelope -> FailureDetector::clear_suspicion), and
\* SuspectTimeout requires the view to still be Suspect. NoStaleTimeoutDeath
\* checks it; Mutation = "alive_keeps_timer" (the pre-fix Alive behaviour)
\* violates it. Regression test: crates/rebar-cluster/tests/swim_stale_timer.rs.
\*
\* Stale rumours (design M5): a rumour about self is refuted only if
\* msg.inc >= selfInc[n] (DeliverSelfRumour); older rumours are dropped
\* without a bump (DeliverSelfStale). A refutation goes to
\* max(selfInc + 1, msg.inc + 1) and needs one step of headroom above the
\* rumour: with MaxSelf = 3 a rumour at 3 is refused, never wrapped.
\*
\* Bounds: Nodes = {1, 2}, Incs = {1, 2}, MaxSelf = 3, MaxNet = 1,
\* Required in {1, 2}; every config uses CHECK_DEADLOCK FALSE.
\* Assumptions: fixed membership (no join or removal); MAX_INCARNATION_JUMP is
\* not modelled since all incarnations are tiny; Leave behaves like Dead and
\* is not modelled separately.
\*
\* History detectors (badAlive, badSuspect, badInc, badSelfInc, badRefute,
\* staleBump, deadHi) record the effective transition and never
\* read Mutation. Mutation only enables the faulty transition.
\* No `Print`: the runner parses the last non-empty stdout line as JSON.

EXTENDS Naturals, FiniteSets

CONSTANTS Nodes, Incs, MaxSelf, Required, MaxNet, Mode, Mutation

VARIABLES view, selfInc, failed, timer, net, localSuspect, localDead,
          badAlive, badSuspect, badInc, badSelfInc, badRefute, staleBump,
          deadHi

vars == <<view, selfInc, failed, timer, net, localSuspect, localDead,
          badAlive, badSuspect, badInc, badSelfInc, badRefute, staleBump,
          deadHi>>

Max2(a, b) == IF a > b THEN a ELSE b

Init ==
    /\ view = [n \in Nodes |-> [m \in Nodes |-> [state |-> "alive", inc |-> 1]]]
    /\ selfInc = [n \in Nodes |-> 1]
    /\ failed = [n \in Nodes |-> [m \in Nodes |-> 0]]
    /\ timer = [n \in Nodes |-> [m \in Nodes |-> FALSE]]
    /\ net = {}
    /\ localSuspect = [n \in Nodes |-> [m \in Nodes |-> FALSE]]
    /\ localDead = [n \in Nodes |-> [m \in Nodes |-> FALSE]]
    /\ badAlive = FALSE
    /\ badSuspect = FALSE
    /\ badInc = FALSE
    /\ badSelfInc = FALSE
    /\ badRefute = FALSE
    /\ staleBump = FALSE
    /\ deadHi = [n \in Nodes |-> [m \in Nodes |-> 0]]

\* A probe from n to m failed (record_nack). Alive -> Suspect needs Required
\* (= 1 + indirect_probe_count) failures; "suspect_early" lowers it to one.
Nack(n, m) ==
    /\ n /= m
    /\ view[n][m].state /= "dead"
    /\ failed[n][m] < Required
    /\ LET f == failed[n][m] + 1
           threshold == IF Mutation = "suspect_early" THEN 1 ELSE Required
           trigger == f >= threshold /\ view[n][m].state = "alive"
           suspected == trigger \/ view[n][m].state = "suspect"
       IN
       /\ failed' = [failed EXCEPT ![n][m] = f]
       /\ view' = IF trigger
                 THEN [view EXCEPT ![n][m] = [state |-> "suspect", inc |-> view[n][m].inc]]
                 ELSE view
       /\ timer' = IF trigger THEN [timer EXCEPT ![n][m] = TRUE] ELSE timer
       /\ localSuspect' = IF suspected
                          THEN [localSuspect EXCEPT ![n][m] = TRUE]
                          ELSE localSuspect
       /\ badSuspect' = (badSuspect \/ (trigger /\ f < Required))
       /\ UNCHANGED <<selfInc, net, localDead, badAlive, badInc, badSelfInc,
                      badRefute, staleBump, deadHi>>

\* A direct or indirect ack from m, or any frame from m (record_ack).
Ack(n, m) ==
    /\ n /= m
    /\ view[n][m].state /= "dead"
    /\ failed' = [failed EXCEPT ![n][m] = 0]
    /\ timer' = [timer EXCEPT ![n][m] = FALSE]
    /\ view' = IF view[n][m].state = "suspect"
               THEN [view EXCEPT ![n][m] = [state |-> "alive", inc |-> view[n][m].inc]]
               ELSE view
    /\ UNCHANGED <<selfInc, net, localSuspect, localDead, badAlive, badSuspect,
                   badInc, badSelfInc, badRefute, staleBump, deadHi>>

\* check_suspect_timeouts: only a view that is still Suspect may time out.
SuspectTimeout(n, m) ==
    /\ n /= m
    /\ timer[n][m]
    /\ view[n][m].state = "suspect"
    /\ view' = [view EXCEPT ![n][m] = [state |-> "dead", inc |-> view[n][m].inc]]
    /\ timer' = [timer EXCEPT ![n][m] = FALSE]
    /\ failed' = [failed EXCEPT ![n][m] = 0]
    /\ localDead' = [localDead EXCEPT ![n][m] = TRUE]
    /\ deadHi' = [deadHi EXCEPT ![n][m] = Max2(deadHi[n][m], view[n][m].inc)]
    /\ UNCHANGED <<selfInc, net, localSuspect, badAlive, badSuspect, badInc,
                   badSelfInc, badRefute, staleBump>>

GossipSuspect(n, m) ==
    /\ n /= m
    /\ localSuspect[n][m]
    /\ Cardinality(net) < MaxNet
    /\ net' = net \union {[about |-> m, kind |-> "suspect", inc |-> view[n][m].inc]}
    /\ localSuspect' = [localSuspect EXCEPT ![n][m] = FALSE]
    /\ UNCHANGED <<view, selfInc, failed, timer, localDead, badAlive, badSuspect,
                   badInc, badSelfInc, badRefute, staleBump, deadHi>>

GossipDead(n, m) ==
    /\ n /= m
    /\ localDead[n][m]
    /\ Cardinality(net) < MaxNet
    /\ net' = net \union {[about |-> m, kind |-> "dead", inc |-> view[n][m].inc]}
    /\ localDead' = [localDead EXCEPT ![n][m] = FALSE]
    /\ UNCHANGED <<view, selfInc, failed, timer, localSuspect, badAlive, badSuspect,
                   badInc, badSelfInc, badRefute, staleBump, deadHi>>

\* apply_update for an Alive about self: ignored.
DeliverSelfAlive(n, msg) ==
    /\ msg \in net
    /\ msg.about = n
    /\ msg.kind = "alive"
    /\ net' = net \ {msg}
    /\ UNCHANGED <<view, selfInc, failed, timer, localSuspect, localDead, badAlive,
                   badSuspect, badInc, badSelfInc, badRefute, staleBump, deadHi>>

\* refute_about_self early return: a rumour older than selfInc is dropped.
DeliverSelfStale(n, msg) ==
    /\ msg \in net
    /\ msg.about = n
    /\ msg.kind /= "alive"
    /\ msg.inc < selfInc[n]
    /\ net' = net \ {msg}
    /\ UNCHANGED <<view, selfInc, failed, timer, localSuspect, localDead, badAlive,
                   badSuspect, badInc, badSelfInc, badRefute, staleBump, deadHi>>

\* refute_about_self: bump past the rumour and gossip a refuting Alive.
DeliverSelfRumour(n, msg) ==
    /\ msg \in net
    /\ msg.about = n
    /\ msg.kind /= "alive"
    /\ (msg.inc >= selfInc[n] \/ Mutation = "refute_stale")
    /\ LET next == IF Mutation = "refute_equal"
                   THEN Max2(selfInc[n], msg.inc)
                   ELSE Max2(selfInc[n] + 1, msg.inc + 1) IN (
    /\ next <= MaxSelf
    /\ selfInc' = [selfInc EXCEPT ![n] = next]
    /\ view' = [view EXCEPT ![n][n] =
         IF Mutation = "self_dead"
         THEN [state |-> "dead", inc |-> next]
         ELSE [state |-> "alive", inc |-> next]]
    /\ badSelfInc' = (badSelfInc \/ (next <= selfInc[n]))
    /\ badRefute' = (badRefute \/ (next <= msg.inc))
    /\ staleBump' = (staleBump \/ (msg.inc < selfInc[n]))
    /\ net' = (net \ {msg}) \union
         {[about |-> n, kind |-> "alive", inc |-> next]}
    /\ UNCHANGED <<failed, timer, localSuspect, localDead, badAlive, badSuspect,
                   badInc, deadHi>>)

\* Observer n merges an update about another node (Member::{alive, suspect,
\* dead}) and, per the fix, drops a superseded suspicion (clear_suspicion).
PeerUpdate(n, msg) ==
    LET cur == view[n][msg.about]
        applyAlive == msg.kind = "alive" /\
                      ((msg.inc > cur.inc) \/
                       (Mutation = "alive_not_strict" /\
                        msg.inc = cur.inc /\ cur.state /= "alive") \/
                       (Mutation = "dead_revive_equal" /\
                        msg.inc = cur.inc /\ cur.state = "dead"))
        applySuspect == msg.kind = "suspect" /\
                        cur.state /= "dead" /\ msg.inc >= cur.inc
        applyDead == msg.kind = "dead" /\
                     cur.state /= "dead" /\ msg.inc >= cur.inc
        applyLower == Mutation = "accept_lower_inc" /\
                      msg.kind \in {"suspect", "dead"} /\
                      cur.state /= "dead" /\ msg.inc < cur.inc
        applies == applyAlive \/ applySuspect \/ applyDead \/ applyLower
        newState == [state |-> msg.kind, inc |-> msg.inc]
        clearsTimer == applies /\
                       (newState.state /= "suspect" \/ msg.inc > cur.inc) /\
                       ~(Mutation = "alive_keeps_timer" /\ applyAlive)
    IN (
    /\ view' = IF applies
               THEN [view EXCEPT ![n][msg.about] = newState]
               ELSE view
    /\ timer' = IF clearsTimer
                THEN [timer EXCEPT ![n][msg.about] = FALSE]
                ELSE timer
    /\ failed' = IF clearsTimer
                 THEN [failed EXCEPT ![n][msg.about] = 0]
                 ELSE failed
    /\ deadHi' = IF applyDead
                 THEN [deadHi EXCEPT ![n][msg.about] = Max2(deadHi[n][msg.about], msg.inc)]
                 ELSE deadHi
    /\ badAlive' = (badAlive \/ (applyAlive /\ msg.inc <= cur.inc))
    /\ badInc' = (badInc \/ (applies /\ msg.inc < cur.inc)))

DeliverPeer(n, msg) ==
    /\ msg \in net
    /\ msg.about /= n
    /\ net' = net \ {msg}
    /\ PeerUpdate(n, msg)
    /\ UNCHANGED <<selfInc, localSuspect, localDead, badSuspect, badSelfInc,
                   badRefute, staleBump>>

\* Relay over-approximation (Mode = "relay" only); see the header.
RelayDeliver(n) ==
    /\ Mode = "relay"
    /\ \E about \in Nodes \ {n}, kind \in {"alive", "suspect", "dead"}, inc \in Incs:
         /\ inc <= selfInc[about]
         /\ PeerUpdate(n, [about |-> about, kind |-> kind, inc |-> inc])
    /\ UNCHANGED <<net, selfInc, localSuspect, localDead, badSuspect, badSelfInc,
                   badRefute, staleBump>>

Next ==
    \/ \E n, m \in Nodes: Nack(n, m)
    \/ \E n, m \in Nodes: Ack(n, m)
    \/ \E n, m \in Nodes: SuspectTimeout(n, m)
    \/ \E n, m \in Nodes: GossipSuspect(n, m)
    \/ \E n, m \in Nodes: GossipDead(n, m)
    \/ \E n \in Nodes, msg \in net: DeliverSelfAlive(n, msg)
    \/ \E n \in Nodes, msg \in net: DeliverSelfStale(n, msg)
    \/ \E n \in Nodes, msg \in net: DeliverSelfRumour(n, msg)
    \/ \E n \in Nodes, msg \in net: DeliverPeer(n, msg)
    \/ \E n \in Nodes: RelayDeliver(n)

Spec == Init /\ [][Next]_vars

\* Updates about self only refute: the self entry is Alive at selfInc.
NoSelfDeath ==
    \A n \in Nodes: view[n][n].state = "alive" /\ view[n][n].inc = selfInc[n]

\* An Alive is applied only at a strictly higher incarnation.
AliveStrictlyFresher == ~badAlive

\* Dead is terminal except for a strictly higher Alive.
DeadSameIncSticks ==
    \A n, m \in Nodes: view[n][m].state = "alive" => view[n][m].inc > deadHi[n][m]

\* No applied update lowers an observer's incarnation for a peer.
IncarnationMonotone == ~badInc

\* A refutation never lowers or repeats the self incarnation.
SelfIncMonotone == ~badSelfInc

\* A refutation is strictly above the rumour it answers.
RefuteDominates == ~badRefute

\* Local Alive -> Suspect only after Required failed probes.
SuspectThreshold == ~badSuspect

\* A suspect timer exists only while the view is Suspect, so a timeout can
\* never declare a peer Dead after a fresher update superseded the suspicion.
NoStaleTimeoutDeath ==
    \A n, m \in Nodes: timer[n][m] => view[n][m].state = "suspect"

\* A stale rumour about self neither bumps selfInc nor emits a refutation.
NoStaleRefutation == ~staleBump

=============================================================================
