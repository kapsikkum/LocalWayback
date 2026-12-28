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

## D004 — Trash retention was deferred in Phase 1 (superseded by D021)

Phase 1 eviction deletes the replica object immediately and records the action
in `audit_log` (plus the replica row moves to `missing`). The
`<root>/trash/<date>/` soft-delete area and GC job from §6.4/§6.1 are a
`TODO(phase-2)`; `storage.trash_retention_days` is accepted but not yet acted on.

## D005 — PostgreSQL is the default; SQLite is the local mode

Both engines run through SQLx's `Any` driver. PostgreSQL is the default
`database.url`; `serve --sqlite` keeps the zero-setup single-node path. The two
schemas live in `migrations/postgres` and `migrations/sqlite`. PostgreSQL uses
`BIGINT` instead of SQLite's integer affinity, `tsvector`/GIN instead of FTS5,
and `FOR UPDATE SKIP LOCKED` instead of `BEGIN IMMEDIATE` for job claims.
SQLite remains single-node by design.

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


## Phase 2 decisions

## D018 — Uploads stage on disk and complete atomically

`PATCH /api/v1/uploads/{id}` appends only contiguous chunks, writes with
`seek` + `write_all` + `sync_data`, and compare-and-sets `received_bytes`. The
upload temp path is derived from the server-generated ULID, never from the
filename. Completion streams the temp file through `StorageRouter::place`,
then writes blob, replicas, item and the `uploads.state='complete'` transition
in one SQL transaction. A crash before that commit leaves the session `open`;
a crash after it is idempotent because the item id is stored on the upload row.
This is how two concurrent `complete` calls still produce one item.

## D019 — Direct multipart uploads use a bounded temp file

`POST /api/v1/items` streams the `file` field to `<data>/tmp/direct/<ulid>.part`
with an explicit `max_direct_bytes` cap, then calls the same ingest pipeline.
The field must be last so text fields are available before the file is consumed.
This avoids holding an 8 MiB multipart field in memory and avoids borrowing the
multipart stream across an await.

## D020 — FTS5 is a standalone mirror with trigger base sync

`items_fts` is a standalone FTS5 table with `item_id UNINDEXED`; triggers sync
title/description/filename and remove rows on soft-delete. Tag and collection
columns are refreshed by `search::refresh_item` (an `UPDATE items` fires the
trigger) after links change. `reindex` rebuilds the whole table from canonical
tables. Search uses offset pagination (ranking is not a stable cursor); plain
item listings use `<created_at>:<id>` cursors. User query text is reduced to
quoted alphanumeric prefix terms, so FTS operators cannot be injected.

## D021 — Trash is a key move plus a DB row

Eviction moves `blobs/...` to `trash/<UTC date>/<key>` using the existing
`move_object` operation, inserts a `trash` row with `expires_at`, marks the
replica `missing`, and audits. `blob_gc` (and `localwayback doctor`) purge
expired rows with backend deletes. No live data is touched by purge.

## D022 — Quarantine is for mismatched orphan bytes

`doctor --fix` adopts orphan files whose content hash matches their
content-addressed path. Files whose bytes hash to a different value are moved to
`quarantine/<date>/<tier>/<name>`, recorded in `quarantine`, and audited. Scrub
failures stay `corrupt` so `blob_heal` can repair them from another replica;
they are not quarantined before a heal is attempted.

## D023 — Auth is disabled-only in Phase 2

`[auth] enabled = true` fails configuration validation. With `false`, the
server logs a startup warning and the API middleware inserts an anonymous
`AuthPrincipal`. Handlers already receive the middleware slot, so Phase 3 only
replaces the middleware, not the routes.

## D024 — Doctor adoption creates a manual item

Adopted orphans get a blob, a `present` replica, and (if no item references the
blob) one item with `origin = manual`, `source_type = manual`, the storage key
in `source_path`, and a `doctor.adopt` audit entry. The file stays at its
content-addressed key.

## D025 — Scrub sampling is deterministic

`scrub_blobs` samples by `hash[0..2] % 100 < sample_pct` rather than random
selection, so reruns and tests are reproducible. `sample_pct = 100` walks every
present replica up to `limit`. Failures mark the replica corrupt and enqueue
`blob_heal`.

## D026 — Collections delete only when empty

Deleting a collection fails with 409 if it has children or item links. This
avoids silent orphaning and matches the audit-friendly "no destructive cascade"
rule. Item soft-delete keeps tag/collection links (and therefore FTS facet
counts) until a later retention job.

