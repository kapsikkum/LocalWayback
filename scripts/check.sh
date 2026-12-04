#!/usr/bin/env bash
# Release gate: formatting, lints, tests, dependency policy and a live
# fixture-data audit. Run from the repository root.
#
#   ./scripts/check.sh
#
# Everything runs inside `nix develop` so the pinned toolchain is used.
set -euo pipefail

cd "$(dirname "$0")/.."

nix develop -c bash -c '
set -euo pipefail
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo deny check
'

# The live audit needs a running instance. Skip it when BASE is not reachable
# rather than failing in a checkout with no demo server.
BASE="${BASE:-http://127.0.0.1:8450}"
if curl -fsS -m 5 "$BASE/healthz" >/dev/null 2>&1; then
  BASE="$BASE" ./scripts/audit_bogus.sh
else
  echo "audit_bogus.sh skipped: no instance at $BASE"
fi
