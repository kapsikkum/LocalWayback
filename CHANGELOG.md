# Changelog

All notable changes to LocalWayback are recorded here. Phases follow `PLAN.md`
§16; the tree stays buildable at every entry.

## Unreleased — crawler repairs and a clearer web archive

### Added
- A **Save a page** form on `/web`: just the page, or up to 50 pages under it; once, or every hour, day or week. Progress shows on the page and updates by itself.
- `/admin/crawl` in plain words: page limit, depth and repeat on the form, live progress, a reason when a crawl stops, and **Remove from list**. Each crawl has its own page listing what was saved, skipped and failed, and why.
- `LW_CRAWL_ENABLED` turns the crawler on without editing `config.toml`, for Docker.

### Changed
- **Capture now** saves only the page you asked for, with its pictures and styles. Pages under it are a choice on the form. It used to follow links from a home page and leave out the pictures of a deeper page.
- Pictures, styles, scripts and fonts are saved wherever they are hosted and do not count towards the page limit. Links are still followed only inside the seed's scope.
- Starting a crawl by hand always checks every page again instead of skipping pages saved recently.

### Fixed
- SQLite crawls failed batches with "database is locked" and then waited 30 seconds; write transactions now take the write lock up front.
- Sitemap, feed, CDX and WARC seeds fetched none of the pages they list, because the scope covered only the address of the list itself. Existing seeds are read correctly without editing.
- A crawl whose sitemap could not be read stayed "queued" for ever and blocked the site; it now fails with a reason. Runs whose job is gone are closed.
- Links were not followed from a page that had not changed since the last crawl, so a watched site could stop at its front page.
- A link found on 100 or more pages was dropped as a crawler trap.
- `srcset`, `poster`, `@import`, inline `style` and upper-case tags were not searched for pictures and styles.
- Cookies were repeated on every request and could be sent to another host after a redirect.
- 429 and 503 answers are retried after the time the site asks for; a robots.txt that did not come is asked for again within minutes instead of a day later, and a crawl that saved nothing is marked failed.
- A redirect from `http` to `https` or to `www` no longer ends the crawl.
- `example.com:8080/page` works in the web lookup.
- `shard.css` was served but never linked, so bars, meters and right-aligned buttons had no styling.
- Git copies failed with "cannot create bundle" when the data folder was a relative path, which is the default.
- Buttons, fields, tables and panel headings line up on every page: buttons sit level with the boxes beside them, and every table starts under its panel's heading.
- On a phone, titles wrap instead of being cut off, addresses in tables keep a readable width, and tabs and the footer stay inside the page.

## Unreleased — PostgreSQL scaling and multi-node roles

### Added
- PostgreSQL driver through SQLx `Any`; PostgreSQL is the default `database.url`, while `serve --sqlite` keeps the zero-setup single-node path.
- Separate `migrations/postgres` schema with `BIGINT`, `tsvector` and GIN full-text indexes; `migrations/sqlite` keeps FTS5.
- PostgreSQL job claims use `FOR UPDATE SKIP LOCKED`, serialized per job kind so the concurrency limit cannot be raced; SQLite keeps `BEGIN IMMEDIATE`.
- `serve --role web|worker|all`: HTTP-only, worker/scheduler-only, or the combined default.
- Advisory-lock scheduler leadership so only one worker schedules crawls and retention in a multi-node deployment; the lock is released when the guard is dropped, and idle workers retry so leadership fails over automatically.
- `[retention]` configuration and batched pruning of terminal jobs and audit history, run by the worker leader, with a `(status, updated_at)` job index for the sweep.
- PostgreSQL smoke test in CI, and Compose now starts PostgreSQL by default.
- NixOS module provisions local PostgreSQL and creates the database and role by default.