## D027 — Folder import honours ignore files

`import dir` uses the `ignore` crate (`.gitignore`, `.ignore`, `.git/info/exclude`),
skips symlinks and non-regular files, and streams paths through a bounded
channel while ingesting. Per-file failures increment an error count instead of
aborting the run.

## D028 — tier_migrate enqueues, it does not copy inline

`tier_migrate` selects old `present` replicas from the source tier and enqueues
one `tier_replicate` job per blob with `delete_source`. The actual copy keeps the
Phase 1 guarantee: copy → verify → commit → delete source. This keeps the
migration job short and crash-safe.

## D029 — Shared `AppState` lives in `localwayback-app`

The server mounts the UI router, so the UI cannot depend on the server for state
without a cycle. `localwayback-app` owns `AppState` (pool, storage router,
ingest service, validated config, optional job queue, metrics and start time);
`server` and `ui` both depend on it and the CLI/tests construct it directly.

## D030 — Reader screens render owned view models

Templates receive `view::*` structs, never raw rows or fixture types. Formatting
(bytes, counts, dates), origin CSS/labels, verification classes and search
highlighting happen in `crates/ui/src/view.rs`. Askama auto-escaping stays on:
highlighted text is a list of `{text, mark}` segments, not prebuilt HTML, so no
database value ever reaches a `|safe` filter.

## D031 — Fixtures stay isolated until their backends exist

Only `/admin*`, `/git*`, `/torrents*`, `/web*`, `/ingest` and `/export` still use
`fixtures/`. They are mounted from `admin.rs`/`content.rs` and never share a
template with a live reader page, so mock rows cannot leak into real results.

## D032 — Raw downloads are single-range and fail closed

`/api/v1/items/{id}/raw` and `/download` accept one `bytes=` range; multi-range
requests return 416 instead of being silently combined. `ETag` is the quoted
BLAKE3 digest and drives `If-None-Match`/`If-Range`. The body is a
`ReaderStream` over `StorageRouter::get`; a storage error ends the body with an
error so hyper aborts the connection. `raw` is inline only for non-dangerous
MIME; HTML/SVG/JS are forced to `attachment`, and every response sets
`nosniff`. Filenames are reduced to ASCII and percent-encoded for RFC 5987, so
header injection is impossible.

## D033 — Upload page: JS primary, multipart fallback secondary

`/upload` posts chunks from `/static/upload.js` (external, CSP-safe, no inline
handlers) and resumes from `sessionStorage` after a reload. With JavaScript
disabled the same form posts multipart to `/upload`, which streams the file field
to a temp file under `<data>/tmp/fallback` and calls the normal ingest pipeline.
The fallback is capped by `uploads.max_direct_bytes`; larger files must use the
resumable API.

## Phase 4 needs

- Job-control HTTP endpoints for `scrub_blobs`, `blob_gc`, `tier_migrate` and
  `upload_sweep`; the handlers and `AppState.jobs` already exist.
- Replace `/admin*` fixtures with `audit`, `jobs`, replica and trash queries.
- Replace `/git*` and `/torrents*` fixtures when the git/torrent mirrors land.
- `/web*` replay and the `timemap` view need the capture tables from Phase 5.
- Previews: `crates/preview` writes `item_derivatives`; the item template has a
  documented `preview:` hook and does not assume any preview exists.

## D034 — Preview state lives in `AppState`

`localwayback-preview` is built once at startup and stored as
`Option<Arc<PreviewService>>` on the shared `AppState`. `None` means
`preview.enabled = false`; the API then returns 404 instead of pretending a
render is pending. The service is passed to the job registry, the item pages and
the preview endpoint from the same Arc.

## D035 — Ingest enqueues, the reader never renders

`IngestService` enqueues `preview_render` after the SQL transaction commits,
using the storage router's existing `JobEnqueuer`. The payload is advisory
(`item_id`, `blob_hash`, `kind`); the handler re-reads the item and blob so a
stale hash cannot select the wrong object. The reader only calls `cached()`: on
a miss it returns `202 {"status":"pending"}` and enqueues, so item pages never
block on image decoding, `ffmpeg` or poppler.

## D036 — Derivatives are purged by a storage hook

Storage still does not depend on the preview crate. `BlobGcHandler` accepts an
optional `DerivativePurger`; the CLI installs an adapter over `PreviewService`.
A blob row is only purged after `delete_if_unreferenced` succeeds, so live
replicas or item references keep the derivatives. A single derivative larger
than `cache_bytes` remains until the next GC, as the preview engine specifies.

