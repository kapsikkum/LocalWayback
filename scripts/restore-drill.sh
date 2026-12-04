#!/usr/bin/env bash
# Verify that a database snapshot plus an archive tier is a viable restore.
#
#   ./scripts/restore-drill.sh --snapshot <backup.db> --tier <archive-root>
#
# This does not start a service. It opens a copy of the snapshot, runs SQLite's
# integrity check, and confirms that every "present" replica still resolves to
# a file under the tier root. A clean run prints a summary and exits 0; any
# missing file or integrity error exits non-zero.
set -euo pipefail

SNAPSHOT=""
TIER=""

while [ $# -gt 0 ]; do
  case "$1" in
    --snapshot) SNAPSHOT="$2"; shift 2 ;;
    --tier) TIER="$2"; shift 2 ;;
    -h|--help)
      sed -n '2,10p' "$0"
      exit 0
      ;;
    *)
      echo "unknown argument: $1" >&2
      exit 2
      ;;
  esac
done

if [ -z "$SNAPSHOT" ] || [ -z "$TIER" ]; then
  echo "usage: $0 --snapshot <backup.db> --tier <archive-root>" >&2
  exit 2
fi
if [ ! -f "$SNAPSHOT" ]; then
  echo "missing snapshot: $SNAPSHOT" >&2
  exit 2
fi
if [ ! -d "$TIER" ]; then
  echo "missing tier root: $TIER" >&2
  exit 2
fi

if ! command -v sqlite3 >/dev/null 2>&1; then
  echo "sqlite3 not on PATH; run this inside 'nix develop'" >&2
  exit 2
fi

tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
db="$tmp/localwayback.db"
cp "$SNAPSHOT" "$db"

sqlite3 "$db" "PRAGMA integrity_check;" | grep -qx ok

items="$(sqlite3 "$db" "SELECT COUNT(*) FROM items WHERE deleted_at IS NULL;")"
blobs="$(sqlite3 "$db" "SELECT COUNT(*) FROM blobs;")"
replicas="$(sqlite3 "$db" "SELECT COUNT(*) FROM blob_replicas WHERE state = 'present';")"

missing=0
while IFS=$'\t' read -r hash key; do
  # Prefer the recorded backend key; fall back to the content-addressed layout.
  if [ -n "$key" ] && [ -f "$TIER/$key" ]; then
    continue
  fi
  shard="${hash:0:2}/${hash:2:2}"
  if [ -f "$TIER/blobs/$shard/$hash" ]; then
    continue
  fi
  echo "MISSING $hash ($key)" >&2
  missing=$((missing + 1))
done < <(sqlite3 -separator $'\t' "$db" \
  "SELECT blob_hash, backend_key FROM blob_replicas WHERE state = 'present';")

echo "snapshot ok: items=$items blobs=$blobs replicas=$replicas missing=$missing"
[ "$missing" -eq 0 ]