### Fixed
- PostgreSQL boolean columns are stored as `BIGINT` and decoded through `DbBool`; shared SQL uses portable `ON CONFLICT`, `$n` placeholders, `CASE` instead of scalar `max()`, and `LOWER()` instead of `COLLATE NOCASE`.
- PostgreSQL admin stats use `pg_database_size`; PostgreSQL snapshot button explains that `pg_dump` is required.
- `serve --sqlite` puts the database under `storage.data_dir` instead of a hardcoded `./data` path.
- A PostgreSQL configuration warns when an unused legacy SQLite database is present, so an upgrade does not silently look like data loss.

## Unreleased — repository browsing, Docker and release polish

### Added
- GitHub Actions Docker build on every CI run and GHCR image publication on `v*` tags.
- `Dockerfile`, `compose.yaml` and a non-root entrypoint; Docker health check and a named data volume.
- `LW_BASE_URL` and `LW_AUTH_ENABLED` environment overrides.
- Git folder and file browsing from the mirrored head: `/tree/{path}` and `/blob/{path}`.
- README screenshots, quick-start instructions, architecture and security notes; AGPL-3.0 LICENSE.
- Flake `packages`, `overlays.default` and `nixosModules` outputs for `x86_64-linux` and `aarch64-linux`.
- NixOS module with typed options and freeform TOML `settings`, a generated `/etc/localwayback/config.toml`, and a hardened systemd unit.

### Fixed
- `/git` now shows live sync state (`syncing`, `queued`, `synced`, `failed`), the last error and a working **Sync now** button, so a multi-minute clone no longer looks idle.
- Crawler seed rows were unreadable when URLs forced the nine-column table to collapse; they are now stacked rows with schedule, last run, pages, bytes and actions.
- Git repository pages render archived README Markdown, drop broken relative media, show honest issue/PR counts and no longer offer dead snapshot/file links.
- Home statistics show real web-capture and git-repository counts instead of hardcoded zeroes, and the home strip no longer hides uploads behind crawl WARC plumbing.
- Preview no longer treats `.warc.gz` as a tar archive, which dead-lettered `preview_render` jobs and flooded notifications.
- Job progress is shown as a phase (`mirror`, `copy → warm`, thread counts) instead of raw JSON.
- Page headers stack cleanly on narrower screens, and long file previews scroll inside their panel.
- Removed the redundant footer tagline.

## Unreleased — web lookup actions and crawl scheduling

### Added
- `/web?url=…` with no local captures offers three actions: `POST /web/backfill` (queues an
  `ia_cdx_ingest` job, exact match, 100 captures), `POST /web/capture` (one-shot crawl seed) and
  `POST /web/watch` (hourly/daily/weekly re-crawl of the page and same-host links). Capture and watch
  are disabled with a pointer to `/admin/crawl` when `[crawl] enabled = false`; the backfill is not.
- Crawl scheduler: `serve` checks due seeds every 60 s and starts one run per due, enabled,
  unpaused seed without an active run; missed windows coalesce into a single catch-up run. Schedules
  are UTC: `@hourly`, `@daily`, `@weekly`, `@monthly`, `@yearly` or a 5-field cron (`*`, numbers,
  ranges, lists, `*/n`). `crawl add --schedule` and the seed API now reject anything else.
  `/admin/crawl` shows the next due time. No migration.

### Fixed
- `ia_cdx_ingest`: `max_captures` is now a total cap across continuation jobs, not per job.

## Unreleased — close the open audit items

### Added
- Git discussions (PLAN §9.2): opt-in GitHub GraphQL sync into `git_threads.kind = 'discussion'`
  with comments as `git_thread_events`; `include_discussions` in `git_sources.options_json`;
  `localwayback git sync --discussions`; `/git/{source}/{owner}/{repo}/discussions` and
  `/discussions/{number}` pages, a Discussions tab and an index column. Skips (no token, GraphQL
  401/403, disabled upstream) are recorded, not failures. No migration.
- `[oai] admin_email` and `[oai] base_url` in `config.toml`.
- `StorageRouter::check_readable`, `StorageError::ReplicaMissing`.

### Fixed
- OAI `from`/`until` accept exact RFC 3339 date-times (previously truncated to the day), datestamps
  are second-granular, `Identify` no longer invents `adminEmail` (N-10, N-11).