## D037 — `url_key` is scheme-independent

- Capture/replay tables for `/web*`; the templates and fixture routes are ready.
- Git and torrent mirrors for `/git*` and `/torrents*`.
- Admin job controls and real audit/replica/trash panels; the preview job is
  already visible in the job list.
- OCR (`tesseract` is configured and reserved) and AVIF decoding are future
  previewer work.

## D037 — Admin logs are a process-global ring buffer

The `tracing` layer needs a buffer before `AppState` exists, so the admin crate
owns a `OnceLock<Arc<LogBuffer>>` initialised by the CLI subscriber. `AdminState`
uses that buffer by default and accepts an injected buffer for tests. The buffer
is bounded at 10,000 lines, loses data on restart and is never a durable audit
log.

## D038 — Secrets are redacted before serialisation

The config screen serialises `Config` to JSON and then replaces any key whose
name contains password/secret/token/credential/authorization/cookie/session, and
strips URL userinfo and secret query parameters. `SecretString` already refuses
to serialise; the second pass covers future plain string fields and database
URLs. There is no editing or live apply: every key is labelled restart-required.

## D039 — Backups are files plus checksums, restore stays manual

`VACUUM INTO` writes a normal SQLite file under `<data>/backups`; the row stores
size, SHA-256 and a state. Verify always re-hashes, so a tampered file becomes
`mismatch` rather than staying "verified". The UI never restores: the runbook
stops the service, copies the snapshot and runs the existing `doctor`/`reindex`
commands. A `restore` command is future work.

## D040 — Takedowns tombstone serving, never metadata

Applying a takedown sets `items.deleted_at` and `items.takedown_notice` in one
transaction and leaves replicas, tags, collections and provenance untouched.
`get_visible` hides the item from listings and public API/download routes, while
the item page uses `items::get` to render the tombstone notice. Rejections only
update the request row with a reason. Both paths append audit rows.
The Wayback key is a SURT-ish reversed-host string plus path and sorted query
(`com,example)/a?b=1`). The scheme is deliberately omitted so `http://` and
`https://` share one key; `original_url` keeps the verbatim form. Lookup tries
the exact key, the `www.` toggle and the trailing-slash toggle. This makes the
nearest-capture scan a single `(url_key, timestamp_14)` range walk.

## D038 — WARC offsets for `.warc.gz` are decompressed offsets

The import path streams gzip members sequentially and records each record's
offset and content length in the decompressed byte stream. True gzip-member
seeking is not attempted in this phase; a plain `.warc` offset is the file
offset. `warc_blob_hash` plus the offset identifies the source record, and WARC
writing/replay remain future work.

## D041 — Crawler WARC segments are per batch, indexed by decompressed offset

A `crawl_run` job executes one batch (50 URLs / 60 s) and writes one
`<run>-<n>.warc.gz` segment. Segmenting per batch is what makes cancel, pause
and crash recovery take effect within one batch: the segment is fsynced,
renamed and ingested only after the batch's fetches finish. A killed process
leaves `tmp/crawl/<run>-<n>.warc.gz.part`, which is discarded, and the frontier
rows are reset to `queued` on startup. Record offsets in `web_captures` are
decompressed offsets (D038), so replay can stream-decompress a segment and
slice one record.

## D042 — `match = "regex"` is a bounded glob

The crawler scope's `regex` mode uses the same wildcard matcher as `include`
and `exclude` (`*`, `?`, `[a-z]`, with leading `^`/trailing `$` stripped), not
a backtracking regex engine. This removes a ReDoS surface from an
operator-supplied field and is sufficient for URL patterns such as
`https://example.org/.*`.

## D043 — `allow_private_targets` is an allowlist switch, not a bypass

`crawl.allow_private_targets = true` is rejected unless
`crawl.private_allowlist` names at least one host, and the SSRF guard permits a
private address only for a host on that list. Every other host still goes
through resolve → reject-non-public → pin-IP, including after redirects.

## D044 — `crawl_url_state.last_record_id` is a deliberate schema extension

PLAN §5.3's `crawl_url_state` has no column for the previous WARC record id, but
a conditional `304` must emit a `revisit` record with `WARC-Refers-To`. The
migration adds `last_record_id TEXT`; it is populated from the response record
id and used only for revisits.

## D039 — A checksum mismatch keeps the item but marks it

