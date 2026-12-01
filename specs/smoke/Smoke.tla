---------------------------- MODULE Smoke ----------------------------
\* Harness self-test model. This suite is not a model of production Rust
\* code: it exists so the dedicated runner exercises every result path
\* (pass, invariant violation, liveness violation, setup error) on every
\* run. The canonical property/Rust mapping lives in `meta.json`; this
\* header only records the model, bounds, and assumptions.
\*
\* Model:
\*   x starts at 0 and may move to 1; at 1 the only step stutters.
\*   Mutation = "allow_two" lets x step from 1 to 2 (expected violation).
\*   No fairness is asserted, so a behavior may stutter at 0 forever:
\*   NeverOne (<>(x = 2)) is false by construction (liveness probe).
\*
\* Bounds: x in 0..2; every config uses CHECK_DEADLOCK FALSE.
\* Assumptions: none; the spec is deliberately trivial.
\* Baseline: rebar@891ac55, everystate 0.4.5.
\* No `Print`: the runner parses the last non-empty stdout line as JSON.

EXTENDS Naturals

CONSTANT Mutation

VARIABLE x

vars == <<x>>

Range == 0..1

Init == x = 0

Next ==
    \/ x = 0 /\ x' = 1
    \/ x = 1 /\ x' = (IF Mutation = "allow_two" THEN 2 ELSE 1)

InRange == x \in Range

NeverOne == <>(x = 2)

Spec == Init /\ [][Next]_vars

======================================================================
