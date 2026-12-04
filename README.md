# LocalWayback

Self-hosted archive and Wayback Machine in Rust, implementing the phases in
[`PLAN.md`](PLAN.md): content-addressed storage and tiering, resumable uploads,
item/collection/tag APIs, SQLite FTS5 search, the server-rendered reader UI,
Range downloads, preview derivatives, WARC indexing and sandboxed replay
(Memento TimeMap/TimeGate), Internet Archive ingestion, a polite durable
crawler, git mirroring with issues, pull requests, releases and wiki pages,
torrent metadata, an opt-in DHT observation crawler, BagIt/JSONL/OAI-PMH
exports, saved searches with RSS/Atom feeds, previews, backups, integrity
tooling, PAR2-style parity and a real admin console.

Torrent metadata, the DHT crawler and the live crawler are **off by default**.
Torrent support requires an explicit risk acknowledgement in the database;
DHT and crawl require a second opt-in. Nothing is fetched until then.

## Toolchain

Everything runs through the pinned Nix dev shell. Do **not** use a system
`cargo`; `nix develop` puts the project's cargo 1.99.0, rustc 1.99.1, gcc,
rustfmt, clippy and sqlite on `PATH`:

```sh
nix develop -c cargo --version
nix develop -c cargo build --workspace
```

The flake generates the store paths at evaluation time, so nothing here
hardcodes `/nix/store` paths. Prepend the shell once (`nix develop`) and run the
commands directly if you prefer.

## Quick start

```sh
# build
nix develop -c cargo build -p localwayback-cli

# run with built-in defaults (SQLite + one local tier under ./data)
nix develop -c cargo run -p localwayback-cli -- serve

# in another shell
curl -fsS http://127.0.0.1:8420/healthz
curl -fsS http://127.0.0.1:8420/readyz
curl -fsS http://127.0.0.1:8420/metrics | head   # needs admin when auth is on
```

`serve` binds `127.0.0.1:8420` by default. Override with `--bind` or `LW_BIND`.

### Configuration

```sh
cp config.example.toml config.toml       # config.toml is gitignored
nix develop -c cargo run -p localwayback-cli -- config check --config config.example.toml
nix develop -c cargo run -p localwayback-cli -- serve --config config.toml
```

Without a config file the built-in single-tier defaults are used. An explicitly
requested file that is missing is an error. Environment overrides: `LW_CONFIG`,
`LW_BIND`, `LW_DB_URL`, `LW_DATA`, `LW_LOG`. S3 credentials should be provided
as `AWS_ACCESS_KEY_ID` / `AWS_SECRET_ACCESS_KEY`.

### CLI

| Command | Purpose |
|---|---|
| `localwayback serve [--bind IP:PORT]` | HTTP server, job runner, startup tier probe |
| `localwayback migrate` | apply embedded migrations |
| `localwayback doctor [--fix]` | config/DB/tier report plus DB↔storage reconciliation, orphan adoption and quarantine |
| `localwayback import dir <path> [--collection SLUG] [--tags a:b,c:d]` | walk a tree (honours ignore files) and ingest every file |
| `localwayback reindex` | rebuild the FTS index from canonical tables |
| `localwayback upload sweep` | expire stale upload sessions and remove temp files |
| `localwayback tier migrate --from hot --to warm --older-than-days 30` | enqueue age-based migration |
| `localwayback blob verify [--tier T] [--hash H] [--limit N]` | recompute BLAKE3 and update replica state (`--limit 0` walks all) |
| `localwayback tier probe [--tier T]` | canary write/read/delete per tier |
| `localwayback config check` | parse and validate configuration |
| `localwayback setup torrents --accept-risk` | record the torrent consent acknowledgement |
| `localwayback setup dht --accept-risk` | record the separate DHT consent |
| `localwayback torrent add <file|magnet|ia-id>` | index torrent metadata (requires consent) |
| `localwayback torrent dht start|stop|status` | control the opt-in DHT observation crawler |
| `localwayback crawl add|run|status|pause|resume|export-warc` | manage the opt-in polite crawler |
| `localwayback git add|sync|list` | mirror a repository and archive its threads (`sync --releases --wiki --discussions` for the opt-in kinds) |
| `localwayback export bagit|jsonl` | write a BagIt tar or JSONL metadata export |
| `localwayback token create|list|revoke` | API tokens |
| `localwayback parity create|verify|repair|status` | parity sets for critical blobs |

## What Phase 1 provides

- **Schema** (`migrations/0001_init.sql`): blobs, tiers, replicas, items,
  origin checks, derivatives, collections, tags, jobs, audit, users, API tokens,
  sessions, notifications, secrets and `schema_meta`. Timestamps are integer
  epoch milliseconds; IDs are ULIDs as `TEXT`; no `AUTOINCREMENT`. SQLite runs
  with WAL, `foreign_keys=ON`, `busy_timeout=5000`, `synchronous=NORMAL`.