- Raw/download fail with 410 before any header when no replica can serve the blob, and fall back
  past a missing or short replica; `HEAD` checks too (N-13).
- Webhook delivery ignores `HTTP_PROXY`/`HTTPS_PROXY` so the pinned public-address check holds (N-14).

## Unreleased — final audit fixes

### Added
- Migration `0014_item_owner.sql`: `items.created_by` and the `blocked_blobs` table.
- Uploaders may `PATCH`/`DELETE` their own items (chunked, direct and `/upload` uploads record the
  owner); curators and admins may edit any. Direct uploads enforce `users.quota_bytes` and
  `uploads.user_quota_bytes` and are audited under the signed-in user.
- Applying a takedown blocks the blob's BLAKE3; ingest refuses it (HTTP 451) until an admin calls
  `DELETE /api/v1/admin/blocked-blobs/{hash}`. `GET /api/v1/admin/blocked-blobs` lists the hashes.
- `GET /api/v1/openapi.json`: static list of every path, method and required access (no schemas).
- Admin form errors render with the console chrome, the real status and a "Go back" link.
- `docs/AUDIT-2026-12-05-FINAL.md`, D054; OPERATIONS notes on cookies, `/metrics` and `/oai`.

### Fixed
- `/oai` now needs read access like the rest of the reader (it was always public); C0 control
  characters can no longer make OAI responses ill-formed XML; forged resumption tokens cannot select
  a private set or an unserved prefix.
- `/metrics` needs an admin when auth is on (the gate was unreachable).
- Signed-in JSON and HTML (token pages included) are `Cache-Control: no-store`.
- Parity delete no longer releases a shard blob that a capture, WARC import, git bundle or
  attachment, torrent file or derivative still references; a shard file that vanished is reported as
  a lost shard instead of a 500.
- The saved-feed "Back" link no longer carries the raw feed token in its URL.
- `notifications.webhook_url` is redacted in the config view (secrets live in webhook paths).
- Login limiter table is bounded (expired sweep, then a shared stricter bucket).
- UI: parity panel is no longer nested in the at-risk card; removed "Not implemented (Phase 5)" from
  the blob inspector, the fake torrent controls and a duplicated panel on `/ingest`; the item page
  has one "Provenance" panel; `/upload` shows a human chunk size; dead `phase5.html` and
  `git_placeholder.html` templates deleted.

## Unreleased — PAR2-style parity (§6.5)

### Added
- New `localwayback-parity` crate: self-contained Reed–Solomon over GF(256)
  (Cauchy `[I | C]` generator, systematic, MDS), shard split/pad/assemble, and a
  service that creates, verifies and repairs parity sets through
  `StorageRouter`.
- Migration `0013_parity.sql`: `parity_sets` (`creating|ready|degraded|
  repairing|failed`) and `parity_shards`, with `blob_hash` and `set_id` indexes.
  Shards are ordinary content-addressed blobs, not a separate tier.
- Config `[parity]`: `enabled = false`, `data_shards = 8`, `parity_shards = 2`,
  `max_blob_bytes = 268435456`, `shard_max_bytes = 67108864`,
  `auto_for_collections = []`. Nothing is encoded automatically.
- Jobs `parity_create`, `parity_verify`, `parity_repair`, each with `dry_run`.
- CLI `parity create <blob> [--collection slug] [--dry-run]`,
  `parity verify <blob|set>`, `parity repair <set>` and `parity status`.
- Admin JSON: `GET/POST /api/v1/admin/parity`,
  `POST /api/v1/admin/parity/{id}/verify`, `POST .../repair`,
  `DELETE /api/v1/admin/parity/{id}`. `/admin/integrity` lists sets with
  create / verify / repair / delete actions.
- Repair refuses more than `parity_shards` losses, restores the source blob only
  after the reconstruction hashes to the recorded BLAKE3, and writes shards with
  temp + fsync + rename through the backend. Every mutation is audited.