An IA file whose bytes fail a published md5/sha1/crc32 check is still ingested
(content-addressed bytes are never discarded silently), but the item is marked
`origin_verified = mismatch`, the file is moved to `<data>/tmp/ia/quarantine`,
a `quarantine` row and an `ia_checksum_mismatch` notification are written, and
`origin_checks` records expected vs actual. The rest of the item's files
continue; a re-run skips the ledger row rather than redownloading it.
## D037 — Torrent support is disabled unless acknowledged in the database

`[torrents] enabled` is only intent. Effective torrent support also requires
`torrents.acknowledged_at` in `schema_meta`, written from `/setup/torrents` (or
`localwayback setup torrents --accept-risk`) after the operator sees the legal
warning. A copied config therefore cannot silently enable swarm indexing. DHT
crawling has a second, independent acknowledgement (`dht.acknowledged_at`) and
`torrents.dht_enabled`; it cannot be enabled without the torrent
acknowledgement. Both acknowledgements write `audit_log` rows. When disabled,
the torrent routes return the honest disabled page, `/ingest` hides the torrent
panel, `/admin/torrents` shows the disabled/setup explanation, and torrent/DHT
jobs fail permanently with a configuration message instead of touching the
`torrents` or `dht_*` tables.

## D041 — Replay is a sandboxed frame plus a rewritten inner document

`GET /web/{ts}/{url}` returns our chrome (banner, provenance, capture switcher)
and a sandboxed iframe pointing at `/web/{ts}if_/{url}`. By default the iframe
uses `sandbox="allow-forms allow-same-origin allow-popups"` (never
`allow-top-navigation`) and the inner document carries
`Content-Security-Policy: sandbox … default-src 'none'` so archived CSS works
but archived JavaScript never runs with the admin UI's origin. A request with
`Sec-Fetch-Dest: iframe` on the chrome route serves the inner document directly
so links inside the frame never nest a second banner. `/web/{ts}id_/{url}`
serves captured bytes unrewritten for debugging, still with a sandbox CSP and
sanitised headers.

The rewriter now rewrites URLs only when they match our own produced prefix
(`/web/{14 digits}[mode_]/`), so archived root-relative `/web/...` paths are
rewritten rather than mistaken for replay links. It also handles lazy
attributes (`data-lazy-src`, `data-original`, `data-bg`, `data-lazy-srcset`),
`<object data>`, `og:image`/`twitter:image` meta content, CSS `image-set()`
and redirect `Location` headers (resolved against the original URL and emitted
in the same replay mode, so captured 3xx chains stay in replay). HTML and CSS
are decoded to UTF-8 using BOM / `Content-Type` charset / `<meta charset>` or
`http-equiv`, then served with `charset=utf-8`. HTML rewriting is buffered
below `wayback.max_rewrite_bytes` so a `<base href>` can be applied, and
streamed above it through the same incremental tokenizer. Non-HTML/CSS
payloads are never rewritten. Missing payloads follow `[wayback] missing_asset`:
`offline` (default) returns an honest 404, `passthrough` proxies the live URL
with `X-Archive-Passthrough: 1`, and `fallback_ia` fetches from web.archive.org,
stores and caches the bytes, then serves them. Passthrough and IA fetches
re-run `ensure_public_url` on every redirect hop.

