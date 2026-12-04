# Decisions

ADR-lite log for Phase 0 + Phase 1. Each entry records a choice the plan left
open or where the simpler option was taken (§0, §21.10).

## D001 — Timestamps are integer epoch milliseconds

All `created_at`/`updated_at`/`run_after`/`verified_at` columns are `INTEGER`
Unix epoch milliseconds (UTC). This keeps sorting and range queries identical on
SQLite and Postgres (`BIGINT`) without driver-specific timestamp types. ULIDs
remain the identifier format (`TEXT`, sortable). No `AUTOINCREMENT` is used.

## D002 — Backend keys include the `blobs/` prefix

The brief for Phase 1 specifies `blobs/<aa>/<bb>/<hash>`; PLAN §6.1 writes the
key as `<shard>/<hash>` inside a tier root that already contains `blobs/`.
Following the brief, `backend_key` is the tier-root-relative path **including**
the `blobs/` prefix. `key::blob_key()` is the single place that builds it.

## D003 — Hashed staging object + atomic move

A one-pass hash is only available after the bytes have been read, but the
content-addressed key depends on the hash. The router therefore writes every
target to `_staging/<ulid>.part`, verifies that all targets produced identical
digests, then finalises with `StorageBackend::move_object`. LocalFS uses
`rename(2)` (with an `EXDEV` copy fallback); S3 uses a server-side copy followed
by delete. This preserves streaming (no whole-blob buffers) and keeps final keys
content-addressed.

## D004 — Trash retention is deferred

Phase 1 eviction deletes the replica object immediately and records the action
in `audit_log` (plus the replica row moves to `missing`). The
`<root>/trash/<date>/` soft-delete area and GC job from §6.4/§6.1 are a
`TODO(phase-2)`; `storage.trash_retention_days` is accepted but not yet acted on.

## D005 — Postgres is not enabled

Only SQLite is wired up. A non-`sqlite:` URL fails validation with an explicit
message. The schema deliberately avoids SQLite-only syntax (no `AUTOINCREMENT`,
no `WITHOUT ROWID`, plain `TEXT`/`INTEGER`), so a Postgres feature can be added
later without rewriting migrations.

## D006 — `blob_heal` is implemented, not a stub

Read failover marks a replica `corrupt` and enqueues `blob_heal`. Rather than
let those jobs pile up, Phase 1 ships a small heal handler that re-replicates
the blob from any healthy replica and verifies the result. It reuses the same
copy → verify → commit machinery as `tier_replicate`.

## D007 — Read failover uses a bounded pump task

`StorageRouter::get` returns an `AsyncRead` backed by a bounded (4 × 64 KiB)
channel fed by a pump task. The pump attempts replicas in tier-priority order,
re-opens the next replica at the exact byte offset already delivered, and marks
failures. If every replica fails it sends an error, so a client sees a broken
transfer rather than a silently truncated body. This also gives the router
natural backpressure.

## D008 — Strict ranges

Byte ranges are half-open (`start..end`). A range whose end exceeds the object
size, or whose start is at/past EOF, is an error rather than being clamped. This
keeps "never return truncated data as success" honest for direct backend use.

## D009 — Tier health after three failures

The router keeps in-process health per tier: three consecutive read/probe
failures mark a tier unhealthy and reads skip it. `readyz` re-probes stale
entries (10 s TTL, 5 s probe timeout) and requires the DB plus at least one
healthy writable tier. A broken tier never prevents boot.

## D010 — Config defaults and strict parsing

`Config` rejects unknown keys, validates bind addresses, tier names, watermarks
and placement references at startup. If no config file is found at an explicit
path, at `$LW_CONFIG`, or at `/etc/localwayback/config.toml`, the built-in
single-tier defaults (`./data/hot`, SQLite under `./data`) are used so
`cargo run -p localwayback-cli -- serve` works out of the box. An explicitly
requested file that is missing is an error.

## D011 — Credentials never touch the database

`TierConfig::public_config_json()` omits `access_key`/`secret_key` and only
records `has_credentials`. `SecretString` redacts itself in `Debug`, `Display`
and serde output. Endpoints embedding userinfo are rejected at validation.

## D012 — Logging level source

Tracing is initialised before config loading from `LW_LOG`, then `RUST_LOG`,
then `info`. `logging.level` is parsed and documented but not applied at runtime
yet (`TODO(phase-2)`): applying it needs a reload handle.

## D013 — Job lease column naming

The PLAN calls the lease `locked_at` + heartbeat. Phase 1 uses
`locked_by`/`locked_at` plus `in_flight_until` (the lease deadline) so the
reclaim query is a single indexed comparison. Expired jobs are requeued, or
dead-lettered when attempts are exhausted.

## D014 — Router media kind

`StorageRouter::put` inserts `blobs.media_kind = 'other'` because MIME/format
sniffing belongs to ingest (Phase 2). Items carry richer kinds.

## D015 — No backend probe at construction

`StorageRouter::new` builds backends but does not perform I/O. The CLI probes
tiers at startup (logs warnings, does not fail), `readyz` probes on demand, and
`localwayback tier probe` is explicit. This keeps tests fast and honours "no
backend may be required for the system to boot".

## Deliberate stubs for later phases

- `items`/`collections`/`tags` repositories exist, but no ingest, upload API,
  FTS or item CRUD routes (Phase 2/3).
- Trash/GC, scrub sampling, `doctor --fix` reconciliation, FICLONE hints and
  parity shards are `TODO(phase-2)`.
- The HTTP surface is only `/healthz`, `/readyz`, `/metrics` (Phase 1).
- `logging.format = "json"` is accepted but formatter selection is `TODO`.
- Postgres driver, SFTP/WebDAV backends, auth middleware: later phases.

## D016 — Reads verify completeness, not digests

The read path checks replica health, validates ranges against the recorded size,
and treats any mid-stream error or short stream as a failure (failover or abort).
It does **not** re-hash every byte on ordinary reads; that would double CPU on
every download. Integrity is established by `blob verify`, the scrubber
(Phase 2) and the digest check that happens during every `put`/`replicate`.
A backend that returns the right number of wrong bytes is only caught by an
explicit verify pass.

## D017 — Anonymous S3 fallback

If neither tier config nor `AWS_ACCESS_KEY_ID`/`AWS_SECRET_ACCESS_KEY` provides
credentials, `S3Backend` builds in anonymous mode (`skip_signature`). This
supports public read-only mirrors. A writable tier without credentials will
fail at write time with an S3 error; future phases should add an explicit
`anonymous = true` flag so this is a deliberate configuration rather than a
fallback.
