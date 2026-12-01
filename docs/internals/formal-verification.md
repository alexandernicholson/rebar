# Formal Verification (TLA+)

## Overview

Rebar's riskiest concurrent algorithms have hand-written TLA+ models under `specs/`. They are checked exhaustively, within small fixed bounds, by [Everystate](https://www.npmjs.com/package/everystate), a native TLC-compatible model checker pinned to version `0.4.5`. Each model describes the Rust code as of the source revision named in its header. The checker verifies the model, not the Rust code: nothing replays traces from the running system yet (see [Conformance roadmap](#conformance-roadmap)).

The v1 suites are:

| Suite | Models |
|---|---|
| [`specs/supervisor/`](../../specs/supervisor/) | Supervisor restart engine (`crates/rebar-core/src/supervisor/`) |
| [`specs/registry/`](../../specs/registry/) | OR-Set name registry (`crates/rebar-cluster/src/registry/orset.rs`) |
| [`specs/swim/`](../../specs/swim/) | SWIM membership and failure-detection safety (`crates/rebar-cluster/src/swim/`) |
| [`specs/process/`](../../specs/process/) | Process-table lifecycle and monitors (`crates/rebar-core/src/process/table.rs`) |
| [`specs/smoke/`](../../specs/smoke/) | Harness self-test: drives every result path on every run |

