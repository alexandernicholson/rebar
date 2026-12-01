#!/usr/bin/env bash
set -euo pipefail

# Dedicated, fail-closed TLA+ verification gate.
#
# Runs the ignored `tla_models` integration test against the pinned checker
# (everystate 0.4.5) in required mode: a missing or mismatched checker, an
# unregistered suite directory, zero selected suites, a timeout, or any
# unexpected verdict fails the run. The escape hatches are cleared here.
#
# Usage:
#   ./scripts/verify-tla.sh [extra libtest args]
#
# Examples:
#   ./scripts/verify-tla.sh
#   REBAR_TLA_SUITES=smoke ./scripts/verify-tla.sh
#   EVERYSTATE_BIN=/opt/everystate/bin/everystate ./scripts/verify-tla.sh
#
# Prerequisites:
#   npm i -g everystate@0.4.5
#   (or: cargo install everystate --version 0.4.5 --locked)
#
# See docs/internals/formal-verification.md.

export REBAR_TLA_REQUIRED=1
unset REBAR_TLA_ALLOW_MISSING REBAR_TLA_ALLOW_PARTIAL || true

cd "$(dirname "${BASH_SOURCE[0]}")/.."

CARGO="${CARGO:-$HOME/.cargo/bin/cargo}"

exec "$CARGO" test -p rebar --test tla_models -- --ignored --nocapture "$@"