- **Storage**: content-addressed sharded keys `blobs/aa/bb/<blake3>`; one-pass
  BLAKE3 + SHA-256; temp file → fsync → atomic rename → directory fsync;
  streaming reads and ranges; symlink and traversal protection; S3 multipart
  backend; tier placement and failover.
- **Jobs**: durable SQLite queue with leases, heartbeat, reclaim, backoff with
  jitter, max attempts, cancellation, concurrency limits and throttled progress.
- **Operations**: `/healthz`, `/readyz`, `/metrics`, request limits, header
  timeout, graceful draining, `doctor`, `tier probe`, `blob verify`.
- **Ingest/uploads (Phase 2)**: chunked resumable upload API, small multipart
  uploads, magic-byte MIME + media-kind detection, filename sanitisation,
  content dedupe, transactional blob+item creation.
- **Items/collections/tags (Phase 2)**: cursor-paginated filtered item API,
  nested collections, namespaced tags, soft delete and pinning.
- **Search (Phase 2)**: SQLite FTS5 index, ranked query and facet counts,
  rebuildable via `localwayback reindex`.
- **Lifecycle/integrity (Phase 2)**: trash-backed watermark eviction and purge,
  age-based tier migration, scrub sampling with heal, `doctor --fix`
  reconciliation/adoption/quarantine.
- **Reader UI (Phase 3)**: Askama screens served from `crates/ui` on the same
  router as the API: archive home, item detail, collections, tags and FTS search
  all read the live repositories. Fixture-only screens remain isolated in
  `admin.rs`/`content.rs` for `/admin*`, `/git*`, `/torrents*`, `/web*`, `/ingest`
  and `/export`.
- **Range downloads (Phase 3)**: `GET|HEAD /api/v1/items/{id}/raw` and
  `/download` stream through the storage router with `Range`, `ETag`,
  `If-None-Match`, `Accept-Ranges`, `Content-Range` and a sanitised
  `Content-Disposition`. A mid-stream failure aborts the connection.
- **Upload page (Phase 3)**: `/upload` uses `/static/upload.js` for resumable
  chunked progress and a streaming multipart fallback for small files.
- **Previews (Phase 4)**: `crates/preview` is built at startup and stored in
  `AppState`. Ingest enqueues `preview_render`; `GET /api/v1/items/{id}/preview/{kind}`
  serves cached derivatives with ETag/304, returning `202 {"status":"pending"}`
  and enqueuing a render on a miss. Item pages show images, video posters,
  audio waveforms, PDF page 1, sanitised text, archive entry lists and EPUB
  chapter lists, all from the cache. `blob_gc` purges derivatives with the blob.

### Storage layout

```
<tier root>/blobs/aa/bb/<blake3>   # final content-addressed objects
<tier root>/tmp/<ulid>.part        # staging, same filesystem as target
<tier root>/trash/<date>/<key>      # evicted objects, purged after retention
```

Keys are tier-root-relative and include `blobs/`. Placement modes:
`hot_then_replicate` (default), `simultaneous_fanout` (optional quorum) and
`direct_to_tier`. Watermark eviction only removes unpinned blobs that still have
another `present` replica.

## Tests

```sh
nix develop -c cargo fmt --all -- --check
nix develop -c cargo clippy --all-targets -- -D warnings
nix develop -c cargo test --workspace
```

Coverage includes the backend conformance suite (LocalFs, in-memory fake, S3
when `S3_TEST_ENDPOINT` is set), a concurrent 64 MiB write to two tiers with
bounded-chunk assertions, mid-read failover, interrupted uploads, path traversal
and symlink escapes, job crash/lease recovery, replication ordering, watermark
eviction, the preview engine's 42 tests, and full-app Phase 4 preview flows
(4000×3000 PNG, sanitised text, zip entries, 202→job, GC purge).

S3 conformance (optional):

```sh
S3_TEST_ENDPOINT=http://127.0.0.1:9000 \
S3_TEST_BUCKET=localwayback-test \
S3_TEST_ACCESS_KEY=minioadmin S3_TEST_SECRET_KEY=minioadmin \
nix develop -c cargo test -p localwayback-testing s3_conformance_when_configured
```

## Repository layout