**Opt-in replay origin for archived JavaScript.** `[wayback] replay_bind` and
`replay_base_url` (default empty: unchanged same-origin behaviour) start a
second listener that mounts only `content::replay_router`: no auth middleware,
the request `Cookie` header is stripped, `Set-Cookie` is never emitted, and
`ReplayOrigin` is attached to each request. Validation requires both keys and
requires the replay host to be a different site from `server.base_url`'s host:
equal hosts, dot-suffix parents/siblings, and hosts sharing the same
registrable site (conservatively the last two labels for non-IP,
non-localhost hosts) are rejected; IP addresses and `localhost` are distinct
from each other, and an unparseable `server.base_url` is an error. A
non-loopback `replay_bind` is rejected when `auth.enabled = false`. The route
split is strict: `ui_replay_routes` (`/web/...` and timegate) is mounted on the
UI router, while `replay_origin_routes` (`/r/...`, `/__lw/replay.js`, and the
scripted `/web/...` handler) is mounted only on the replay listener; the token
route and shim return 404 without the `ReplayOrigin` request marker. The chrome
banner stays on the UI origin, loads the iframe from the absolute replay origin
with `sandbox="allow-scripts allow-same-origin allow-forms"` only when the
request Host header (or HTTP/2 URI authority when Host is absent) equals the
normalized `server.base_url` host and differs from the replay host (otherwise
it falls back to the unscripted same-origin iframe); reverse proxies must
preserve the original Host header. The UI CSP merges `frame-src <replay
origin>` into the base directives for scripted frames only. Rewritten documents
on the replay origin get the script-allowing CSP with `sandbox allow-scripts
allow-same-origin allow-forms`, `base-uri 'self'`, `worker-src 'none'` and
`frame-ancestors <UI origin> 'self'` (so nested archived iframes work). The
chrome page mints a 12-hour HMAC-SHA256 token (key persisted in `schema_meta`,
initialized at startup so a DB error fails startup rather than falling back to
a per-node random key) bound to the capture timestamp and the top-level
archived origin (`scheme://host[:port]`); replay URLs become
`{replay_base_url}/r/{token}/{ts}[mode_]/{url}` and the rewriter mints a
separate token for each rewritten URL's own archived origin, so cross-host
nested resources verify against their own host while using the requested token
timestamp (nested captures resolved at a different nearest timestamp remain
valid). Expired, forged or wrong-host tokens return 403, while auth-disabled
deployments use `/web/` paths with no token. The replay listener
serves the embedded `static/replay.js` shim at `/__lw/replay.js`, injected
first in `<head>` (or after doctype/`<html>` with a synthesized `<head>` when
the document has no head, including the streaming path) with
`window.__LW={ts,prefix,origin}`; the shim patches `fetch`, XHR,
`setAttribute`, img/script/link src/href, `window.open`, History API, in-memory
`document.cookie` and storage, shadows IndexedDB/CacheStorage/ServiceWorker,
and blocks WebSocket/EventSource/sendBeacon. Unmatched root-relative paths on
the replay origin redirect (307) to the replay URL for the same timestamp and
archived origin derived from the `Referer`. Residual risk: a minted token is a
bearer credential for archived reads at that origin and timestamp (the replay
origin is not a confidentiality boundary within the archive), and archived
scripts can still navigate their own frame to the live web; CSP does not
restrict navigation, so enable scripted replay only where that exposure is
acceptable.

## D042 — Item visibility is one predicate, enforced where the rows are read

`core::access::Access` is the read capability every item read takes. It has two
values: `PUBLIC` (anonymous, viewer, uploader) and `PRIVILEGED` (admin and
curator; everyone when `auth.enabled = false`). `Access::item_clause` is the
only SQL spelling of the rule and `Access::can_read` / `can_list` its in-memory
twin; a test runs both over every combination of visibility, embargo and
deletion.

- Soft-deleted rows are invisible to everyone through the predicate. A takedown
  tombstone page is the one exception and still passes the visibility check
  first.
- `public` is readable and listed. `unlisted` means *not listed but readable if
  you know the ID*: it is excluded from listings, search, facets, tag and
  collection counts and the home page, but `/items/{id}`, `/api/v1/items/{id}`,
  `/raw` and `/download` serve it. `private` is never served to a public caller.
- An item with `embargo_until` in the future is hidden from public callers
  whatever its visibility. A privileged caller is not subject to the embargo.
- Hidden means **404 with the same body as a missing item**, never 403, on the
  item page, the JSON API, raw/download (GET, HEAD, ranges), previews, tags and
  collections of an item. Tag pages with no listable item are 404 too, and
  tag/collection counts only count what the caller may list.
- Items have no owner column, so "owner" cannot widen access. Curators are
  privileged because they edit visibility; the audit asked for admin only, this
  is the one place the implementation is wider.
- Exports use the public rule for every caller (they outlive the request).
  Background jobs use `PRIVILEGED`.
- Unknown `visibility` strings are treated as private.

Per-collection `visibility` (PLAN §14) is stored but still not enforced.

## D043 — A takedown covers every live item that shares the blob

Dedupe lets several `items` rows point at one blob. `takedowns::apply` now
tombstones the target and every *live* item with the same `primary_blob_hash`
in one transaction, stores the notice on each, and writes the `takedown.apply`
audit row (naming all item IDs) inside that transaction. Blobs are never
deleted. Derivatives are keyed by blob but are only reachable through a live
item, so once every sibling is tombstoned none is served. The preview lists the
affected item IDs and counts derivatives across all of them. Content that is
ingested again later creates a new live item; there is no blob blocklist yet.

## D044 — Audit rows name the real actor

`AdminState` carries an `actor` string. The server middleware attaches an
`Actor` extension (the username for a signed-in session or token) and admin
handlers, JSON and HTML, call `state.with_actor(&actor)` before running a
command. `takedowns.decided_by` and the audit actor use it. With
`auth.enabled = false` the actor is the explicit constant `SINGLE_OPERATOR`
(`"admin"`); the CLI and background jobs also use it. A request that bypassed
the middleware (only possible in tests) falls back to the same constant.

