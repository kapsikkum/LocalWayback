#!/usr/bin/env bash
# Fail if the running instance serves invented fixture data.
#
# The mockups and the fixture modules exist to design screens, never to serve
# them. This script is the release gate: point it at a real instance and it
# exits non-zero if any known fixture marker appears in the HTML.
#
# Usage: BASE=http://127.0.0.1:8450 ./scripts/audit_bogus.sh
set -u

BASE="${BASE:-http://127.0.0.1:8450}"

# Markers are chosen to be unique to fixtures: invented repo owners, item
# identifiers, instance ids and the mockup's sample numbers.
# Only markers that cannot appear in a genuine archive. Real uploads may be
# called "zinepress-1.4.0.zip"; invented owners and ids cannot be real.
MARKERS=(
  "mrk-dev"
  "nickg/static-bloom"
  "gratefuldead1977"
  "e7712a0c"
  "1a4f0000"
  "01JD4ZQ8M2"
  "instance 01JD"
  "3 tiers healthy"
  "13 402"
  "1 204 items"
  "Ithaca Times"
  "Barton Hall"
  "Pixel Pete"
  "deadlists-2004"
  "stafford-zines"
  "nightowl-bbs-1997"
  "petals-of-insanity"
  "static-bloom-issues"
  "18,402"
  "96,288"
  "night-owl-ansi-pack"
  "Phase 5"
  "Not implemented"
  "not implemented"
  "*.iso,*.zip,*.txt"
)

ROUTES=(
  "/"
  "/search?q=test"
  "/collections"
  "/web"
  "/web/timemap/example.org"
  "/git"
  "/torrents"
  "/setup/torrents"
  "/export"
  "/ingest"
  "/upload"
  "/admin"
  "/jobs"
  "/collections/none"
  "/admin/audit"
  "/admin/integrity"
  "/admin/users"
  "/admin/backups"
  "/admin/config"
  "/admin/logs"
  "/admin/crawl"
  "/admin/torrents"
  "/admin/takedowns"
  "/admin/notifications"
  "/admin/at-risk"
  "/oai?verb=Identify"
  "/preferences"
)

fail=0
for route in "${ROUTES[@]}"; do
  body="$(curl -fsS -m 10 "$BASE$route" 2>/dev/null)" || continue
  for marker in "${MARKERS[@]}"; do
    if printf '%s' "$body" | grep -qF -- "$marker"; then
      printf 'FIXTURE  %-46s %s\n' "$route" "$marker"
      fail=1
    fi
  done
done

if [ "$fail" -eq 0 ]; then
  echo "OK: no fixture markers served"
fi
exit "$fail"