```
crates/core       errors, config, domain, DB, repositories, jobs, policy
crates/storage    StorageBackend, LocalFs, S3, factory, router, integrity, jobs
crates/app        shared AppState: pool, storage router, ingest, previews, jobs
crates/server     axum JSON API, health/readiness/metrics, graceful serving
crates/ui         Askama reader/admin/content templates and handlers
crates/preview    image/video/audio/PDF/text/archive/EPUB/WARC derivatives
crates/ingest     detection, uploads, folder import, ingest transactions
crates/cli        localwayback binary
crates/testing    conformance suite, in-memory fake, fault injection, harness
migrations/       sqlx migrations
docs/             DECISIONS.md (ADR-lite choices and stubs)
```

Dependency direction: `cli → server → ui → app → ingest → storage → core`;
`testing → server → ...`. UI handlers and API handlers share `localwayback-app`'s
`AppState`.

## HTTP API (Phase 3)

All JSON responses use `/api/v1`. Errors are `application/problem+json`.

| Method / path | Purpose |
|---|---|
| `POST /api/v1/uploads` | create resumable upload (`upload_id`, `chunk_size`, `expires_at`) |
| `PATCH /api/v1/uploads/{id}` | append a contiguous chunk (`Content-Range: bytes a-b/total`) |
| `POST /api/v1/uploads/{id}/complete` | hash/place/commit; returns item + blob |
| `DELETE /api/v1/uploads/{id}` | abort and remove temp data |
| `GET /api/v1/uploads/{id}` | session state (never exposes temp path) |
| `GET/POST /api/v1/items` | cursor list with filters / small multipart upload |
| `GET/PATCH/DELETE /api/v1/items/{id}` | detail / metadata patch / soft delete |
| `GET|HEAD /api/v1/items/{id}/raw` | stream payload inline (safe MIME) with `Range` |
| `GET|HEAD /api/v1/items/{id}/download` | stream payload as an attachment with `Range` |
| `POST /api/v1/items/{id}/pin`, `/unpin` | eviction protection |
| `GET/POST/DELETE /api/v1/items/{id}/tags...` | namespaced tags |
| `GET/POST/DELETE /api/v1/items/{id}/collections...` | collection membership |
| `GET/POST /api/v1/collections`, `GET/PATCH/DELETE /{id}` | nested collections |
| `GET /api/v1/tags` | tag usage counts and namespaces |
| `GET /api/v1/search?q=...` | ranked results + facets |
| `GET /api/v1/items/{id}/preview/{kind}` | cached derivative; `202 pending` on a miss |
| `GET/POST /api/v1/admin/notifications` | list alerts, mark `{ids:[...]}` or `{all:true}` read |
| `POST /api/v1/admin/notifications/test` | send a synthetic webhook event and report delivery status |
| `GET /api/v1/admin/at-risk` | paged format-risk report (`limit`, `offset`, `format`) |

### Metadata interop

`GET /oai` is an OAI-PMH 2.0 endpoint with `Identify`, `ListSets`,
`ListMetadataFormats`, `ListIdentifiers`, `ListRecords` and `GetRecord`.
`metadataPrefix=oai_dc` serves Dublin Core and `localwayback` serves compact
JSON in XML. List requests page at 100 records with a `resumptionToken` and
only expose public, non-embargoed, live items; private, unlisted and
taken-down rows are never listed. Open `/admin/at-risk` for the format-risk
register, and configure `[notifications]` in `config.toml` to opt into webhook
delivery. `from`/`until` take `YYYY-MM-DD` or a full RFC 3339 date-time. Set
`[oai] admin_email` for `Identify` (it is omitted when empty) and make sure
`server.base_url` (or `[oai] base_url`) is the public origin.

Chunked upload example:

```sh
curl -s -X POST localhost:8420/api/v1/uploads -H 'content-type: application/json' \
  -d '{"filename":"notes.txt","size_hint":5}'
# then PATCH with: Content-Range: bytes 0-4/5, body "hello"
# then POST /api/v1/uploads/<id>/complete
```

`auth.enabled` must stay `false` until the auth system lands; `true` fails
startup validation. With `false`, the server logs a warning and mutating routes
are unauthenticated (the middleware slot is in place).

## Security notes

- No `unwrap`/`expect` in library or request paths; typed errors throughout.
- Streaming everywhere: 64 KiB buffers for files and failover, 8 MiB multipart
  parts for S3. The in-memory backend is test-only.
- All keys are validated before filesystem/network use; symlink escapes and
  paths outside a tier root are rejected; reads use `O_NOFOLLOW`.
- Secrets are redacted from `Debug`/`Display`/serde and never persisted in
  `storage_tiers.config_json`; credentialed endpoints are rejected.
- Request body limits, request timeouts, HTTP/1 header-read timeout and graceful
  shutdown draining are enabled in `serve`.

See [`docs/DECISIONS.md`](docs/DECISIONS.md) for the choices made where the plan
allowed more than one option, and for the deliberate Phase 3 stubs.