- Without the `reed-solomon-erasure` dependency (see D049), the encoder is
  tested in-crate: GF arithmetic, encode/decode round-trip, parity-only
  reconstruction, two-loss recovery, three-loss refusal, shard padding, missing
  data/parity shard repair, corruption detection, source restoration, delete,
  disabled path and job dry-run/failure.
## Unreleased — git releases and wiki

### Added — releases and wiki archival
- `git sync --releases` archives GitHub releases into `git_threads`
  (`kind='release'`) with provider ids, raw JSON, draft/prerelease/published
  state and conditional requests; asset downloads honour the existing byte cap
  and host allowlist, and skipped assets keep their name/size/URL.
- `git sync --wiki` mirrors `<owner>/<repo>.wiki.git` and lists top-level
  `*.md` pages as `kind='wiki_page'` with stable page numbers and slugs. A
  missing wiki is recorded in `git_sync_state` and never fails the repo sync.
- `/git/{source}/{owner}/{repo}/releases` and `/wiki/{page}` now read real rows
  with sanitised Markdown, honest empty/404 states, and real release/wiki tab
  and `/git` index counts.
- Tests: release opt-in/no-HTTP, upsert/update/vanished, ETag reuse, wiki page
  numbering/slugs, missing wiki, UI empty state, release-body sanitisation and
  tab counts. ee16287 (Archive git releases and wiki pages)

## Unreleased — Wayback replay

### Added — `/web` replay
- `GET /web/{ts}/{url}` resolves exact / nearest-≤ / nearest-> captures and
  serves a provenance banner plus a sandboxed iframe; `/web/{ts}if_/{url}` is
  the rewritten inner document and `/web/{ts}id_/{url}` is the unrewritten
  debug copy.
- HTML rewriting covers `href`/`src`/`action`/`poster`/`srcset`/`data-src`,
  `<base href>`, inline `url(...)` and `<style>` blocks; CSS rewriting covers
  `url(...)` and `@import`, including CSS escapes. Non-HTML/CSS is untouched.
- Replay headers are sanitised (hop-by-hop, cookies, framing and transport
  policies dropped), carry `Memento-Datetime`, `Link: <original>; rel="original"`
  and `X-Archive-*`, and raw replay sets `Content-Security-Policy: sandbox`.
- `GET /web/timegate/{url}` honours `Accept-Datetime` with a 302 and
  `GET /web/timemap/{url}` negotiates `application/link-format`.
- `[wayback] missing_asset` policy: `offline` (default 404), `passthrough`
  (opt-in live proxy with a warning header) and `fallback_ia` (fetch and cache).
  Passthrough redirects and IA fetches re-check `ensure_public_url`.
- Tests: URL/CSS/srcset/base rewrites, WARC/HTTP parsing, cookie stripping,
  header-injection refusal, nearest-capture direction, TimeGate/TimeMap and
  non-HTML byte passthrough.
## Unreleased — audit follow-ups (2026-12-05)

### Security
- `private`, embargoed and soft-deleted items are now actually hidden: a single
  `Access` predicate guards the item page, `/api/v1/items`, listings, search and
  facets, tag/collection views, raw/download (GET, HEAD, ranges) and previews.
  Hidden items return the same 404 as missing ones. `unlisted` items are
  readable by ID but absent from listings and search. Admins and curators (and
  everyone with `auth.enabled = false`) see everything.
- Takedowns tombstone every live item sharing the blob in one transaction and
  audit inside it; preview shows the affected items.
- Audit rows and `takedowns.decided_by` carry the signed-in user instead of a
  hard-coded `admin` (`auth.enabled = false` stays `admin`, explicitly).
- Uploads are owned: `uploads.user_id` is set and checked on status, append,
  complete and abort (404 for other users, admins see all). New
  `uploads.max_open_per_user` and `uploads.user_quota_bytes`.
- Editing or deleting existing items and collections now needs `curator`;
  uploaders can still create items, collections and uploads.
