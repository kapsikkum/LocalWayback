#!/usr/bin/env bash
# Release gate: formatting, lints, tests, dependency policy and a live
# fixture-data audit. Run through the pinned toolchain:
#
#   nix develop -c ./scripts/check.sh
#
set -euo pipefail

cd "$(dirname "$0")/.."

cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo deny check

# The live audit needs a running instance. Skip it when BASE is not reachable
# rather than failing in a checkout with no demo server.
BASE="${BASE:-http://127.0.0.1:8450}"
if curl -fsS -m 5 "$BASE/healthz" >/dev/null 2>&1; then
  BASE="$BASE" ./scripts/audit_bogus.sh
else
  echo "audit_bogus.sh skipped: no instance at $BASE"
fi