## D045 — Uploads have owners; editing existing items needs a curator

`uploads.user_id` is set on create. Append, complete, abort and status return
404 (not 403) to anyone but the owner or an admin, so session IDs cannot be
probed; sessions without an owner (operator or pre-existing) are admin-only.
`uploads.max_open_per_user` (default 32) caps unfinished sessions and
`uploads.user_quota_bytes` (default 1 TiB) caps declared-plus-completed bytes,
checked at create and at complete. Admins and the auth-disabled operator are
exempt. Items have no owner either, so the role split is: `uploader` may create
items, collections and uploads but may not PATCH, DELETE, pin, tag or re-collect
an existing item, nor PATCH/DELETE a collection; `curator` and `admin` may.
Adding `items.created_by` would let an uploader edit their own items; that is a
schema change left for later.

## D046 — Git upstreams are allow-listed

`git.allowed_protocols` (default `https,http,ssh,git`) and `git.allow_local`
(default false) form a `GitPolicy`. It is checked when a repository is added,
again before every sync (so a row created under a looser policy cannot sync),
and exported to every git child process as `GIT_ALLOW_PROTOCOL`. Local paths,
`file://`, `<helper>::` transports such as `ext::`, options and unlisted
schemes are refused. Tests that mirror a fixture repository enable
`allow_local` explicitly.

## D047 — The IA client follows redirects itself

`IaClient` disables reqwest's redirect handling. Every request, including
metadata and CDX, goes through `send_get`, which follows at most five redirects
by hand. Each hop must be http(s), resolve only to public addresses, and the
connection is pinned to exactly those addresses with `resolve_to_addrs`, so the
checked answer is the one used (no rebinding window). A client is built per hop;
IA traffic is rate-limited to about one request a second so the cost is
irrelevant. `is_public_ip` also rejects NAT64 `64:ff9b::/96` and
`64:ff9b:1::/48`, 6to4 `2002::/16`, Teredo/`2001::/23`, `2001:db8::/32`,
`3fff::/20`, IPv4-compatible `::a.b.c.d`, IPv4-translated, site-local, `100::/64`,
0.0.0.0/8, 240.0.0.0/4 and 192.88.99.0/24, and judges IPv4-mapped addresses by
the embedded IPv4 address. `allow_private_targets` (tests) still skips address
checks but keeps the scheme check and redirect cap. The web replay passthrough
in `replay.rs` has its own redirect loop and was not changed.

## D048 — `X-LW-Captured-At` only states a known capture time

The header is sent when the served blob is the stored payload of
`web_captures` rows that all share one `captured_at`, formatted as RFC 3339 UTC.
Plain uploads, IA items, WARC containers and blobs with conflicting capture times
get no header; the time is never invented.

## D049 — OAI-PMH is a public, read-only metadata surface

`/oai` implements the six OAI-PMH verbs over the same item rows as the reader:
`oai_dc` plus a compact `localwayback` prefix. It applies `Access::PUBLIC`, so
private, unembargoed, unlisted and taken-down items never appear, and a
`GetRecord` for one returns `idDoesNotExist` rather than leaking existence.
Resumption tokens are HMAC-free opaque offsets over `(created_at, id)` and are
rejected if a request repeats any query argument besides `verb` and the token.

## D050 — Notifications are stored first, webhook delivery is detached

Every notification is a row in `notifications`; the admin page and API read
that row, so delivery failure never loses the event. When
`[notifications] enabled = true`, a detached task posts a small JSON envelope
to the configured webhook with bounded retries, a per-attempt timeout, no
redirects, and a public-address check that pins the resolved IP. The webhook URL
is redacted in `Debug` and the config view, and the test endpoint reports only
status/attempts, never the URL or body.

## D051 — At-risk detection is a static register over extension and MIME

The format-risk report is deliberately conservative: it matches a static list
of obsolete formats by filename extension or stored MIME. It does not claim
magic-byte detection or a Siegfried sidecar yet; an item with neither field is
not classified rather than guessed.

## D052 — Parity is an explicit, opt-in set of ordinary blobs

`[parity] enabled` defaults to false and no background job creates a set: every
`parity_sets` row comes from `localwayback parity create`, the admin action or a
`parity_create` job. `parity.auto_for_collections` records which collections are
considered parity-worthy but does not scan or encode anything on its own.