- Git mirrors: new `git.allowed_protocols` and `git.allow_local` (default off),
  enforced on add, on every sync and through `GIT_ALLOW_PROTOCOL`.
- IA client: redirects are followed by hand with a per-hop public-address check,
  connections pinned to the checked addresses, metadata/CDX included; NAT64,
  6to4, documentation, IPv4-compatible and other transition ranges rejected.
- Downloads add `X-LW-Captured-At` when a single real capture time is known.

### Changed
- `items::get_visible`, `items::list`, `search::search`, `search::facets`,
  `tags::{list_with_counts,item_count,co_occurring}` and
  `collections::{list_with_counts,item_count}` take an `Access`.
- `parse_repo_url` refuses local paths; use `parse_repo_url_with`.
- Preview responses for non-public items are `Cache-Control: private, no-store`.

## Unreleased — UI and security audit (2026-12-05)

### Fixed
- Raw/download responses force all XML types to attachment and carry a sandbox
  CSP plus `X-LW-Origin`, `X-LW-Sha256`, `X-LW-Upstream-URL` (stored XSS via
  `text/xml`).
- Git attachments are fetched only from GitHub attachment hosts or the
  configured provider; the token is never sent elsewhere. `git clone` takes a
  `--` separator.
- CSRF fields are injected into every POST form, whatever the attribute order
  (ingest, export and takedown forms failed under auth).
- `/jobs` needs admin, `/ingest` needs write, `/preferences` POST is public.
- `/ingest` no longer serves fixture dry-run tables or prefilled sample values;
  the base thumbnails no longer carry invented titles.
- Search tag facets link to real tag pages; 5xx bodies no longer carry SQL or
  paths; export JSON drops the artifact path; database and backup files are
  `0600`; login/admin `next` rejects backslashes and control characters.
- Logs, job progress, upload progress bar and icon-only nav layout fixes.
- Full report: `docs/AUDIT-2026-12-05.md`. (Audit 2026-12-05: fix stored XSS on raw, git attachment SSRF, CSRF injection, /jobs exposure, fixture leaks)

## Unreleased — admin operations

### Added — honest config, logs, backups and takedowns
- `GET /api/v1/admin/config` and `/admin/config` show the validated startup
  configuration read-only. Secrets and URL userinfo are redacted; every key is
  listed as restart-required because no config writer exists.
- In-memory `tracing` ring buffer (10,000 lines) with level/module filters,
  `GET /api/v1/admin/logs` and `/admin/logs`. Tokens, cookies, authorization
  values and URL userinfo are redacted before retention.
- `POST|GET /api/v1/admin/backups` runs `VACUUM INTO` under
  `<data>/backups` and records size/SHA-256/state; verify re-hashes and delete
  removes file plus row. `/admin/backups` lists only real files and documents
  the manual CLI restore path.
- Migration `0009_admin_ops.sql` adds `takedowns` and `backups`, plus
  `items.takedown_notice`. Takedown API/UI supports record, preview, apply and
  reject. Apply soft-deletes payload serving, keeps metadata and writes a public
  tombstone notice; reject records a reason. Every mutation is audited.
- Item pages render tombstones instead of 404, with the public notice and
  metadata, and no raw/download link.
- Tests: config secret exclusion, ring order/filter/redaction, backup
  create/verify/tamper/delete, takedown apply/reject audit and public 404s.
## Unreleased — Phase 5 (IA ingest)

### Added — Internet Archive ingest
- New `localwayback-ia` crate: IA metadata (`GET /metadata/{id}`), resumable
  `Range` downloads with retry/backoff through a shared per-host limiter,
  published md5/sha1/crc32 verification, CDX capture import and a minimal WARC
  indexer.
- Migration `0006_captures.sql` adds `web_captures` (SURT `url_key` index,
  payload/blob references, WARC offsets), `ia_item_files` (idempotency by
  `(identifier, filename, checksum)`) and `warc_imports` (by filename + sha256).