This page covers gate policy (what the gate enforces, how to run it, and how to read its output), the current calibration numbers, and a summary of the production bugs the models found and the known limitations they document. It deliberately has no per-property table, because one would drift out of date. Per-property facts live with each suite (see [Where property documentation lives](#where-property-documentation-lives)). [`specs/README.md`](../../specs/README.md) covers suite layout, the `meta.json` schema, and how to add a suite.

## Where property documentation lives

Each fact has exactly one home:

| Fact | Canonical home |
|---|---|
| Property names, kinds (`invariant`/`liveness`), the cfg that checks each one, and the Rust symbol it maps to | `specs/<suite>/meta.json` `properties` |
| Which names each config must check or must violate, and why a failure is expected (`origin`) | `specs/<suite>/meta.json` `pass` / `failures` |
| Modeled Rust symbols, source SHA, abstraction function, bounds, assumptions, expected-violation findings and fix notes | Header comment of `specs/<suite>/<Suite>.tla` |
| Gate policy, environment, exit codes, budgets, current calibration numbers, and a summary of findings and known limitations | This page (finding details stay in the suite headers and `meta.json`) |

The harness (`crates/rebar/tests/tla_models.rs`) checks that metadata and models agree, so `meta.json` cannot quietly drift from the cfg files:

- Every `*.cfg` in a suite directory appears exactly once, in either `pass` or `failures`.
- Each `pass` entry lists exactly the `INVARIANT`/`PROPERTY` names its cfg checks. Names are parsed from the cfg file using Everystate's cfg grammar, so an omitted or extra name fails.
- Each expected failure names an invariant or property that its cfg actually checks.
- Every expected name has exactly one `properties` entry with a non-empty Rust mapping and the matching kind, and every `properties` entry is expected somewhere.
- The root module `<Suite>.tla` exists and its `MODULE` header matches the file name. Every `rust_sources` path exists.

These checks run under plain `cargo test` too, with no checker installed. The free-text header content (SHA, symbols, assumptions) is checked in review, not by the harness. When the modeled Rust code changes, update the header and the `meta.json` `rust` mappings in the same change, then rerun the gate.

## Installing the pinned checker

```sh
npm i -g everystate@0.4.5
# or
cargo install everystate --version 0.4.5 --locked
# or the linux-x64 release tarball, sha256
# fc54eee99c9e7e66ef9fb8b7c21a431eb237bb7e458f94f6a6b3d91f8350e631
```

`everystate --version` must print exactly `everystate 0.4.5`. Every dedicated run checks this, and a mismatch always fails. Everystate is pre-1.0, so only its command line is used. There is no library dependency.

To upgrade: change `EXPECTED_VERSION` in `crates/rebar/tests/tla_models.rs` and the pin on this page, run the full gate, and recalibrate any `distinct_cap` that moved.

## Running

```sh
# Dedicated gate: required mode, escape hatches cleared
scripts/verify-tla.sh

# Same test through the cargo alias (.cargo/config.toml)
cargo tla

# Only some suites, e.g. while other suites are still being written
REBAR_TLA_SUITES=smoke scripts/verify-tla.sh

# Run the checker directly (fast, no cargo build)
everystate -workers auto -json -config specs/supervisor/Supervisor.one_for_one.cfg \
    specs/supervisor/Supervisor.tla
```

The gate is the ignored integration test `tla_models`. `scripts/verify-tla.sh` and `cargo tla` both run `cargo test -p rebar --test tla_models -- --ignored --nocapture`. The script also exports `REBAR_TLA_REQUIRED=1` and unsets `REBAR_TLA_ALLOW_MISSING` and `REBAR_TLA_ALLOW_PARTIAL`.

Plain `cargo test` (including `cargo test --workspace`) never runs the checker. It does run the non-ignored metadata and policy tests in the same file: cfg/metadata consistency, discovery, result mapping, checker resolution, and timeouts.

No command that runs zero model checks reports success. The one exception is the explicit emergency skip below, which prints a notice saying nothing was checked.

## Environment

| Variable | Effect |
|---|---|
| `EVERYSTATE_BIN` | Path to the checker. If it is set and cannot run, the run fails, even with `REBAR_TLA_ALLOW_MISSING=1`. Unset: `everystate` from `PATH`. |
| `EVERYSTATE_WORKERS` | Value for `-workers` (`auto` by default, or a positive integer). Worker count does not change `distinct` counts or verdicts. |
| `REBAR_TLA_SUITES` | Comma-separated list of suites to run. Unknown, duplicate, unregistered, or zero names fail. Suites not listed are reported as `skip` lines. |
| `REBAR_TLA_ALLOW_PARTIAL` | `1` skips suite directories that have no `meta.json`, logging each one, instead of failing. Only for a parallel authoring wave. Ignored in required mode. |
| `REBAR_TLA_REQUIRED` | `1` (set by the script) forces required mode: both `ALLOW_*` escape hatches are ignored. |
| `REBAR_TLA_ALLOW_MISSING` | `1` turns a checker missing from `PATH` into an explicit skip with a notice. Emergency or offline use only. Ignored in required mode. |
| `REBAR_TLA_TIMING` | `strict` turns wall-time budgets into failures. Unset or `soft` only reports them. |
| `REBAR_TLA_TIMEOUT_MS` | Per-config process timeout, in milliseconds. Overrides `meta.json`. |

Flags accept only `1`, or `0`/unset. Any other value (for example `true`) is an error, not a silent "off".

## Fail-closed policy

The dedicated run fails when:

- The checker is missing, cannot run, or reports any version other than `everystate 0.4.5`.
- `specs/` is missing, no suite is selected, or the selection names an unknown, duplicate, or unregistered suite.
- A directory under `specs/` holds `.tla` or `.cfg` files but no `meta.json`. It is not skipped unless `REBAR_TLA_ALLOW_PARTIAL=1` is set, or the directory falls outside an explicit `REBAR_TLA_SUITES` list. Both cases are logged.
- Any metadata check in [Where property documentation lives](#where-property-documentation-lives) fails. These checks run before the checker is resolved.
- A pass config is vacuous (`distinct = 0`) or incomplete (`queue ≠ 0`). Everystate 0.4.5 reports `ok` with zero states when a cfg declares neither `SPECIFICATION` nor `INIT` and `NEXT`. The cfg parser rejects such a cfg, and the result check rejects the zero-state result as well.
- A config exceeds its timeout, a checker result is not the declared one, or any config exceeds the suite `distinct_cap`.

## Timeouts

Each config runs as a child process with a hard timeout. The timeout is `REBAR_TLA_TIMEOUT_MS` if set, else the suite's `meta.json` `timeout_ms`, else `max(5 × wall_budget_ms, 30 000)` ms. On overrun the process is killed and the config fails, so an unbounded model cannot hang `cargo test`. Configs run one after another: each checker already uses every core (`-workers auto`), and sequential runs keep the output deterministic.

## Exit codes and result mapping

The harness parses the **last non-empty stdout line** as the JSON verdict. Earlier lines, such as `Print` output, are ignored. Specs should not print anyway.

| Exit | Everystate meaning | Pass config | Expected-failure entry |
|---:|---|---|---|
| 0 | ok (`status: "ok"`) | required (plus `distinct ≥ 1`, `queue = 0`) | failure |
| 10 | assumption / postcondition | failure | failure |
| 11 | deadlock | failure (every cfg sets `CHECK_DEADLOCK FALSE`) | failure |
| 12 | invariant (`status: "invariant"`, or `"invariant-init"` when an initial state violates it) | failure | required for `kind: "invariant"`, exact `name` |
| 13 | liveness (`status: "liveness"`) | failure | required for `kind: "liveness"`, exact `name` |
| 75 | incomplete successor | failure | failure |
| 76 | evaluation error | failure | failure |
| 150 / 151 | parse / config setup error (`status: "setup-error"`) | failure | required for `kind: "setup-error"`, code in `codes` |
| 255, other, signal | internal or unknown | failure | failure |

Inconsistent results are rejected: for example, exit 0 with a non-`ok` status, exit 12 without `status: "invariant"` or a `name`, exit 13 with `status: "action-property"`, or missing or unparsable JSON. A failure report includes the suite, cfg, expected and actual result, a bounded prefix of the JSON line (traces can be long), and stderr.

Two checker behaviors shape how specs are written. A `[]P` formula declared under `PROPERTY` is reported as `status: "invariant"` (exit 12), so state invariants belong under `INVARIANT` and `PROPERTY` holds liveness. A bare `INVARIANT` keyword with no name is accepted silently, so the smoke suite's setup-error config uses a `SPECIFICATION` with no identifier instead.

## Mutations, probes, and self-tests

Each suite's `failures` list declares configs that must fail with an exact verdict. Every entry carries an `origin`:

- `mutation`: a seeded bug, switched on by a string-valued `Mutation` constant. It shows that the property is load-bearing.
- `model-probe`: a faithful model environment that reaches a real code finding, recorded in the header. The finding is either fixed with a Rust regression test or kept as a documented expected violation.
- `assumption`: shows that a documented caller precondition is load-bearing (for example, the registry LWW timestamp-tie probe).
- `harness`: exercises the harness's own exit-code mapping.

History detectors (`bad*` flags and the like) are updated from the transition that actually happened, never from the value of `Mutation`. The pass model runs the same detectors, and they must stay false there. Monotonicity is checked with transition-witness flags, not by comparing a history variable to itself. A model that exposes a real Rust bug is never weakened to pass: the code is fixed and gets a regression test, or the violation stays declared as an expected failure.

The smoke suite runs on every dedicated run and covers all four accepted paths: pass (exit 0), invariant (exit 12), liveness (exit 13), and setup error (exit 150/151). A mapping regression therefore shows up immediately.

## Findings and known limitations

### Production bugs found and fixed

| Area | Finding | Fix and regression coverage |
|---|---|---|
| Supervisor | A child whose task had finished but whose `ChildExited` was still queued kept its PID slot, so a OneForAll/RestForOne group restart computed from `pid.is_some()` started that finished sibling again. A Temporary child that had exited normally could run twice. | `ChildState::is_running` requires the PID to be held and the done signal not yet fired, so a finished sibling's own queued exit decides its restart. `Supervisor.finished_sibling.cfg` is a pass config; `engine.rs` has the regression test. |
| SWIM | Fresher gossip moved a locally suspected peer to a newer incarnation or Alive, but the suspect timer stayed armed. On expiry the detector declared the peer Dead at its current incarnation, which the runtime turned into a spurious `NodeDown`. | Superseding gossip clears the failed-probe count and suspect timer, and a timeout only marks a member Dead while it is still Suspect. `NoStaleTimeoutDeath` covers it; `swim_stale_timer.rs` has the regression tests. |
| Process table | `monitor()` did not check whether the watcher was alive. A monitor created for an already-dead or concurrently exiting watcher stayed in `monitor_index` and `monitors_by_target` until the target exited, and no DOWN could ever reach the dead watcher. | `monitor()` returns an inert ref for a dead watcher, re-checks the watcher after inserting, and shares `unlink_monitor` with the existing target re-check. `Process.external_watcher.cfg` checks `MonitorsCleanedOnExit`; `table.rs` has the regression test. |

### Known limitations and expected violations

These are documented rather than silently ignored. Where a model can exhibit the behavior, the expected verdict is declared in `meta.json`, so the gate fails if the probe stops reproducing it.

- **Registry tombstone-cap resurrection:** evicting the oldest tombstone at the cap lets a delayed Add re-add a tag that was already removed. `NoResurrectionEver` fails in `Registry.cap.cfg` (exit 12). v1 does not change the CRDT; the cap is treated as an operational bound.
- **Registry `(timestamp, node_id)` tie:** the API accepts any `u64` timestamp. `lookup` and the conflict comparison do not break a full tie, so the winner depends on vector insertion order, and a recorded conflict winner can differ from the later `lookup` winner. Strictly increasing per-node timestamps are a caller precondition. `Registry.tie.cfg` and `Registry.tie_conflict.cfg` are the expected-violation probes, and `registry_lww.rs` characterizes the behavior.
- **Process-table empty row:** `cleanup_process`'s watcher loop and `demonitor` do not remove empty `monitors_by_target` rows. If the watcher and target both die during one `monitor()` call, an empty row for the dead target can remain. This is a small retained-map-row leak that the current model cannot see; fixing it requires restructuring cleanup after releasing the row lock, so it is deliberately left for a separate change.
- **SWIM gossip-learned death:** a node learned Dead only through gossip never gets an entry in `dead_timers`, so it is never removed and never produces `newly_dead` or a `NodeDown`. This predates the stale-timer fix and is outside the modeled local-timer path.

## Caps and budgets

- `distinct_cap` (per suite, in `meta.json`) is a hard limit, applied to every config in the suite. Distinct-state counts are deterministic across worker counts, so the cap is a stable gate against state-space growth.
- `wall_budget_ms` (per suite) is reported on every config line and becomes a failure only with `REBAR_TLA_TIMING=strict`, to avoid flaky timing failures.
- Caps may be lowered freely once measured. Raising one needs a stated reason in the same change.
- The whole gate stays within about 6 s warm, excluding compilation. The current unfiltered run takes 4.4 s of checker time (see [Measured suite costs](#measured-suite-costs)).

### Measured suite costs

Current calibration with `everystate 0.4.5` and Rust 1.100.1. The full unfiltered gate runs 50 configs in 4,417 ms of checker time on a warm build; `cargo tla` measured 4,265 ms on the same tree. The largest single config is `Swim.alive.cfg`: 161,568 distinct states in 975 ms. These figures are calibration evidence, not time gates: only `distinct_cap` is hard, and wall budgets fail only under `REBAR_TLA_TIMING=strict`.

| Suite | Configs | Pass | Expected failures | Properties | Largest distinct | Suite checker time |
|---|---:|---:|---:|---:|---|---:|
| `supervisor` | 12 | 4 | 8 | 9 | 4,289 (`Supervisor.finished_sibling.cfg`) | 328 ms |
| `registry` | 14 | 3 | 11 | 10 | 30,023 (`Registry.capbound.cfg`) | 695 ms |
| `swim` | 11 | 3 | 8 | 9 | 161,568 (`Swim.alive.cfg`) | 2,165 ms |
| `process` | 9 | 2 | 7 | 6 | 42,711 (`Process.cfg`) | 1,205 ms |
| `smoke` | 4 | 1 | 3 | 2 | 3 (`Smoke.mutant.cfg`) | 24 ms |
| **Total** | **50** | **13** | **37** | **36** | **161,568** | **4,417 ms** |

The 37 expected failures are 32 seeded mutations, 2 caller-precondition probes (`Registry.tie.cfg`, `Registry.tie_conflict.cfg`), 1 model probe (`Registry.cap.cfg`), and 2 harness self-tests (`Smoke.livefail.cfg`, `Smoke.broken.cfg`).

## Output

One line per config, then a summary. Excerpt from `REBAR_TLA_SUITES=smoke scripts/verify-tla.sh`:

```
tla: skip process (not selected by REBAR_TLA_SUITES)
tla: skip registry (not selected by REBAR_TLA_SUITES)
tla: skip supervisor (not selected by REBAR_TLA_SUITES)
tla: skip swim (not selected by REBAR_TLA_SUITES)
tla: checker="everystate 0.4.5" bin=everystate workers=auto suites=smoke
tla suite=smoke cfg=Smoke.cfg kind=pass exit=0 status=ok generated=3 distinct=2 queue=0 depth=2 wall_ms=7 budget_ms=250 cap=5000
tla suite=smoke cfg=Smoke.mutant.cfg kind=invariant origin=mutation exit=12 status=invariant name=InRange generated=3 distinct=3 queue=0 depth=3 wall_ms=7 budget_ms=250 cap=5000
tla suite=smoke cfg=Smoke.livefail.cfg kind=liveness origin=harness exit=13 status=liveness name=NeverOne generated=3 distinct=2 queue=0 depth=2 wall_ms=7 budget_ms=250 cap=5000
tla suite=smoke cfg=Smoke.broken.cfg kind=setup-error origin=harness exit=151 status=setup-error wall_ms=3 budget_ms=250 cap=5000
tla: suites=1 pass=1 invariant=1 liveness=1 setup-error=1 skipped=4 failed=0 total_wall_ms=24
```

The unfiltered gate ends with `tla: suites=5 pass=13 invariant=32 liveness=4 setup-error=1 skipped=0 failed=0`.

`skip` lines list suite directories that were not checked, with the reason. A failing config adds `FAILED: <detail>` to its line, and the test then panics with every failure listed.

## Conformance roadmap

Checking recorded runs against the models (`everystate conform`) is deferred to v2, for three reasons:

1. Rebar has no action/state trace log. Conformance needs JSON Lines records of `{"action": …, "state": …}`, and supervisor restart groups/epochs, registry tombstones, and process-table internals are not publicly observable today.
2. `conform` is a separate 0.x interface: it must be the first argument, its trace values are JSON rather than TLA strings, omitted variables are unconstrained, and it adds exit codes 20/21/22.
3. The per-property mutations already exercise the harness. Aligning traces with models is a larger maintenance commitment, best taken on after the specs stabilize.

The v2 plan is to start with the registry's public API (`register`, `unregister`, `merge_delta`, `lookup`, `take_conflicts`, tombstone counts) from a test in `crates/rebar-cluster/tests/`, write JSONL, run `everystate conform -json -trace trace.jsonl specs/registry/Registry.tla`, and map exit codes 0/20/21/22. Supervisor observable outcomes would follow.

## Scope and limits

- The models are bounded (two or three processes, nodes, or tags) and abstract. Each header lists its bounds and abstraction function.
- Out of scope for v1: Rust code generation, TLAPS proofs, CI wiring, trace conformance, GenStatem, node drain, the application manager, registry tombstone expiry beyond the cap probe, supervisor stop-timeout overlap, and SWIM liveness.
- Behaviors the models document but v1 deliberately does not change are listed under [Known limitations and expected violations](#known-limitations-and-expected-violations).
- No CI job runs the gate yet. Release and integration checklists should run `scripts/verify-tla.sh`.