The code is self-contained Reed–Solomon over GF(256) (Cauchy generator
`[I | C]`, any `data_shards` of `data_shards + parity_shards` reconstruct the
blob). It is not the `reed-solomon-erasure` crate: adding that crate would have
required new `Cargo.lock` entries that cannot be produced without running cargo,
and the plan allows a stated deviation over a build that might not resolve. The
API, geometry and MDS guarantee are the same; the encoder lives in
`crates/parity/src/rs.rs` with round-trip and loss tests.

Shards are stored as ordinary blobs through the storage router, so they get the
same staging, fsync, rename, replication and audit as any other blob. A set
never deletes or rewrites the source blob except to restore it after the
reconstruction hashes back to `parity_sets.blob_hash`, and a set's `state` never
substitutes for `blob_replicas` health. Deleting a set removes parity only; the
source and any shard content referenced by an item, trash row or another set
are left in place.
## D053 — Releases and wikis reuse `git_threads`

Releases are `git_threads.kind = 'release'` with `number` taken from the provider
release id (a deterministic FNV-1a local number is the fallback), so a re-sync is
an upsert and a vanished release is flagged, never deleted. Release assets use
the existing attachment table and byte cap; assets whose host is not the
configured provider (or `github.com`/its download hosts) or that exceed the cap
are recorded as skipped, and their name/size/URL stays in `raw_json`. Wiki pages
are `kind = 'wiki_page'` from a shallow top-level `*.md` listing of the mirrored
`<repo>.wiki.git`; `number` is a deterministic FNV-1a hash of the page name and
`external_id` is a URL slug, so adding a page does not renumber existing ones.
Page paths and history are kept in the wiki mirror. `include_releases` and
`include_wiki` live in `git_sources.options_json` (both false by default) and a
disabled kind makes no provider or git call. ee16287 (Archive git releases and wiki pages)

## D054 — Items have an owner; a taken-down blob is blocked; OAI and metrics follow the access rules

- **Owner.** Migration `0014_item_owner.sql` adds `items.created_by` (nullable, `ON DELETE
  SET NULL`). It is set once, after the item exists, by the chunked upload completion, the
  direct `POST /api/v1/items` and the `/upload` form fallback. It is deliberately **not** a field
  of `ItemRecord` (every query that selects an item stays unchanged); `items::created_by` and
  `items::set_created_by` are the only readers and writers. Rows from the CLI, importers, IA, git
  or an auth-disabled instance stay `NULL` and are curator/admin-only.
- **Who may edit.** `PATCH` and `DELETE /api/v1/items/{id}` need `write` at the route; the handler
  allows admins, curators and the auth-disabled operator, or the user in `created_by`; anyone else
  gets 403 (the item is readable to them, so 404 would not hide it). Pin, unpin, tags and collection
  membership stay curator-only (D045). A hidden item is still 404.
- **Direct uploads.** `IngestService::ingest_direct_for` applies `uploads.user_quota_bytes`
  (non-admins) and `users.quota_bytes`, records the owner and adds the bytes to `used_bytes`, the same
  accounting as a chunked upload. The `/upload` fallback uses it and audits as the signed-in user
  (it used to audit as `web-upload` with no quota).
- **Blocklist.** `blocked_blobs(blake3_hex, reason, takedown_id, blocked_by, blocked_at)`.
  `takedowns::apply` inserts the item's primary blob in the same transaction as the tombstones.
  `finish_ingest` checks after hashing: a blocked hash fails with `IngestError::BlockedBlob` (HTTP
  451, `Unavailable For Legal Reasons`), and if the placement just wrote bytes for a blob with no
  row, those replicas are removed. This covers every ingest route (upload, import, IA, crawl, git
  and torrent file ingest through `ingest_*`); writers that call the storage router directly (WARC
  record payloads, git bundles) are not covered. `GET /api/v1/admin/blocked-blobs` lists and
  `DELETE /api/v1/admin/blocked-blobs/{hash}` unblocks (audited as `takedown.unblock`); tombstoned
  items stay tombstoned. A *rejected* takedown blocks nothing.
- **OAI** is not a separate public surface: it uses the instance read rule (`public_read`, or a
  sign-in), then the public item rule for what it lists (D049 is otherwise unchanged). Resumption
  tokens are still unsigned but must name a public set and a served prefix.