- IA item ingest stores every selected file as `origin = ia_item` with
  `provenance_json.ia`, maps title/description/creator/date/subject/license to
  item fields and `source:ia`/`license:*`/`year:*` tags, and stores the raw
  metadata JSON as its own item. A checksum mismatch sets
  `origin_verified = mismatch`, writes `origin_checks`, quarantines the file and
  raises an `ia_checksum_mismatch` notification.
- CDX ingest paginates by cursor, canonicalises URLs into a scheme-independent
  SURT-ish key, fetches `/{ts}id_/` payloads into blobs, and inserts one
  `web_captures` row per CDX row. Unknown payloads keep `payload_present = 0`.
  Captures from private/CGNAT/loopback targets are rejected by the SSRF guard.
- WARC import indexes `response`/`resource`/`revisit` records from
  `.warc`/`.warc.gz` with record offsets and lengths; re-importing the same file
  is idempotent.
- Jobs: `ia_item_ingest`, `ia_cdx_ingest` (cursor continuation) and
  `warc_index`, registered by the CLI worker.
- CLI: `localwayback ia item <id> [--collection] [--files] [--tags] [--dry-run]`,
  `ia cdx <pattern> --from/--to/--match-type/--collapse`, `warc import <file>`.
- UI: `/ingest` has a real metadata-only dry run and enqueues IA item jobs;
  `/web` and `/web/timemap/{url}` read `web_captures` for counts, the capture
  table and nearest capture. `/web/{ts}/{url}` is an explicit replay
  placeholder.

### Still stubbed
- Replay (WARC record extraction, HTML/CSS rewriting, Memento TimeGate),
  WARC writing and CDX/WARC export.

## 0.4.0 — 2026-12-04 (Phase 4)

### Added — previews wired end-to-end
- `localwayback-preview` is built at startup from `[preview]` config and stored
  in `AppState`; relative `derived_dir` paths resolve under `storage.data_dir`.
  Tool discovery is logged once (ffmpeg, pdftoppm, pdftotext).
- Ingest enqueues `preview_render` (`{item_id, blob_hash, kind}`) after the
  blob/item transaction commits. The handler is idempotent, checks `cached()`
  first, reads the blob through `StorageRouter::get`, and only retries typed
  transient errors.
- `GET /api/v1/items/{id}/preview/{kind}` serves cached derivatives with the
  recorded MIME, a BLAKE3-of-file-bytes `ETag`, `Cache-Control: public,
  max-age=86400`, `nosniff` and `304` on `If-None-Match`. A miss returns
  `202 {"status":"pending"}` and enqueues a render without blocking.
- Kinds: `thumb256`, `thumb1024`, `poster`, `waveform`, `pdf_page1`, `text`
  (plus `archive`, `epub`, `warc`, `fallback`). `text` tries the sanitised text,
  Markdown and PDF-text records. Text responses carry a no-script CSP.
- Item pages render real previews: image `srcset`, video poster + `<video>`,
  audio waveform + `<audio>`, PDF page 1, sandboxed sanitised text iframe,
  archive entry table and EPUB chapter list. Missing previews show a JS-free
  refresh link.
- `blob_gc` calls `PreviewService::purge_blob` for every blob row it removes,
  through a storage `DerivativePurger` hook.

### Added — tests
- 4000×3000 PNG upload → polled item page/endpoint, `image/png`, ETag 304.
- Text containing `<script>` → sanitised HTML, no raw script, no-script CSP.
- Zip upload → item page lists entries from preview metadata.
- Preview miss → `202`, queued job, manual execution, then `200`.
- `blob_gc` removes derivative files; deleted item returns 404.

## 0.3.0 — 2026-12-04 (Phase 3)

### Added — UI on the real server
- Moved `ui/` to `crates/ui` and added `localwayback-ui` to the workspace; the
  preview binary and standalone workspace table are gone.
- `localwayback-app` now owns the shared `AppState` (pool, storage router,
  ingest service, config, job queue, metrics) used by both API and UI.
