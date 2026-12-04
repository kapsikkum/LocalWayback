# Changelog

All notable changes to LocalWayback are recorded here. Phases follow `PLAN.md`
§16; the tree stays buildable at every entry.

## 0.1.0 — 2026-12-04 (Phase 0 + Phase 1)

### Added — workspace and tooling
- Cargo workspace (edition 2024) with `localwayback-core`,
  `localwayback-storage`, `localwayback-server`, `localwayback-cli`
  (binary `localwayback`) and `localwayback-testing`.
- Nix dev shell (`flake.nix`) is the authoritative toolchain: cargo 1.99.0,
  rustc 1.99.1, gcc, sqlite, rustfmt, clippy.
- CI workflow: fmt check, clippy `-D warnings`, workspace tests, release build.
- `config.example.toml`, `docs/DECISIONS.md`, this changelog and `README.md`.

### Added — core
- Typed `CoreError`/`Result`; no `unwrap`/`expect` in library paths.
- Strict configuration parsing/validation with redacted `SecretString`, tier
  and placement validation, `LW_*` environment overrides, and startup-safe
  defaults when no config file is present.
- Domain enums for origin, verification, media kind, replica state, job status,
  tier role, visibility, placement mode and user role.
- SQLite connection with WAL, `foreign_keys=ON`, `busy_timeout=5000`,
  `synchronous=NORMAL`, plus embedded migrations and `schema_meta` instance id.
- Repositories for blobs, tiers, replicas, items, origin checks, derivatives,
  collections, tags, jobs, audit log and users. Indexes for replica-by-blob,
  jobs by status/run-after, and items by collection.
- Durable job queue: `BEGIN IMMEDIATE` claim, leases with `in_flight_until`,
  heartbeat, expired-lease reclaim, dead-letter after `max_attempts`,
  exponential backoff with jitter, cooperative cancellation tokens,
  per-kind/global concurrency limits, throttled progress, `JobHandler`
  registry and worker loop.

### Added — storage
- `StorageBackend` trait with streaming `BlobReader`, range reads, head, delete,
  streaming list, canary probe, usage reporting and object move.
- `LocalFsBackend`: BLAKE3 + SHA-256 in one pass, temp file + `sync_all` +
  atomic rename + directory fsync, `EXDEV` copy fallback, explicit file/dir
  modes, path traversal rejection, symlink-escape rejection, `O_NOFOLLOW` reads,
  bounded-blocking list/usage scans.
- `S3Backend` via `object_store`: multipart streaming (8 MiB parts), range
  reads, retries/timeouts, endpoint, path-style and HTTP options, server-side
  copy for finalisation. Feature `s3` enabled by default.
- `BackendFactory` plus `StorageRouter` placement modes
  `hot_then_replicate`, `simultaneous_fanout` (with optional quorum) and
  `direct_to_tier`; bounded tee for concurrent writes; digest cross-checking.
- Read routing by tier priority then `verified_at`, bounded failover pump that
  resumes at the delivered offset, marks corrupt replicas, enqueues
  `blob_heal`, and never reports truncation as success.
- Watermark eviction that only selects unpinned blobs with another `present`
  replica; audited `replica.evict`.
- `tier_replicate` handler with copy → verify → commit → delete-source
  ordering, plus a working `blob_heal` handler.

### Added — server and CLI
- axum app with `/healthz`, `/readyz` and basic Prometheus `/metrics`.
- Request body limit, request timeout, HTTP/1 header-read timeout, graceful
  connection draining, and structured tracing.
- `localwayback` commands: `serve`, `migrate`, `doctor`, `blob verify`,
  `tier probe`, `config check`; startup tier probe and job workers wired into
  `serve`.

### Tests
- Backend conformance suite (put/get/head/delete/list/range/large stream/
  interrupted upload/move/traversal) for LocalFs and the in-memory fake; S3 runs
  when `S3_TEST_ENDPOINT` is set.
- 64 MiB stream written to two tiers concurrently with bounded chunk checks and
  digest verification.
- Mid-read failure after N bytes fails over to a second replica and enqueues a
  heal job.
- Simulated worker crash (lease expiry → reclaim → second attempt succeeds).
- Watermark eviction respects pinning and other-replica rules.
- Path traversal and symlink escape rejection at the filesystem backend.