- **Metrics** need an admin when auth is on. `/healthz` and `/readyz` stay public.
- **Cache.** Any signed-in JSON or HTML response without its own `Cache-Control` is `no-store`.
- **OpenAPI.** `/api/v1/openapi.json` is a static table of path, method, access and summary. It has
  no schemas on purpose; a unit test scans the routers and fails if a routed path is missing.

## D055 — Discussions over GraphQL, exact OAI bounds, proxy-free webhooks, read preflight

- **Discussions.** `git_threads.kind = 'discussion'`, `number` = the discussion number,
  `external_id` = the GraphQL node id, `state` = `open`/`closed`, `labels_json` = the category
  name, `raw_json` = the GraphQL node verbatim (including `comments.totalCount` and `pageInfo`).
  The opening post is a `git_thread_events` row (`kind body`, ordinal 0) and every comment a
  `comment:<node id>` event, so the existing ordered-event model and attachment rewriting apply;
  nothing is stored only in `raw_json`. One GraphQL request fetches 100 discussions with their first
  100 top-level comments, ordered by `UPDATED_AT`; later pages follow `endCursor` up to the same 20-page
  cap as issues. Limits kept honest: comments beyond 100 and replies to comments are not
  stored (the thread page says "holds N of M comments"), and there is no incremental `since`, so each
  sync walks every page. A walk cut short by the page cap does not flag vanished rows.
  Off by default: `include_discussions` in `git_sources.options_json` (false); with it off no
  request is made. `localwayback git sync --discussions` overrides the option for that run only and
  does not rewrite the source. GraphQL always needs a token: no token, a 401/403/404 from GraphQL,
  an auth-type GraphQL error, a non-GitHub upstream or Discussions disabled upstream are recorded in
  `git_sync_state` (`kind = 'discussions'`, status `skipped`, reason in `last_error`) and shown on the
  empty discussions page; they never fail the repository mirror. Rate limits stay retryable.
  Vanished discussions are flagged, never deleted. No migration was needed.
- **OAI bounds.** `from`/`until` accept `YYYY-MM-DD` (whole UTC day, as before) or an RFC 3339
  date-time (offsets are converted). A date-time is exact: `from` is the first instant and `until`
  includes the whole named second (datestamps are second-granular), or the exact millisecond when a
  fraction is given. `from` and `until` must use the same granularity (OAI-PMH rule), else
  `badArgument`. Header datestamps are emitted without milliseconds so they match the granularity
  `Identify` declares. A datestamp is still `created_at`, so editing an item does not re-harvest
  it; that needs an `updated_at` column and is left open.
- **OAI Identify.** `[oai] admin_email` supplies `adminEmail`; empty omits the element (strict
  harvesters may then refuse the repository, which is the operator's call) and a value must have one
  `@` and no whitespace or control characters. `baseURL` is `<server.base_url>/oai`, or `[oai]
  base_url` when set. If the server binds one address and is published at another, set one of
  them; the default advertises `http://127.0.0.1:8420/oai`.
- **Webhook proxies.** The webhook client calls `no_proxy()` so `HTTP_PROXY`/`HTTPS_PROXY`/
  `ALL_PROXY` never apply: a proxy would resolve the target name itself and skip the public-address
  check and the pinned address. An operator who needs a proxy to reach the webhook must run the
  webhook receiver reachable directly, or relay it. The same holds for any other client in the
  tree that pins an address (crawl was not changed in this commit).
- **Read preflight.** `StorageRouter::get` heads and opens the first replica before it returns and
  requires the stored size to equal the blob size. A missing or short replica is marked corrupt (as
  a failed mid-read already did) and skipped; the opened stream is handed to the failover pump, so
  no byte is read twice. If every replica is gone the call fails with the new
  `StorageError::ReplicaMissing` (raw/download answer 410 with no payload headers); if the only
  failures were transient it is `NoReplica` (503). `check_readable` does the head-only version for
  `HEAD`. Costs one metadata call per read (a `HEAD` on S3). Callers that treated `NoReplica` as a
  loss (parity, jobs, previews) now treat `ReplicaMissing` the same way.
- **Crawl scope covers pages, not what pages need.** A seed's scope, depth and page limit apply to
  pages. Anything a saved page loads (images, styles, scripts, fonts) is fetched from any host, one
  step past the last depth, under the same robots.txt, politeness, byte limits and private-address
  guard; `exclude` patterns still apply. Without this a page kept its text and lost its looks as
  soon as its files sat outside the prefix.
- **List seeds.** A sitemap, feed, CDX or WARC seed stored before this change has a scope of its own
  address. `effective_scope` widens it when a run starts, so no stored seed is rewritten.