- `/`, `/items/{id}`, `/collections`, `/collections/{slug}`, `/tags/{tag}` and
  `/search` read the live repositories and FTS index. Unknown ids render the
  shared 404 page with chrome.
- Fixture-backed screens are isolated in `admin.rs`/`content.rs`
  (`/admin*`, `/git*`, `/torrents*`, `/web*`, `/ingest`, `/export`).
- `/upload` uses the chunked API through `/static/upload.js` (CSP-safe, external
  script) with resume, real progress, duplicate reporting and a streaming
  multipart fallback for small files.

### Added — downloads
- `GET|HEAD /api/v1/items/{id}/raw` and `/download` stream through
  `StorageRouter::get` with single-range support (`206`, `Content-Range`,
  `Content-Length`, `Accept-Ranges`), `ETag` from BLAKE3, `If-None-Match` 304,
  `If-Range`, and a sanitised `Content-Disposition`.
- Dangerous MIME types are forced to attachments; `X-Content-Type-Options:
  nosniff` is always set. Mid-stream errors abort the body.

### Added — tests
- Full-app integration test on an ephemeral port: upload via API, item HTML,
  FTS search with `<mark>`, full/ranged download, conditional request, HEAD,
  upload page and 404 chrome.
- Server-side multipart fallback test.
- Unit coverage for range maths, ETag negotiation and filename header injection.

## 0.2.0 — 2026-12-04 (Phase 2)

### Added — ingest and uploads
- `crates/ingest`: magic-byte + extension detection, filename sanitisation,
  resumable chunked uploads, folder import and transactional item creation.
- `POST /api/v1/uploads`, `PATCH /api/v1/uploads/{id}` with `Content-Range`
  (contiguous chunks; per-chunk and total caps), `POST .../complete`,
  `DELETE .../{id}`, and the `upload_sweep` job.
- `POST /api/v1/items` multipart path for small files (streamed to a capped
  temp file, then the same pipeline).
- Dedupe by content: same bytes reuse one blob row and create a new item.
- Claimed MIME stored separately from the sniffed MIME; hostile filenames are
  sanitised metadata only.

### Added — items, collections, tags, search
- Item REST: cursor-paginated list with filters (`origin`, `media_kind`,
  `collection`, `tag`, date range), detail with tags/collections, patch,
  soft-delete, pin/unpin.
- Collection REST: create/list/detail/patch/delete with nested parents, slug
  validation and cycle prevention.
- Tag REST: namespaced `ns:value` attach/detach/list with usage counts.
- SQLite FTS5 `items_fts`, trigger-based base sync, `refresh_item` for tags and
  collections, ranked search, facet counts, and `localwayback reindex`.
- `GET /api/v1/search` (ranked results + facets, filterable).

### Added — lifecycle and integrity
- Eviction now moves objects to `trash/<date>/<key>`, records a `trash` row and
  purges after `storage.trash_retention_days`; pinned and last-replica blobs
  stay.
- `blob_gc`, `scrub_blobs` (deterministic sampling, default 2%),
  `tier_migrate` and `upload_sweep` job handlers.
- `doctor --fix`: DB/storage reconciliation, orphan adoption, missing-replica
  marking, quarantine for hash-mismatched files, with audit entries.
- CLI `import dir`, `reindex`, `doctor --fix`, `upload sweep`,
  `tier migrate`, and full-walk `blob verify`.

### Migration
- `0002_phase2_ingest.sql`: `uploads`, `trash`, `quarantine`, `items_fts` and
  triggers, plus item MIME/size/source-path columns and listing indexes.

### Security
- `auth.enabled = true` is rejected until Phase 3; `false` logs a startup
  warning and the anonymous middleware slot is in place.
- Upload body/per-chunk/total caps, header timeouts, contiguous chunks, private
  temp files, and no user-controlled paths.
- Tests cover traversal/NUL/10k filenames, concurrent completion, FTS rebuild
  stability, truncation-safe failover, scrub/heal, adoption/quarantine, trash
  purge and 8 parallel uploads.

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
