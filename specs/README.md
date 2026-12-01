# TLA+ specifications

Each directory under `specs/` is one suite: a TLA+ model of a part of Rebar plus its configs. The fail-closed gate (`scripts/verify-tla.sh`, `cargo tla`) checks the suites with the pinned `everystate 0.4.5`. Policy, environment variables, and exit-code mapping are in [`docs/internals/formal-verification.md`](../docs/internals/formal-verification.md). This file covers suite layout, the `meta.json` schema, and how to add a suite. `smoke/` is the reference example.

## Layout and naming

```
specs/<suite>/
├── <Suite>.tla              # exactly one root module; <Suite> = suite name, first letter capitalized
├── <Suite>.cfg              # pass and failure configs, all declared in meta.json
├── <Suite>.<variant>.cfg
└── meta.json                # the suite registration (no shared manifest)
```

- `<Suite>.tla` must start with `---- MODULE <Suite> ----`. Everystate requires the module name to match the file name. `EXTENDS` resolves only against the suite directory and the bundled standard modules. There is no `-lib`.
- Every `*.cfg` in the directory must appear exactly once in `meta.json` (in `pass` or `failures`). Undeclared or missing cfg files fail.
- A directory with `.tla` or `.cfg` files but no `meta.json` fails the gate. Use `REBAR_TLA_SUITES=<names>` (or, during a parallel authoring wave only, `REBAR_TLA_ALLOW_PARTIAL=1`) while a suite is still being written.
- `specs/` is not part of the Cargo workspace.

## Writing configs and models

- Every checked cfg declares `SPECIFICATION <Spec>`, or both `INIT` and `NEXT`. Without one, everystate 0.4.5 reports `ok` with zero states, and the harness rejects it.
- Every cfg sets `CHECK_DEADLOCK FALSE`.
- State invariants go under `INVARIANT`/`INVARIANTS`. Liveness goes under `PROPERTY`/`PROPERTIES`. A `[]P` formula under `PROPERTY` is reported as an invariant violation (exit 12), so keep it under `INVARIANT`.
- Mutation switches are string constants: `CONSTANT Mutation = "none"`, compared against `"none"`. A bare `none` is a model value.
- Do not use `Print`/`PrintT`: the harness reads the last non-empty stdout line as JSON.
- Parser gotchas found while calibrating: write `x' = (x \/ P)`, not `x' = x \/ P` (which parses as `(x' = x) \/ P`). Parenthesize a `LET … IN ( /\ … )` body. Write curried functions as `[n \in S |-> [m \in T |-> …]]`. Define `Max2`/`Min2` locally, since `Max`/`Min` are not in the bundled `Naturals`. Guard `CHOOSE` against empty sets. Write set filters as `{e : x \in {x \in S : P}}`.
- Record history detectors from the transition that actually happened, never from the value of `Mutation` (see the policy doc).

## Root module header

The header comment of `<Suite>.tla` is the canonical home for:

- the modeled Rust files and symbols, and the source SHA the model describes;
- the abstraction function (Rust state → model variables) and the bounds;
- assumptions and caller preconditions;
- any expected-violation finding, with its fix decision.

`docs/internals/formal-verification.md` does not repeat any of this.

## `meta.json` schema

```json
{
  "name": "smoke",
  "distinct_cap": 5000,
  "wall_budget_ms": 250,
  "timeout_ms": 30000,
  "rust_sources": ["crates/rebar/tests/tla_models.rs"],
  "properties": [
    { "name": "InRange", "kind": "invariant", "cfg": "Smoke.cfg", "rust": "what it maps to (file:lines)" },
    { "name": "NeverOne", "kind": "liveness", "cfg": "Smoke.livefail.cfg", "rust": "…" }
  ],
  "pass": [
    { "cfg": "Smoke.cfg", "invariants": ["InRange"], "properties": [] }
  ],
  "failures": [
    { "cfg": "Smoke.mutant.cfg", "kind": "invariant", "name": "InRange", "origin": "mutation" },
    { "cfg": "Smoke.livefail.cfg", "kind": "liveness", "name": "NeverOne", "origin": "harness" },
    { "cfg": "Smoke.broken.cfg", "kind": "setup-error", "codes": [150, 151], "origin": "harness" }
  ]
}
```

| Field | Rule |
|---|---|
| `name` | Must equal the directory name. |
| `distinct_cap` | Required positive integer. A hard limit on `distinct` states, applied to every config in the suite. |
| `wall_budget_ms` | Required positive integer. A per-config wall budget, reported, and enforced only with `REBAR_TLA_TIMING=strict`. |
| `timeout_ms` | Optional positive integer. Per-config process timeout. Default `max(5 × wall_budget_ms, 30 000)`. `REBAR_TLA_TIMEOUT_MS` overrides it. |
| `rust_sources` | Required non-empty list of repository-relative files that the model describes. Each must exist. |
| `properties` | The canonical property → Rust table. One entry per expected name: `name`, `kind` (`invariant` or `liveness`), `cfg` (a declared cfg that checks it), and `rust` (non-empty mapping). Every entry must be expected by some `pass` or `failures` entry, and every expected name needs exactly one entry. |
| `pass` | At least one entry. `cfg` must exit 0 with `status: "ok"`, `distinct ≥ 1`, and `queue = 0`. `invariants` and `properties` must equal exactly the names the cfg checks under `INVARIANT(S)` and `PROPERTY(PROPERTIES)`. A missing list counts as empty. |
| `failures` | Expected failures. `kind: "invariant"` requires exit 12 and the exact `name`, which the cfg must check under `INVARIANT`. `kind: "liveness"` requires exit 13 and the exact `name`, checked under `PROPERTY`. `kind: "setup-error"` requires exit 150 or 151 listed in `codes` (a subset of `[150, 151]`, with no `name`); setup-error cfgs are not parsed for names. |
| `origin` | Required on failures: `mutation` (seeded bug), `model-probe` (faithful environment exposing a finding), `assumption` (shows a caller precondition is load-bearing), or `harness` (exit-code mapping self-test). |

Any other keys are ignored. Use them sparingly, for notes such as a finding reference.

## Adding a suite

1. Create `specs/<suite>/<Suite>.tla` with the header described above, plus its pass and failure configs.
2. Write `meta.json` following the schema. Make each `failures` entry name the exact invariant or property its cfg must violate.
3. Calibrate: run every cfg directly, `everystate -workers auto -json -config specs/<suite>/<cfg> specs/<suite>/<Suite>.tla`, and set `distinct_cap` a little above the largest measured `distinct`. Raising a cap later needs a stated reason.
4. Run `REBAR_TLA_SUITES=<suite> cargo test -p rebar --test tla_models` for the metadata checks (no checker needed), then `REBAR_TLA_SUITES=<suite> scripts/verify-tla.sh`.
5. Before merging, run the full `scripts/verify-tla.sh` with no suite filter.
