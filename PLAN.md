# LocalWayback — Self-Hosted Archive + Wayback Machine (Rust)

**Status:** design plan, pre-implementation
**Audience:** implementing worker agent(s)
**Runtime:** Rust 2024 edition, single binary + optional sidecars, Linux-first (x86_64, aarch64)

---

## 0. How to use this document

- This file is the source of truth. Implement in the order of **§16 Phases**; each phase has explicit *deliverables* and *done-criteria*.
- Do not invent scope. If something here is ambiguous, prefer the simpler option, note it in `docs/DECISIONS.md`, and continue.
- Before writing code that uses a crate, confirm the crate name and current version (`cargo search <name>`, `cargo add --dry-run`). This plan lists intended crates, not exact versions.
- Every phase must end with: `cargo fmt`, `cargo clippy --all-targets -- -D warnings`, `cargo test`, and a short entry in `CHANGELOG.md`.
- Keep the build working at every commit. No long-lived broken branches.

### Table of contents

1. Vision, scope, non-goals
2. Product surface
3. Architecture
4. Repository layout
5. Data model
6. Storage engine & tiering
7. Archive ingest pipeline
8. Wayback engine (WARC / CDX / replay) + crawler
9. Git & issue archival subsystem
10. Torrent & DHT archival
11. Categorisation, metadata & search
12. Previews & derivatives
13. Admin dashboard
14. HTTP API & auth
15. Operations, resilience & security
16. Implementation phases
17. Extensibility contracts
18. Testing strategy
19. Configuration reference
20. Open decisions
21. Worker ground rules

---

## 1. Vision, scope, non-goals

### 1.1 Vision

A single self-hosted service that is simultaneously:

1. **A general archive** — upload, organise, describe, search, and preview arbitrary files (documents, media, software, datasets, web captures).
2. **A Wayback Machine** — store and replay web captures from WARC, with timestamped URL resolution, link rewriting, and Memento-compatible endpoints.
3. **A preservation-grade store** — content-addressed, checksummed, replicated across tiered backends, integrity-checked over time, exportable in open formats.
4. **A social/software history archive** — mirror git repositories, and snapshot issues, PRs, discussions, releases, wikis, and attachments from GitHub/GitLab/Forgejo and plain git remotes.
5. **Operable by one person** — single binary, embedded DB by default, batteries-included admin dashboard, clear recovery story.

### 1.2 Non-goals (v1)

- Not a general-purpose CDN or a media streaming service for the public internet.
- Not a crawler at Internet Archive scale. Crawling exists but is bounded and polite.
- No real-time collaborative editing, no social network features, no comments beyond archival provenance notes.
- No legal advice. Takedown tooling exists; policy is the operator's.
- No mobile apps. Responsive web UI only.
- No server-side JavaScript execution of archived pages (replay is client-side sandboxed).
- No public BitTorrent tracker and no attempt at bitmagnet-scale DHT coverage. Torrent support is archival (index + optional fetch), not distribution infrastructure.

### 1.3 Design principles

| Principle | Consequence |
|---|---|
| **Data outlives code** | On-disk formats are standard (WARC, BagIt, plain files, SQLite). No proprietary container that only this app reads. |
| **Never lose bytes** | Copy → verify → commit → only then delete source. All destructive ops are two-phase and logged. |
| **Deduplicate by content** | Blobs keyed by BLAKE3. Metadata references blobs; blobs never reference metadata. |
| **Boring, inspectable storage** | Sharded content-addressed paths. You can `ls`, `sha256sum`, `rsync` the archive without the app. |
| **Extensible by trait, not by fork** | New backends, ingestors, previewers, extractors, policies, and notifiers are trait impls registered by config. |
| **Degrade, don't crash** | A dead NAS or expired S3 credential marks replicas unhealthy; reads fall back; writes queue. |
| **Admin is a first-class feature** | Every background system has a UI page with state, controls, and logs. |

---

## 2. Product surface

### 2.1 Public/reader surface

- `/` — archive front page: collections, recent items, "on this day", search box, storage stats (optional).
- `/items/{id}` — item detail, metadata, provenance, versions, preview, download, related items.
- `/collections/{slug}` — collection tree browsing, facets, RSS feed.
- `/tags/{tag}` and facet browsing (`?tag=year:1998`).
- `/search?q=...` — full-text + faceted search.
- `/web/` — capture lookup by URL (calendar/timeline).
- `/web/{timestamp}/{url}` — replayed capture.
- `/web/timemap/{url}`, `/web/timegate/{url}` — Memento TimeMap / TimeGate.
- `/git/{source}/{owner}/{repo}` — mirrored repo browse: tree, commits, diffs, issues, PRs, releases, wiki.
- `/git/{source}/{owner}/{repo}/issues/{n}` — issue with full comment history and labels at capture time.
- `/torrents` — torrent index (source, size, kind, availability) and `/torrents/{infohash}` — file list, trackers, piece map, magnet, per-file downloads.
- `/export/...` — BagIt / WARC / JSONL exports.

### 2.2 Admin surface (`/admin`)

Detailed in §13. Every subsystem gets a page: overview, storage, tiers, jobs, ingest, wayback, git sources, users/quotas, audit, config, backups, logs, integrity, taskeowns.

### 2.3 API surface

`/api/v1/*` — versioned JSON/streaming API mirroring the UI capabilities, plus long-running job control and SSE progress. OpenAPI document generated (`utoipa`) and served at `/api/v1/openapi.json`.

### 2.4 Origin marking (mandatory)

Rule: a reader must **never** have to open the metadata page to know where bytes came from. Every item, capture, file entry, and download is labelled with its origin.

**Origins:**

| `origin` | Meaning | Typical `source_ref` |
|---|---|---|
| `upload` | uploaded by a user | — |
| `folder_import` | bulk local import | path |
| `ia_item` | file downloaded from an Internet Archive item | `archive.org/details/<identifier>` |
| `ia_wayback` | page/payload fetched from IA Wayback (`/web/<ts>id_/<url>`) | `web.archive.org/web/<ts>/<url>` |
| `ia_cdx` | capture known only from IA CDX, payload not yet retrieved | CDX line |
| `crawl` | captured live by the local crawler | seed id + run id |
| `warc_import` | from an operator-supplied WARC | original WARC filename |
| `git` | mirrored repository or issue/PR/wiki artefact | repo/issue URL |
| `torrent` | file content retrieved from a torrent swarm, web seed, or direct mirror | info hash / `.torrent` page |
| `manual` | created by an admin (derivative, collection stub) | — |

**Where the label appears:**

- **Item cards / search results / collection listings / tag pages:** a compact pill, e.g. `IA · item`, `IA · wayback`, `crawl`, `WARC`, `git`, `upload`. Text-first (no emoji-only badges) for accessibility; distinct colour per origin, with a tooltip carrying the upstream identifier.
- **Item detail page:** a provenance panel: origin, upstream URL (clickable), identifier, upstream capture/retrieval timestamps, upstream checksums (IA publishes `md5`/`sha1`/`crc32` in item metadata) next to local `sha256`/`blake3`, and a verification verdict — `verified`, `mismatch`, `not published`, `not checked`.
- **Wayback replay banner:** states who captured it — `captured by the Internet Archive on 2016-03-04` vs `captured by LocalWayback crawl on 2026-11-02`, plus the original URL.
- **Downloads:** response headers `X-LW-Origin`, `X-LW-Upstream-URL`, `X-LW-Captured-At`, `X-LW-Sha256`. Zip/multi-file exports include `PROVENANCE.json`; BagIt exports carry `Source-Organization` and `External-Identifier` in `bag-info.txt`.
- **API:** every item/capture JSON has `origin: { kind, label, upstream_url, captured_at, retrieved_at, verified, checksums[] }`. Filterable: `GET /api/v1/items?origin=ia_item`, `?origin=ia_wayback`, `?origin=crawl`.
- **Admin:** origin filter on the item table, plus an "origin coverage" widget (bytes by origin) and a "verification failures" list.

**Honesty rules:**

- Archived copies never masquerade as the original. Item pages show "Archived copy. Original: `<url>`" near the title for every non-upload origin.
- `origin` is set at ingest and immutable. Corrections are admin-only, audited, and keep the previous value in `audit_log`.
- IA downloads are checksum-verified against IA's published digests; a mismatch quarantines the blob, sets `verified = mismatch`, and raises an alert rather than silently trusting the bytes.

### 2.5 Theming & dark mode

Decision (made here, not deferred): **light and dark are both first-class themes with the same identity** — dark is a warm-dark "reading room at night", not an inverted light theme, not a blue-black dashboard, and not a CSS `filter: invert()` trick. A new install follows the operating system; either theme is one click away and the choice is remembered.

#### 2.5.1 Mechanism

- Tokens only. Components reference `var(--…)`; **no component may hardcode a colour**. The entire theme is a token set.
- `:root` = light. `html[data-theme="dark"]` = dark. Also set `color-scheme: light dark` (and the matching value per theme) so native controls, scrollbars, and form widgets follow.
- Resolution order: explicit user choice → `users.theme` for logged-in users → `lw_theme` cookie for anonymous → `prefers-color-scheme` when the choice is `system` → light.
- The resolved theme is rendered **server-side** into `<html data-theme>` (cookie or user row). No flash, no FOUC, and the UI works with JS disabled. A 12-line inline script is added only to resolve `system` → concrete theme before first paint and to keep `theme-color` meta in sync.
- Header control is a **single sun/moon toggle**, with `aria-label` and `title` stating the action ("Switch to dark theme"). No stored choice means **follow the system**; the first click pins an explicit choice; the icon always shows the state the click will produce (moon in light, sun in dark). A three-state segmented control was considered and rejected: it competes with the archive facet controls and reads as data, while the toggle is one unambiguous action.
- Reset to "system" is a preference, not a header action. It lives on the user preferences page (§13.7) and clears the stored choice.
- `?theme=dark` / `?theme=light` override for one page load (screenshots, bug reports, shared links). Does not persist.
- Print stylesheet forces light tokens: archives get printed.

#### 2.5.2 Dark token set

Same semantic slots, re-tuned. Warm neutrals, no blue tint, no pure black, no pure white.

| Token | Light | Dark |
|---|---|---|
| `--paper-0` (page) | `#f4f1ea` | `#171512` |
| `--paper-1` (card) | `#fcfbf8` | `#1f1c18` |
| `--paper-2` (raised) | `#eeeae1` | `#2a2621` |
| `--paper-3` (sunk) | `#e3ded1` | `#363029` |
| `--ink` | `#1f1b16` | `#ece6db` |
| `--ink-2` | `#585046` | `#c3bbae` |
| `--ink-3` | `#655d51` | `#a89f92` |
| `--line` / `--line-soft` | `rgba(31,27,22,.16)` / `.09` | `rgba(236,230,219,.18)` / `.10` |
| `--mark` (selection/hit) | `#f3dd7e` | `#5c4a12` |
| `--mark-soft` | `#f8edb8` | `#4a3c10` |
| `--link` / `--focus` | `#1f4570` | `#9cc4ef` |
| `--ok-fg` / `--ok-bg` / `--ok-bar` | `#1f5c34` / `#e0eddd` / `#3f8a57` | `#9bd6ae` / `#16301f` / `#57b378` |
| `--bad-fg` / `--bad-bg` / `--bad-bar` | `#8f2018` / `#f5dedb` / `#b8372c` | `#f0a9a1` / `#35191a` / `#e0675a` |
| `--warn-fg` / `--warn-bg` / `--warn-bar` | `#7a4d00` / `#f6ead0` / `#b9801f` | `#e8c07a` / `#33260f` / `#d4a03f` |
| `--shadow-float` | `0 8px 24px rgba(31,27,22,.10)` | `0 8px 24px rgba(0,0,0,.45)` |

Origin tokens (semantic mapping is unchanged: cool = Internet Archive, warm = produced locally, neutral = local upload):

| Origin | Dark fg | Dark bg | Dark bar |
|---|---|---|---|
| `ia-item` | `#a9c8e8` | `#1b2b3b` | `#5a8fc4` |
| `ia-wayback` | `#93d3cd` | `#14302e` | `#3fb3ab` |
| `crawl` | `#e3b978` | `#322512` | `#cf9b3a` |
| `warc` | `#c3cf8f` | `#262b16` | `#98a84a` |
| `git` | `#eda285` | `#36201a` | `#e0713f` |
| `torrent` | `#b9c4d6` | `#232a33` | `#6f86a8` |
| `upload` | `#d6cec2` | `#2a2723` | `#968d80` |

(`torrent` is a new origin added in §10 and is not yet in `mockups/design-system.css`; the mockups must gain it in both themes.)

#### 2.5.3 Rules that keep dark mode honest

- **Archived content is never re-themed.** The replay iframe, PDF pages, images, audio/video, and raw downloads render exactly as archived. Only our chrome changes. Never invert images. Never apply a filter to archived HTML.
- **PDF viewer:** page area sits on `--paper-2`; the document keeps its own colours. No automatic "dark PDF" inversion (offer it later as an explicit per-item toggle, default off).
- **Thumbnails we generate** use tokens; thumbnails from the artefact do not.
- **Status is never colour-only.** `verified` / `mismatch` / `not published` keep their text labels; dark mode must not collapse the distinction.
- **Charts and meters** (capture histogram, tier watermarks, piece map) read `--*-bar` tokens. A meter that only works on light paper is a bug.
- **No glow, no bloom, no glass.** Dark surfaces use borders and the paper ramp for depth, exactly like light.
- **Syntax highlighting:** pick a matched pair (`syntect`): light = a GitHub-ish theme, dark = a warm dark theme (e.g. `base16-eighties.dark` re-tinted to the paper ramp). Both must pass 4.5:1 on their code surface. No theme switching inside one page.
- **Token discipline test:** a CI check greps the stylesheet/templates for hex and `rgb()` outside the token blocks and fails the build.

#### 2.5.4 Contrast targets

- Body text ≥ 7:1 in dark (≥ 12:1 in light, as today).
- Secondary/muted text ≥ 4.5:1.
- Link text ≥ 4.5:1 against both `--paper-0` and `--paper-1`.
- Origin pill text ≥ 4.5:1 against its own pill background, in both themes.
- Focus ring ≥ 3:1 against both adjacent surfaces.
- Verification: a token-pair contrast test runs in CI; screenshot review of every screen in both themes in Phase 3/4 of the UI work.

#### 2.5.5 Scope for the mockups

The mockups implement both themes: dark token block, sun/moon toggle with system default, `data-theme` handling, the `torrent` origin, and dark coverage of every screen. Everything else in this section is binding on the implementation, not on the mockup.

---

## 3. Architecture

### 3.1 Process model

```
┌────────────────────────────────────────────────────────────────┐
│ localwayback (single binary)                                    │
│                                                                 │
│  ┌───────────┐  ┌────────────┐  ┌──────────┐  ┌──────────────┐ │
│  │ HTTP/API  │  │ Job runner │  │ Scheduler│  │ CLI (clap)   │ │
│  │ (axum)    │  │ (N workers)│  │ (cron)   │  │ subcommands  │ │
│  └─────┬─────┘  └─────┬──────┘  └────┬─────┘  └──────┬───────┘ │
│        └──────────────┴──────────────┴───────────────┘         │
│                          │                                     │
│  ┌───────────────────────┴───────────────────────────────┐     │
│  │ archive-core: repos, policy, job queue, events        │     │
│  └───────┬───────────────────┬───────────────────┬───────┘     │
│          │                   │                   │             │
│   ┌──────┴──────┐    ┌───────┴───────┐   ┌───────┴────────┐    │
│   │storage-tiers│    │ previewers /  │   │ ingestors      │    │
│   │ backends    │    │ extractors    │   │ IA/web/git/    │    │
│   └─────────────┘    └───────────────┘   │ torrent/DHT    │    │
│                                          └────────────────┘    │
└────────────────────────────────────────────────────────────────┘
        │                    │                        │
   SQLite/Postgres     local disk / NAS / S3     out-of-process sidecars
   blob data           (tiered replicas)         (ffmpeg, tesseract, whisper)
```

- **Single binary, single command** (`localwayback serve`) runs HTTP + N job workers + scheduler. `--role=web|worker|all` allows splitting later.
- **Sidecars for heavy/untrusted work** (media probe/transcode for thumbnails, OCR, PDF text, transcription). Invoked as subprocesses with timeouts, resource limits, and no network. Optional at build time via Cargo features; degrade gracefully when absent.
- **SQLite by default** (WAL, `busy_timeout`, single-writer discipline through the job queue). Postgres supported behind a `postgres` feature using `sqlx` and identical migrations authored for portability.

### 3.2 Job system

- Durable queue in DB (`jobs` table). Workers `SELECT ... FOR UPDATE SKIP LOCKED` (Postgres) or `BEGIN IMMEDIATE` claim (SQLite).
- Each job kind has a handler trait impl: `async fn run(&self, ctx: &Ctx, job: Job) -> JobOutcome`.
- Outcomes: `Success`, `Retry { after }`, `Fail { permanent }`, `Cancelled`. Exponential backoff with jitter; `max_attempts`; dead-letter view in admin.
- Idempotency: handlers must be safe to re-run (content addressing makes this natural).
- Progress reporting: `progress_json` updated with throttled writes (≤1/s) and pushed to UI via SSE.
- Cancellation: cooperative token checked at await points and passed to HTTP clients/subprocesses.
- Concurrency limits per kind (e.g., max 4 IA download jobs, 1 git mirror per source, 2 scrub jobs).

### 3.3 Event bus

In-process `tokio::broadcast` for UI live updates (job progress, ingest counts, integrity alarms). No external broker. Admin UI subscribes via SSE.

---

## 4. Repository layout

```
LocalWayback/
├── Cargo.toml                     # workspace
├── rust-toolchain.toml
├── PLAN.md                        # this file
├── CHANGELOG.md
├── docs/
│   ├── DECISIONS.md               # ADR-lite log
│   ├── FORMATS.md                 # on-disk layout guarantees
│   └── OPERATIONS.md              # backup/restore/runbook
├── config.example.toml
├── crates/
│   ├── core/          # domain types, DB, repos, policy, jobs, events, errors
│   ├── storage/       # StorageBackend trait, local/s3/sftp/webdav, router, tiering, fixity
│   ├── warc/          # WARC read/write, CDX parse, URL canonicalisation, replay rewriter
│   ├── ingest/        # IngestSource trait: ia, web-crawl, git, torrent, dht, folder-watch, direct upload
│   ├── preview/       # Previewer + TextExtractor + MetadataExtractor registries, sidecar drivers
│   ├── server/        # axum app, API v1, UI, admin, auth, SSE, static assets
│   ├── cli/           # clap: serve, migrate, import, verify, export, user, gc, doctor
│   └── testing/       # test fixtures, fake backends, IA/git mock servers
├── migrations/        # sqlx migrations, SQLite+Postgres compatible
├── static/            # css, minimal js, icons (no node build step in v1)
└── templates/         # askama templates (or maud if askama is heavy)
```

Dependency direction: `server → ingest → warc → storage → core`. `preview → storage → core`. Nothing depends on `server`.

### Intended crates (verify before use)

`tokio`, `axum`, `tower`, `tower-http`, `hyper`, `serde`, `serde_json`, `toml`, `config`, `tracing`, `tracing-subscriber`, `sqlx` (sqlite/postgres/macros/migrate), `ulid`, `time`, `blake3`, `sha2`, `hex`, `bytes`, `futures`, `tokio-util`, `async-trait`, `thiserror`, `anyhow` (CLI only), `clap`, `object_store`, `aws-sdk-s3` (optional), `reqwest` (rustls, no openssl), `governor`, `infer`, `mime_guess`, `image`, `zip`, `tar`, `flate2`, `warc` (or own impl; see §8.1), `gix` or `git2` (git), `octocrab` (GitHub API), `argon2`, `cookie`/`tower-sessions`, `rust-embed`, `askama`, `utoipa`, `utoipa-swagger-ui`, `metrics` + `metrics-exporter-prometheus`, `moka`, `reed-solomon-erasure`, `tempfile`, `nix` (unix resource limits), `rmp-serde` (optional for cache), `quick-xml` (OAI-PMH/Atom export), `clap_complete`, `bendy` or own bencode (torrent), `librqbit` (optional, feature `torrent-download`), `sha1` + `sha-1` (piece/infohash verification), `crc32fast` (IA checksums).

---

## 5. Data model

Storage rules: all timestamps UTC; IDs are ULIDs (sortable, URL-safe); every destructive/administrative action appends to `audit_log`; all tables carry `created_at`/`updated_at`.

Torrent and DHT tables are specified alongside their subsystem in **§10.2** rather than here, so the torrent design stays self-contained; they obey the same conventions.

### 5.1 Blobs & replicas

```sql
blobs(
  blake3_hex TEXT PRIMARY KEY,      -- 64 hex chars, content identity
  sha256_hex TEXT NOT NULL,
  size_bytes INTEGER NOT NULL,
  mime TEXT,                         -- sniffed, best-effort
  media_kind TEXT NOT NULL,          -- image|video|audio|document|text|code|archive|warc|webpage|dataset|software|other
  format_id TEXT,                    -- optional PRONOM-ish id from format registry
  created_at, last_accessed_at,
  refcount_derived INTEGER DEFAULT 0 -- for derivative/GC decisions
)

storage_tiers(
  name TEXT PRIMARY KEY,             -- nvme-hot, nas-warm, s3-cold
  backend_type TEXT NOT NULL,        -- local|s3|sftp|webdav
  role TEXT NOT NULL,                -- hot|warm|cold|archive
  priority INTEGER NOT NULL,         -- read preference, lower = preferred
  writable BOOLEAN, readable BOOLEAN,
  high_watermark_pct INTEGER, low_watermark_pct INTEGER,
  max_bytes INTEGER,
  config_json TEXT NOT NULL          -- backend-specific (root path, bucket, endpoint...)
)

blob_replicas(
  blob_hash TEXT NOT NULL REFERENCES blobs(blake3_hex),
  tier TEXT NOT NULL REFERENCES storage_tiers(name),
  backend_key TEXT NOT NULL,         -- sharded key / object key
  state TEXT NOT NULL,               -- pending|writing|present|verifying|evicting|corrupt|missing
  verified_at, checksum_ok, error_count INTEGER DEFAULT 0, last_error TEXT,
  bytes_on_disk INTEGER,
  PRIMARY KEY (blob_hash, tier)
)

blob_parity(                          -- optional parity shards for critical blobs (§6.4)
  blob_hash TEXT, shard_index INTEGER, parity_blob_hash TEXT,
  PRIMARY KEY (blob_hash, shard_index)
)
```

### 5.2 Archive items

```sql
items(
  id TEXT PRIMARY KEY,               -- ULID
  title TEXT NOT NULL,
  description TEXT,
  original_filename TEXT,
  primary_blob_hash TEXT REFERENCES blobs(blake3_hex),
  media_kind TEXT, mime TEXT,
  source_type TEXT NOT NULL,         -- upload|ia_item|ia_web|git_repo|git_issue|web_capture|folder_import|manual
  origin TEXT NOT NULL,              -- upload|folder_import|ia_item|ia_wayback|ia_cdx|crawl|warc_import|git|manual (§2.4)
  origin_verified TEXT NOT NULL DEFAULT 'not_checked', -- verified|mismatch|not_published|not_checked
  source_ref TEXT,                   -- IA identifier, URL, repo URL, issue URL
  provenance_json TEXT,              -- who/what/when/how, tool versions, upstream URLs, crawl metadata
  metadata_json TEXT,                -- format-specific structured metadata
  visibility TEXT NOT NULL DEFAULT 'public', -- public|unlisted|private
  embargo_until TIMESTAMP,
  pinned BOOLEAN DEFAULT 0,          -- excluded from eviction/GC
  version_of TEXT,                   -- item id: this item is a later version/snapshot
  created_at, updated_at,
  deleted_at                         -- soft delete / tombstone
)

origin_checks(                        -- upstream fixity claims vs. what we received
  id INTEGER PRIMARY KEY, item_id TEXT NOT NULL,
  algorithm TEXT NOT NULL,            -- md5|sha1|crc32|sha256 (as published upstream)
  expected TEXT, actual TEXT,
  verdict TEXT NOT NULL,              -- verified|mismatch|missing_upstream
  source_url TEXT, checked_at,
  UNIQUE(item_id, algorithm)
)

item_derivatives(                    -- regenerable, NOT archived (thumbnails, extracted text)
  item_id TEXT, kind TEXT,           -- thumbnail|preview|text|transcript|tree
  blob_hash TEXT, params_json TEXT, created_at,
  PRIMARY KEY (item_id, kind, params_json)
)

collections(
  id TEXT PRIMARY KEY, parent_id TEXT REFERENCES collections(id),
  slug TEXT UNIQUE, name TEXT, description TEXT,
  default_tier TEXT, rules_json TEXT, visibility TEXT, created_at, updated_at
)

item_collections(item_id, collection_id, PRIMARY KEY(item_id, collection_id))

tags(id INTEGER PK, namespace TEXT, value TEXT, UNIQUE(namespace, value))  -- namespace='' for plain tags
item_tags(item_id, tag_id, PRIMARY KEY(item_id, tag_id))

saved_searches(id, name, query_json, owner_id, created_at)
```

### 5.3 Wayback

```sql
web_captures(
  id TEXT PRIMARY KEY,
  original_url TEXT NOT NULL,
  url_key TEXT NOT NULL,             -- canonical: SURT-ish sort key for range scans
  timestamp_14 TEXT NOT NULL,        -- YYYYMMDDhhmmss
  captured_at TIMESTAMP,
  status INTEGER, mime TEXT, digest TEXT,
  warc_item_id TEXT REFERENCES items(id),
  warc_blob_hash TEXT REFERENCES blobs(blake3_hex),
  warc_offset INTEGER, warc_length INTEGER,
  record_type TEXT,                  -- response|revisit|resource
  source_type TEXT,                  -- ia_cdx|local_warc|ia_snapshot|live_crawl
  provenance_json TEXT
)
CREATE UNIQUE INDEX ON web_captures(url_key, timestamp_14, digest);
CREATE INDEX ON web_captures(url_key, timestamp_14);

web_seeds(
  id TEXT PRIMARY KEY, name TEXT, kind TEXT,        -- url|sitemap|feed|ia_cdx|warc|manifest|local_list
  entry_json TEXT NOT NULL,                        -- {url|sitemap|feed|query|warc_item_id, file}
  scope_json TEXT NOT NULL,                        -- max_depth, max_pages, max_bytes, include/exclude, mime rules
  schedule_cron TEXT, enabled BOOLEAN, paused BOOLEAN,
  created_at, updated_at, last_run_at
)

crawl_runs(                                        -- one row per execution
  id TEXT PRIMARY KEY, seed_id TEXT, job_id TEXT,
  status TEXT,                                     -- queued|running|paused|done|aborted|failed
  started_at, finished_at,
  counters_json TEXT,                              -- fetched, ok, redirect, not_modified, 4xx, 5xx, errors,
                                                   -- bytes, new_captures, revisits, outlinks_queued
  stopped_reason TEXT                              -- budget_pages|budget_bytes|budget_time|kill_switch|
                                                   -- host_circuit|robots_blocked|error|cancelled|null
)

crawl_frontier(                                    -- durable, crash-resumable work list
  run_id TEXT NOT NULL, url TEXT NOT NULL, url_key TEXT NOT NULL,
  depth INTEGER NOT NULL, parent_url TEXT, priority INTEGER DEFAULT 0,
  state TEXT NOT NULL,                             -- queued|inflight|done|skipped|failed
  attempts INTEGER DEFAULT 0, last_error TEXT, scheduled_at, completed_at,
  PRIMARY KEY (run_id, url_key)
)
CREATE INDEX ON crawl_frontier(run_id, state, priority, depth);

crawl_hosts(
  host TEXT PRIMARY KEY, robots_json TEXT, robots_etag TEXT, robots_fetched_at,
  crawl_delay_ms INTEGER, last_contact_at, consecutive_failures INTEGER DEFAULT 0,
  circuit_open_until TIMESTAMP, blocklisted BOOLEAN DEFAULT 0,
  bytes_today INTEGER DEFAULT 0, day_key TEXT
)

crawl_url_state(                                   -- cross-run memory for revisits/traps
  url_key TEXT PRIMARY KEY, host TEXT, last_status INTEGER, last_capture_ts TEXT,
  last_etag TEXT, last_modified TEXT, content_digest TEXT,
  times_seen INTEGER DEFAULT 0, query_variants INTEGER DEFAULT 0, last_seen_at
)

crawl_redirects(run_id, from_url_key, to_url, status, ordinal INTEGER,
                PRIMARY KEY(run_id, from_url_key, ordinal))
```

### 5.4 Git archival

```sql
git_sources(
  id TEXT PRIMARY KEY, kind TEXT,     -- github|gitlab|forgejo|generic_git|local_path
  base_url TEXT, token_secret_ref TEXT,   -- reference into secrets store; never inline
  include_json TEXT,                  -- repos, orgs, users, patterns
  options_json TEXT,                  -- include_issues, include_prs, include_wiki, include_releases, include_lfs, mirror_refs
  enabled BOOLEAN, created_at, updated_at
)

git_repos(
  id TEXT PRIMARY KEY, source_id TEXT,
  owner TEXT, name TEXT, default_branch TEXT,
  upstream_url TEXT, mirrored_bare_key TEXT,   -- storage key of bare repo bundle/packfiles
  last_fetch_at, last_commit_sha, etag TEXT,
  stars INTEGER, forks INTEGER, license TEXT, description TEXT, archived BOOLEAN,
  visibility TEXT, UNIQUE(source_id, owner, name)
)

git_repo_snapshots(id, repo_id, taken_at, head_sha, refs_json, pack_blob_hashes_json, size_bytes)

git_threads(                          -- issues, PRs, discussions, wiki edits
  id TEXT PRIMARY KEY, repo_id TEXT,
  kind TEXT,                          -- issue|pull_request|discussion|release|wiki_page
  number INTEGER, external_id TEXT,
  title TEXT, body_md TEXT, body_html_snapshot TEXT,  -- render at capture time
  state TEXT, author TEXT, labels_json TEXT, milestone TEXT,
  created_at_upstream, updated_at_upstream, closed_at_upstream,
  snapshot_at TIMESTAMP,
  raw_json TEXT,                      -- full API payload for future-proofing
  UNIQUE(repo_id, kind, number)
)

git_thread_events(                    -- ordered timeline: comments, reviews, label changes, commits
  id, thread_id, kind, author, body_md, body_html_snapshot, meta_json,
  created_at_upstream, snapshot_at, ordinal INTEGER
)

git_thread_attachments(id, thread_id, event_id, filename, blob_hash, original_url)
```

### 5.5 Ops tables

```sql
jobs(id, kind, payload_json, status, priority, attempts, max_attempts,
     run_after, locked_by, locked_at, progress_json, last_error,
     parent_job_id, created_at, updated_at)

audit_log(id, actor, action, target_type, target_id, detail_json, ip, created_at)

users(id, username UNIQUE, password_hash, role,        -- admin|curator|uploader|viewer
      quota_bytes, used_bytes, totp_secret, disabled, created_at, last_login_at)
api_tokens(id, user_id, name, token_hash, scopes, expires_at, last_used_at, created_at)
sessions(id, user_id, token_hash, csrf, user_agent, ip, expires_at, created_at)

takedowns(id, target_type, target_id, requester, reason, status,   -- received|accepted|rejected|applied
          action_json, applied_at, created_at)                     -- action may tombstone payload, keep metadata

notifications(id, level, code, message, detail_json, acknowledged, created_at)
secrets(id, name UNIQUE, ciphertext, nonce, created_at)            -- encrypted with master key
schema_meta(key, value)                                            -- version, instance_id, first_started_at
```

### 5.6 Full-text search

- SQLite: `items_fts` (FTS5, `unicode61`), columns: `title, description, filename, tags, collection, text`; `web_captures_fts(url, title_text, content_text)`; `git_threads_fts(title, body, comments)`.
- Sync via triggers for cheap fields and application code for extracted text (large, batched).
- FTS is rebuildable from canonical data at any time (`localwayback reindex`). Never the only copy of anything.
- Postgres: `tsvector` + GIN equivalents behind the same repository methods.

---

## 6. Storage engine & tiering

### 6.1 Key layout

Content-addressed, sharded, extension-free:

```
<tier root>/blobs/ab/cd/abcdef...            # 128 primary shards (2 hex), 2 more for depth
<tier root>/tmp/<uuid>.part                  # staging, always same filesystem as target
<tier root>/trash/<date>/<key>               # soft delete, purged by GC after N days
```

`backend_key` is always `<shard>/<hash>` so it is derivable from the hash; DB stores it for auditability only.

### 6.2 `StorageBackend` trait

```rust
#[async_trait]
pub trait StorageBackend: Send + Sync {
    fn name(&self) -> &str;
    fn caps(&self) -> BackendCaps;                  // range_read, atomic_rename, list, latency_class, multipart

    async fn put_stream(&self, key: &str, rd: BlobReader, size_hint: Option<u64>) -> Result<PutReceipt>;
    async fn get_stream(&self, key: &str, range: Option<ByteRange>) -> Result<BlobReader>;
    async fn head(&self, key: &str) -> Result<Option<ObjectMeta>>;
    async fn delete(&self, key: &str) -> Result<()>;
    async fn list(&self, prefix: &str) -> Result<BoxStream<Result<ObjectMeta>>>;
}

pub struct PutReceipt { pub key: String, pub bytes: u64, pub blake3: String, pub sha256: String }
```

Rules:
- `put_stream` hashes while streaming (`blake3::Hasher` + `sha2::Sha256` in one pass) and returns digests. Callers must compare to the expected hash for replication/verify paths.
- No `Vec<u8>` of a whole blob anywhere. Everything is `AsyncRead`/`AsyncWrite`.
- Backends are constructed from `config_json` by `BackendFactory::build(&tier_config) -> Arc<dyn StorageBackend>`.

### 6.3 Implementations (v1)

1. **`LocalFsBackend`** — temp file in `<root>/tmp`, write, `sync_data`, `rename` into shard, `fsync` dir. Handles local NVMe/HDD and OS-mounted NAS (NFS/SMB). Detect `EXDEV` and fall back to copy-into-tmp-then-rename on the target fs.
2. **`S3Backend`** — `object_store` (S3/MinIO/Garage/R2/B2 via endpoint config). Multipart streaming put, range get, list. Retries and timeouts configured per tier.
3. **`SftpBackend`** / **`WebDavBackend`** — optional, behind features, for NAS without OS mounts. Implement only if time permits; otherwise documented extension stub with tests skipped.

Hard rule: **no backend may be required for the system to boot.** A tier that fails a health probe becomes `unhealthy`, its replicas are not selected for reads, and writes targeting it queue/retry rather than erroring the user request.

### 6.4 Placement, replication, eviction

Config declares tiers and a placement policy per source:

```toml
[[storage.tiers]]
name = "nvme-hot"
backend = "local"
role = "hot"
priority = 10
root = "/srv/archive/hot"
high_watermark_pct = 80
low_watermark_pct = 65

[[storage.tiers]]
name = "nas-warm"
backend = "local"
role = "warm"
priority = 50
root = "/mnt/nas/archive"

[[storage.tiers]]
name = "s3-cold"
backend = "s3"
role = "cold"
priority = 90
bucket = "localwayback"
endpoint = "https://s3.example.internal"

[storage.placement]
default = { write = ["nvme-hot"], replicate = ["nas-warm", "s3-cold"], mode = "hot_then_replicate" }
warc    = { write = ["nvme-hot"], replicate = ["s3-cold"], mode = "hot_then_replicate", dedupe_parity = true }
large   = { write = ["nas-warm"], replicate = ["s3-cold"], mode = "direct_to_tier", min_bytes = 268435456 }
```

Modes:
- `hot_then_replicate` (default) — commit to hot tier, enqueue `tier_replicate` jobs per target. User request returns once hot is durable.
- `simultaneous_fanout` — write targets concurrently; success requires all *required* targets (or configured quorum). Slower, for irreplaceable data.
- `direct_to_tier` — skip hot (bulk imports, huge files).

Read routing: select `present` replicas ordered by `tier.priority`, then `verified_at DESC`. Stream. On read error or integrity mismatch, mark replica `corrupt`, retry next replica, and enqueue a heal job. Never return truncated bytes as success — if the stream fails mid-body after headers are sent, abort the connection (clients see a broken transfer, not corrupt data).

Eviction (`low_watermark`):
1. Pick candidates: unpinned, ≥1 other `present` replica, oldest `last_accessed_at`.
2. Mark replica `evicting`, move key to `<root>/trash/<date>/`, mark `missing`, append audit.
3. GC job purges trash older than `retention_days` (default 14).

### 6.5 Integrity & fixity

- **Scrubber** (`scrub_blobs`): samples replicas (default 2% per day, configurable) and full-walks tiers on demand from admin. Recomputes BLAKE3, compares to `blobs.blake3_hex`, marks `corrupt`, heals from a healthy replica.
- **Reconciliation**: `localwayback doctor` compares DB replicas vs. backend listing per tier. Orphan files → quarantine (`/quarantine/`), unknown-but-valid files → importable. Missing files → `missing` state + alert.
- **PAR2-style parity** (optional, per-placement `dedupe_parity = true`): Reed–Solomon parity shards over chunks of critical blobs, stored as normal blobs. Repair uses surviving shards. Only enable for small/irreplaceable collections by default (CPU cost).
- **Manifests**: every item can export a BagIt bag with `manifest-sha256.txt` + `bag-info.txt` + `fetch.txt` where appropriate.
- **Format risk register**: a `format_id` lookup (extension + magic bytes; optional `siegfried` sidecar) and a static at-risk list (e.g., Flash, RealMedia, WordPerfect). Admin shows "at-risk items" count; export suggests format migration.

### 6.6 Deduplication

- Blob identity is content. Uploading the same file twice creates a second `items` row, one `blobs` row.
- Cross-tier dedupe: `tier_replicate` skips a target that already has a `present` replica.
- Related-item detection: same `blake3`, or same `sha256`, or same (lowercased) title + size. Shown on item page as "duplicates / versions".
- Reflink/CoW hint: `LocalFsBackend` attempts `FICLONE` on Linux when copying between directories on the same filesystem; falls back to copy.

---

## 7. Archive ingest pipeline

### 7.1 Upload protocol (browser & API)

1. `POST /api/v1/uploads` → `{upload_id, chunk_size, expires_at}`. Server records intent (size hint, filename, target collection) in `jobs`-adjacent `uploads` table (add table; not listed above for brevity: `uploads(id, user_id, filename, size_hint, received_bytes, state, temp_path, sha256_running, created_at)`).
2. `PATCH /api/v1/uploads/{id}` with `Content-Range` chunks → appended to `<data>/tmp/uploads/<id>.part`, hashing incremental (resume-safe: store hasher state via re-hash on resume, or require contiguous chunks — choose contiguous + reject gaps for v1).
3. `POST /api/v1/uploads/{id}/complete` → stream through placement, compute BLAKE3, create blob + item atomically (DB transaction), enqueue replication/preview jobs. Returns item id.
4. Small files (<8 MiB) may use `POST /api/v1/items` multipart directly.

Client-side hashing (`X-Content-Blake3`) is optional and verified, never trusted blindly.

### 7.2 Folder/URL import

- `localwayback import dir <path> --collection <slug> [--tags ...]` — walks, hashes, skips already-present blobs, preserves relative path as metadata, respects ignore files.
- `localwayback import url <url>` — one-off fetch through the polite crawler (respect robots, record provenance, write WARC when the content is HTML).
- Admin "drop zone": point at a mounted path, preview diff ("412 new, 88 duplicates, 3 too large"), then import.

### 7.3 Internet Archive ingestion

Client behaviours (all through `reqwest` with shared rate limiter + `User-Agent`):

| Task | Endpoint / method |
|---|---|
| Item metadata | `GET https://archive.org/metadata/{identifier}` |
| Item files | `GET https://archive.org/download/{identifier}/{file}` (streamed, resumable via `Range`) |
| Search | `GET https://archive.org/advancedsearch.php?q=...&fl[]=...&rows=...&page=...` (cursor is `page`; persist in job payload) |
| CDX query | `GET https://web.archive.org/cdx/search/cdx?url=...&from=...&to=...&matchType=...&filter=...&collapse=...&limit=...&output=json` |
| Capture fetch | `GET https://web.archive.org/web/{timestamp}id_/{url}` (raw payload) |
| Save Page Now | `POST https://web.archive.org/save` (optional, requires S3 keys; off by default) |

Ingest job kinds:

- `ia_item_ingest { identifier, file_filters, collection, tags }` — metadata → item(s) → per-file download jobs. Build one `items` row per selected file, plus a "collection wrapper" item holding the raw metadata JSON. Map `subject`, `creator`, `date`, `licenseurl`, `mediatype` into tags/facets. Store `provenance_json.ia = { identifier, server, dir, fetched_at, files: [...] }`.
- `ia_query_ingest { query, rows_per_page, max_items, filters }` — paginates search, enqueues `ia_item_ingest` children with dedupe by `source_ref`.
- `ia_cdx_ingest { url_pattern, from, to, match_type, collapse, max_captures }` — for each CDX row: download capture, write a local WARC record (or store payload blob directly with capture row pointing at it), insert `web_captures`.
- `ia_timemap_ingest` — same via `https://web.archive.org/web/timemap/link/...`.

Politeness rules (hard-coded defaults, configurable):
- Per-host: ≤2 concurrent, ≥1 req/s, jittered backoff on 429 (`Retry-After` honoured) and 5xx, max 5 retries, then `Retry` with long delay, then `Fail`.
- Identify with `LocalWayback/<version> (+<operator contact url>)`.
- Never re-download a file whose `(identifier, filename, sha1)` already exists (`source_ref` + checksum lookups).
- IA rate-limit errors surface in admin as "throttled" state, not as failures.

### 7.4 General `IngestSource` trait

```rust
#[async_trait]
pub trait IngestSource: Send + Sync {
    fn id(&self) -> &str;
    /// Cheap pre-flight: what would this do? (used by admin preview + CLI --dry-run)
    async fn plan(&self, req: &IngestRequest) -> Result<IngestPlan>;
    /// Enqueue work. Must be resumable and idempotent.
    async fn enqueue(&self, ctx: &Ctx, plan: IngestPlan) -> Result<Vec<JobId>>;
}
```

Implementations in v1: `IaSource`, `GitSource`, `CrawlSource` (seeds → `crawl_run`, §8.5), `DirSource`, `WarcFileSource`. Registration by `kind` string in config/UI.

---

## 8. Wayback engine

### 8.1 WARC handling

- Prefer the `warc` crate if it satisfies streaming read of `.warc.gz` with offsets; otherwise implement an in-house reader (header parsing is simple; the hard part is gzip member seeking — read sequentially and record offsets, never random-access a gzip WARC).
- Support `WARC/1.0` and `WARC/1.1`; record types `warcinfo`, `request`, `response`, `resource`, `metadata`, `revisit`, `conversion`.
- Import path: `.warc` / `.warc.gz` upload → store blob → job `warc_index` streams records, inserts `web_captures` with `warc_offset`/`warc_length`, and a `warcinfo`-derived item for provenance.
- Write path: crawler and IA-capture imports produce valid WARC/1.1 files with `warcinfo` + `request` + `response`, gzip member per record (so records stay independently recoverable), stored as normal blobs.
- Record replay reads by (blob, offset, length), decompresses one record, parses HTTP head/body.

### 8.2 URL canonicalisation (`url_key`)

- Lowercase scheme/host, strip default ports, strip fragment, normalise percent-encoding, sort query params *only* for lookup variants (store original separately), keep path case.
- `url_key` = SURT-like: `com,example)/path?query` — sortable, so nearest-timestamp lookup is a B-tree range scan on `(url_key, timestamp_14)`.
- Also store `original_url` verbatim. Lookup tries exact `url_key`, then http/https variant, then `www.` variant, then trailing-slash variant.

### 8.3 Resolution & replay

`GET /web/{ts}/{url}`:
1. Resolve: exact `(url_key, ts)` → else nearest ≤ ts → else nearest > ts (with `X-Archive-Nearest` header) → else 404 with "no captures" page listing available years.
2. Extract payload. Replay headers: original `Content-Type`, `Content-Length`, sanitised `Content-Encoding` (decoded on the fly), `Link: <...>; rel="original"`, `Memento-Datetime`, `X-Archive-*` metadata headers.
3. **HTML rewriting** (streaming, bounded memory; buffer only if `<base>` rewrite requires it — cap at e.g. 32 MiB, otherwise stream-rewrite):
   - `href`, `src`, `action`, `poster`, `srcset`, `data-src`, `<base href>`, inline `style="url(...)"`, and `<style>` blocks.
   - Rewrite *all* URLs (absolute and relative) to `/web/{ts}/...`; preserve `mailto:`, `javascript:`, `data:`, `tel:`.
   - Inject replay banner: shadow-DOM Web Component (`<lw-replay-bar>`) plus `<meta name="lw-capture" ...>`; banner offers timestamp switcher, original URL, "view raw".
   - Never inject into non-HTML.
4. **CSS rewriting**: `url(...)` and `@import`, resolved against the CSS's own URL, rewritten to absolute `/web/{ts}/<abs>`.
5. **JS**: untouched, but served with `Content-Security-Policy` and inside an iframe with `sandbox="allow-scripts allow-forms allow-same-origin allow-popups"` from the *outer* page. Raw access via `/web/{ts}id_/{url}` for debugging.
6. **Missing asset policy** (config): `offline` (default, 404 + "not archived" placeholder), `passthrough` (proxy live, opt-in, with warning header), `fallback_ia` (fetch from IA on demand and cache).
7. **Rewrites are not persisted** — computed per response, with a small in-memory cache keyed by `(capture_id, policy_version)`.

### 8.4 Interop

- **Memento**: `Accept-Datetime` or `Link` on the TimeGate; `/web/timemap/{url}` emits `application/link-format`; original-resource `Link` headers on replay.
- **CDX output** for our own index: `GET /api/v1/cdx?url=...&output=json|cdx` — enables pywb/tooling interop.
- **WARC export**: per-domain or per-collection export of synthesised WARCs.

### 8.5 Crawler

Purpose: fill gaps the Internet Archive missed, keep fresh snapshots of sites the operator cares about, and let a site owner archive their own site properly. Bounded, polite, single-operator scale — **not** a search engine and not an IA-scale harvester.

Module: `crates/ingest/src/crawl/`. Job kinds: `crawl_run`, `crawl_seed_expand`, `crawl_robots_refresh`. It reuses the shared politeness limiter, `StorageRouter`, WARC writer, and `web_captures` index from §8.

#### 8.5.1 Seeds and scope

A seed is a typed entry point plus a scope policy. Kinds:

| Kind | Entry | Notes |
|---|---|---|
| `url` | one or more start URLs | BFS from links |
| `sitemap` | `sitemap.xml` / sitemap index | recurse index, bounded |
| `feed` | RSS 2.0 / Atom | entries + linked pages, `since` cursor |
| `ia_cdx` | CDX query | seeds frontier with *historically known* URLs, not just live links |
| `warc` | existing local WARC item | re-crawl every `WARC-Target-URI` |
| `manifest` | JSONL of URLs | deterministic bulk recapture |
| `local_list` | newline file on disk | operator-supplied |

`scope_json` fields:

```jsonc
{
  "match": "prefix",            // prefix|host|domain|regex
  "value": "https://example.org/docs/",
  "same_host": true,
  "include": ["*/docs/*", "*.example.org/*"],
  "exclude": ["*/logout*", "*?replytocom=*"],
  "max_depth": 6,
  "max_pages": 2000,
  "max_bytes": 5368709120,
  "max_duration_s": 3600,
  "accept_mime": ["text/html", "text/css", "application/javascript", "image/*", "font/*"],
  "deny_mime": ["video/*", "application/zip"],
  "max_object_bytes": 268435456,
  "respect_nofollow": true,
  "extract_assets": true,
  "revisit_min_interval_h": 168,
  "overwrite_policy": "revisit_if_unchanged"   // always|revisit_if_unchanged|skip_if_archived
}
```

Rules: `max_pages`/`max_bytes`/`max_duration` are hard stops (abort with `stopped_reason`, never silently truncate). `overwrite_policy = skip_if_archived` makes a seed idempotent for re-runs.

#### 8.5.2 Frontier & URL lifecycle

- Durable frontier in `crawl_frontier`, keyed `(run_id, url_key)`. `url_key` uses the same SURT-ish canonicalisation as replay (§8.2) so crawl and lookup agree.
- Canonicalisation on enqueue: lowercase host, strip fragment, strip default port, strip tracking params (`utm_*`, `fbclid`, `gclid`, `mc_cid`, `ref`, configurable list), collapse duplicate slashes, resolve `.`/`..`. Query param order is **preserved** for the stored URL but a sorted variant is used only for dedupe.
- Lifecycle: `queued → inflight → done | skipped | failed`. Priority = `(depth, -seed_weight, scheduled_at)`; depth-first-ish breadth within a host so a partial run is still coherent.
- Crash safety: `inflight` rows older than the fetch timeout are reset to `queued` on startup. A run is resumable to the URL.
- Long runs hold no long-lived lease: `crawl_run` processes a batch (default 50 URLs or 60 s), updates counters, then requeues itself. Cancel/pause therefore takes effect within one batch.
- Outlinks are only enqueued if they pass scope; each URL is enqueued at most once per run, and only re-fetched in a later run when the seed's `revisit_min_interval_h` has elapsed.

#### 8.5.3 Politeness and robots

- `robots.txt` fetched per host, cached in `crawl_hosts` (24 h TTL, stored ETag), parsed with longest-match `Allow`/`Disallow`, `Crawl-delay`, `Sitemap` directives. Honoured for `User-agent: *` and our token.
- robots fetch `5xx`/timeout → host deferred (not crawled), alert after 3 attempts. `404` → allow all.
- Per-host: token bucket, `crawl_delay_ms` = max(configured default 1000, `Crawl-delay`), 2 concurrent max, max bytes/day per host (config), optional crawl window (`"02:00-06:00"`, local time).
- Global: max 8 concurrent fetches, global rate ceiling, and the same shared limiter used by IA ingestion so the two never fight.
- Circuit breaker: 5 consecutive failures or 3 × `429` → host paused for 30 min (`circuit_open_until`), counter reset on success.
- `User-Agent: LocalWayback/<ver> (+<operator contact>)`; optional `From:` header. Never spoof a browser UA by default.

#### 8.5.4 Fetch layer

- `reqwest` (rustls, HTTP/2, pooled, per-host pool cap). Timeouts: connect 10 s, total 60 s, body idle 30 s. Response body capped by `max_object_bytes` and by remaining run byte budget.
- Redirects handled manually (≤ 5): each hop recorded in `crawl_redirects`, the 3xx response is captured as its own WARC response, and the final response is captured too.
- Encodings: advertise `gzip, br, deflate`; store the body **as received** plus `Content-Encoding` so the WARC is byte-faithful; decode only for extraction/indexing.
- Conditional GET: send `If-None-Match` / `If-Modified-Since` from `crawl_url_state`; on `304`, write a WARC `revisit` record referencing the previous capture and bump `last_capture_ts` — no payload stored.
- **SSRF protection:** resolve DNS once, reject any non-public address (loopback, RFC1918, link-local, CGNAT, multicast, `169.254.169.254`), pin the resolved IP for the connection while sending the original `Host` (defeats DNS rebinding), re-validate after each redirect. `allow_private_targets` exists only for explicitly operator-owned internal hosts.
- TLS verification always on; per-host `insecure_ok` override is admin-only and audited.
- Cookies: per-run jar only (some sites need it for session continuity), never reused across seeds. `Cookie`/`Authorization` headers are **redacted** from the recorded WARC request, with a `X-LW-Redacted: cookie,authorization` header noting the redaction.
- Optional per-seed auth (`basic`, `bearer`) for archiving private sites; credentials come from `secrets`, never from the seed payload.

#### 8.5.5 Capture output

- One WARC 1.1 file per run (or per `warc_max_bytes`, default 1 GiB, whichever first), gzip member per record:
  - `warcinfo` — run id, seed id, operator, software version, start time, scope hash.
  - `request` — method, URI, redacted headers.
  - `response` — status line, response headers, payload bytes verbatim.
  - `metadata` — fetch outcome, resolved IP, TLS fingerprint/version, timing, cache/revisit info.
- Required fields: `WARC-Target-URI`, `WARC-Date`, `WARC-Record-ID` (`urn:uuid`), `WARC-Block-Digest` + `WARC-Payload-Digest` (sha256/base32), `WARC-Warcinfo-ID`, and `WARC-Refers-To` on revisits.
- After the WARC closes: fsync → rename → store as a blob via the `warc` placement policy → `items` row (`source_type = web_capture`, title = seed name, `provenance_json.crawl = {run_id, seed_id, scope_hash, counters}`) → index records into `web_captures`.
- Also emit a per-run JSONL manifest (`url, status, mime, digest, size, outcome, timestamp`) as a small item: cheap provenance and easy export. This is what "what did I capture?" queries read.
- Do **not** duplicate payloads: replay reads records out of the WARC blob. Payload-as-blob storage is opt-in (`store_payload_blobs = false`) for people who want per-response dedupe across WARCs.

#### 8.5.6 Traps, quality and dedupe

- URL traps: cap URL length (2048), cap distinct query variants per path per host (`crawl_url_state.query_variants`, default 100), detect repeating path segments (`/a/a/a/a`), cap pages per host per run, and never follow calendar/permalink helpers that generate infinite sequences (`/2024/01` → `/2024/02` …) past `max_depth`.
- `rel="nofollow"` respected when `respect_nofollow`; `<meta name="robots" content="noindex,nofollow">` respected for link extraction (page still archived).
- Exact duplicate body → blob already exists, capture recorded, no extra bytes.
- Near-duplicate HTML (boilerplate-only change): compute a 64-bit simhash of extracted text; if Hamming distance ≤ 3 from the previous capture, mark the capture `low_delta` in metadata. Still archived (cheap, and diffing later needs it); derived text extraction is skipped.
- Quality flags per capture: `truncated` (body cap hit), `empty_body`, `error_page` (heuristic: status 200 but body matches 404/500 patterns and is <2 KiB), `soft_404`.
- Extraction limits: max outlinks parsed per page (default 5000), max CSS size for `url()` extraction, no JS execution ever.

#### 8.5.7 IA coexistence

- `crawl_seed_expand` can pre-fill the frontier from an IA CDX query (`kind = ia_cdx`) so the crawl covers URLs that are no longer linked anywhere.
- Optional `prefer_ia` mode: before fetching, check IA CDX for a capture newer than our latest; if found, import via `ia_cdx_ingest` instead of fetching. Off by default (adds IA calls; usually you crawl because IA is missing it).
- Post-run coverage report: local captures vs IA CDX counts for the seed's pattern, surfaced in admin as "gap report".

#### 8.5.8 Scheduling, budgets, control

- `crawl_runs` records every execution with counters and `stopped_reason`.
- Cron per seed (`schedule_cron`), staggered, with `revisit_min_interval_h` preventing churn. Missed schedules coalesce (one catch-up run, not N).
- Global kill switch (`crawl_enabled`), per-seed pause, per-run cancel. All three take effect within one batch.
- Budgets enforced in the fetch loop: pages, bytes, duration, new blobs per run, per-host bytes/day. Hitting a budget is `aborted`, not `failed` — no alert spam.
- Concurrency: one active run per seed; N fetches per run; global cap shared with IA.

#### 8.5.9 Admin page (Crawler)

- Seeds table: kind, entry, scope summary, schedule, enabled/paused, last run, next run, pages/bytes captured, "Run now", "Dry run".
- Dry run output: URLs discoverable from the entry with current scope, estimated pages/bytes, robots verdict per host. Must not fetch pages (sitemap/feed/robots only).
- Live run view: current URL, counters, ETA, frontier size, per-host state (delay, failures, bytes today, circuit status), pause/cancel.
- Run history with per-run manifest download, WARC download, and "replay a capture from this run".
- Host table: robots summary, crawl delay, circuit breaker, blocklist toggle, manual delay override.
- Coverage/gap report vs IA; alerts for circuit trips, robots changes, and budget exhaustion.

#### 8.5.10 CLI

```
localwayback crawl add --seed https://example.org --match prefix \
  --max-pages 2000 --max-depth 6 --schedule "0 3 * * 0"
localwayback crawl run <seed-id> [--foreground] [--dry-run]
localwayback crawl status [--seed <id>]
localwayback crawl pause|resume <seed-id>
localwayback crawl export-warc <run-id> --out run.warc.gz
localwayback crawl list-urls <run-id> --state queued
```

#### 8.5.11 Failure behaviour

| Condition | Behaviour |
|---|---|
| DNS/TLS/connect failure | `failed` for that URL, `consecutive_failures++`, breaker after 5 |
| Timeout mid-body | truncate, mark `truncated`, keep partial record (still evidence), do not retry same run |
| 429 / 503 | honour `Retry-After`, requeue with delay, breaker after 3 |
| 4xx (other) | record capture, `done`, no retry |
| robots 5xx | defer host, retry in 30 min, alert after 3 |
| Disk full / tier down | pause run (`paused`), alert; resume after tier healthy |
| DB busy | retry claim with backoff; never drop frontier rows |
| Process kill | `inflight` reset to `queued` at startup; partial WARC in `tmp/` discarded and re-fetched |
| Budget exhausted | `aborted` with reason, schedule next run normally |

#### 8.5.12 Invariants

1. No URL is fetched twice in a run.
2. No completed WARC is lost: temp → fsync → rename → DB commit; orphans are adopted by `doctor`.
3. Kill switch, pause, and open circuits are checked before every single fetch.
4. robots.txt is never bypassed except for operator-allowlisted hosts, and that is audited.
5. Private/loopback targets are unreachable unless explicitly allowlisted.
6. A crawl never exceeds its declared scope: out-of-scope links are counted and dropped, not fetched.

---

## 9. Git & issue archival

Goal: preserve software history *and* its social context, in a form that still works if GitHub disappears.

### 9.1 Repository mirroring

- **Mechanism**: maintain a bare repo per mirrored repository, then snapshot it as a bundle.
  - `git clone --mirror <url> <data>/git/work/<id>.git` (via `gix` or shelling to `git`; prefer `git` binary for fidelity and speed — document the dependency; `gix` fallback optional).
  - Incremental: `git remote update --prune` + `git gc`.
  - Snapshot: `git bundle create <tmp>.bundle --all` → store bundle blob (content-addressed) + `git_repo_snapshots` row with head SHA and refs JSON.
  - Keep the working bare repo for fast incremental fetches; bundles are the durable, exportable artifact. Periodically prune snapshots per retention policy (keep first/last of each month + last N).
- **Storage**: bundles and packfiles go through the normal tiering path (`large` placement → warm/S3).
- **Refs**: all refs, including tags and non-default branches. Optional: PR refs on GitHub (`refs/pull/*`) — expensive; off by default, per-source flag.
- **LFS**: detect `.gitattributes` filter=lfs; download LFS objects via batch API (GitHub/GitLab) or `git lfs fetch --all` if `git-lfs` present. Store LFS objects as blobs keyed by their OID where possible.
- **Submodules**: record `.gitmodules`; optionally mirror submodule refs one level deep (flag).
- **Export**: `/git/{source}/{owner}/{repo}/download.bundle` and `localwayback export git <repo>` (bundle + metadata JSONL).

### 9.2 Issues / PRs / discussions / releases / wiki

- Per repository, per kind, fetch with ETag/`If-None-Match` and `since` where supported; store **raw JSON** (future-proof, allows re-render) **and** rendered Markdown HTML snapshot (because rendering rules change).
- Thread model: `git_threads` + ordered `git_thread_events` (comments, review comments, review approvals, label/assignee/milestone changes, commit pushes on a PR, cross-references).
- Attachments: download to blobs, point URL rewrites at local `/git/.../attachments/{id}`; keep original URL in metadata for provenance.
- Rendering: use a Markdown engine (`pulldown-cmark` + sanitizer such as `ammonia`) with GitHub-flavoured extensions (tables, task lists, autolinks). Rewrite issue refs `#123` to local links, strip/relocate external images per policy.
- Wiki: clone `<repo>.wiki.git` as a separate bare repo; render pages; keep history (wiki git history is the archive).
- Releases: metadata + assets (each asset a blob; `direct_to_tier` for big binaries).
- Search: all thread titles/bodies/comments into `git_threads_fts`; filter by state/labels/author/date/kind.

### 9.3 Providers

| Provider | Repo | Issues/PRs | Releases | Wiki | Auth |
|---|---|---|---|---|---|
| GitHub | `--mirror` | REST v3 / GraphQL | REST | `.wiki.git` | PAT (fine-grained, read-only) |
| GitLab | `--mirror` | REST v4 | REST | `.wiki.git` | PAT |
| Forgejo/Gitea | `--mirror` | REST | REST | `.wiki.git` | token |
| Generic | `--mirror` | — (no API) | — | `.wiki.git` if present | ssh key / https creds |

- `octocrab` for GitHub; plain `reqwest` + typed serde models for GitLab/Forgejo (keeps dependencies small).
- Rate limits: per-source token bucket; GraphQL preferred for GitHub to reduce calls; honour `X-RateLimit-Remaining` and sleep appropriately; expose remaining budget in admin.
- Tokens stored encrypted (`secrets` table, `XChaCha20-Poly1305` with master key from `LW_MASTER_KEY` or key file). Never logged; redacted from URLs and error strings.

### 9.4 Scheduling & resilience

- Default: daily per source, staggered by hash of repo id. Manual "Sync now" per repo and per source.
- `git_repo_sync` job: fetch → new commits? → snapshot → enqueue `git_thread_sync` children per enabled kind (bounded concurrency, e.g., 3).
- Backoff per repo on repeated failures; admin shows consecutive failure count and last error.
- **Deletion is a signal**: if a repo 404s or is force-pushed, record a `deleted_upstream` / `rewritten_history` event in `audit_log` and keep the mirror. Never auto-delete archived data. Same for issues/PRs that disappear upstream — keep last snapshot, mark `vanished_upstream`.

### 9.5 Browse UI

- Repo overview: description, license, stars at capture, snapshot list ("view as of <date>").
- Code browse at a snapshot: tree, file view with syntax highlighting, raw download, commits list, single-commit diff, blob history list (via `git log --follow` on demand).
- Issue/PR list with state/label filters; detail page with the full event timeline rendered chronologically, including review states and attachments.
- Release list with assets and checksums.
- Everything read from the bare repo/bundles on disk or directly from `git` subprocesses with short-lived caches; no reimplementation of git.

---

## 10. Torrent & DHT archival

Module: `crates/ingest/src/torrent/` (metadata, validation, HTTP/direct fetch) and `crates/ingest/src/dht/` (crawler). Job kinds: `torrent_ingest`, `torrent_enrich`, `torrent_fetch`, `torrent_verify`, `torrent_seed_policy`, `dht_crawl`, `dht_metadata_fetch`.

Why this exists: a large share of preserved material (and **every Internet Archive item**, which publishes `<identifier>_archive.torrent`) is distributed as torrents. Archiving only the `.torrent` file preserves the index but not the bytes; archiving only the bytes loses the distribution context (info hash, trackers, original layout). Do both, and let the resulting files live in the same archive as everything else.

### 10.1 Policy defaults (important)

- **Metadata-only by default.** A `.torrent`/magnet is parsed, validated, indexed, and its file list shown. Actual content download is opt-in per source/policy (`download = "metadata" | "files" | "all"`).
- **DHT is observation-only.** We participate in the DHT to *discover* info hashes and fetch metadata (BEP 9); we never download payloads from DHT discovery alone.
- **No content for blocklisted hashes.** A hash blocklist (configurable file, checked at ingest before any download) is mandatory before content retrieval is enabled at all.
- **Legal posture is the operator's.** The UI states what is archived and where it came from; `takedowns` applies to torrent content like any other item.
- **Never spoof or scrape private trackers.** Only public/allowlisted trackers; scrape requests are polite and rate-limited.

### 10.2 Data model

```sql
torrents(
  info_hash TEXT PRIMARY KEY,            -- v1: 40 hex; v2: 64 hex; hybrid keeps both columns
  info_hash_v2 TEXT,
  name TEXT, total_bytes INTEGER, piece_length INTEGER, file_count INTEGER,
  torrent_blob_hash TEXT REFERENCES blobs(blake3_hex),   -- the .torrent itself, content-addressed
  magnet TEXT,
  comment TEXT, created_by TEXT, creation_date TIMESTAMP,
  private BOOLEAN, is_hybrid BOOLEAN,
  state TEXT NOT NULL,                   -- discovered|metadata|indexed|partial|complete|blocked|failed
  download_policy TEXT NOT NULL DEFAULT 'metadata',
  source TEXT NOT NULL,                  -- ia_torrent|upload|magnet|dht|url
  source_ref TEXT,                       -- IA identifier, page URL, DHT node
  first_seen_at, last_seen_at, indexed_at,
  availability_pct REAL,                 -- share of pieces we hold (0..1)
  bytes_held INTEGER DEFAULT 0
)

torrent_files(
  info_hash TEXT, idx INTEGER,
  path TEXT NOT NULL,                    -- sanitised relative path
  size_bytes INTEGER NOT NULL,
  blob_hash TEXT REFERENCES blobs(blake3_hex),   -- set once fetched/verified
  state TEXT,                            -- missing|fetching|present|skipped|blocked
  PRIMARY KEY(info_hash, idx)
)

torrent_trackers(info_hash, url, tier INTEGER, kind TEXT, PRIMARY KEY(info_hash, url))
torrent_webseeds(info_hash, url)                       -- BEP 19 / BEP 17 HTTP sources
torrent_peers(info_hash, addr, client, first_seen_at, last_seen_at,
               downloaded INTEGER, left INTEGER, PRIMARY KEY(info_hash, addr))
torrent_sources(
  id TEXT PRIMARY KEY, kind TEXT,        -- magnet|torrent_file|ia_item|directory|url
  value TEXT, policy TEXT, include_json TEXT, enabled BOOLEAN, created_at, last_run_at
)

dht_nodes(id TEXT PRIMARY KEY, addr TEXT, last_seen_at, failures INTEGER DEFAULT 0,
          responded BOOLEAN, routing_bucket INTEGER)
dht_observations(
  info_hash TEXT, node_id TEXT, addr TEXT, kind TEXT,   -- announce_peer|get_peers|scrape
  seen_at TIMESTAMP, PRIMARY KEY(info_hash, seen_at, addr)
)                                                      -- raw, retention-limited
dht_discoveries(                                        -- rolled up, kept forever
  info_hash TEXT PRIMARY KEY, first_seen_at, last_seen_at,
  observations INTEGER DEFAULT 0, metadata_state TEXT,   -- pending|fetched|failed|blocked
  attempts INTEGER DEFAULT 0, last_error TEXT
)
dht_runs(id, started_at, finished_at, counters_json, stopped_reason)
dht_blocklist(sha1_hex TEXT PRIMARY KEY, reason TEXT, added_at, source TEXT)
```

### 10.3 Ingest paths

| Path | Mechanism |
|---|---|
| `.torrent` upload / file in an uploaded folder | bencode parse → validate → `torrents` row; the file itself becomes an item (`application/x-bittorrent`, origin `upload`) |
| Magnet URI | parse `xt=urn:btih:`/`btmh:`, `dn`, `tr`, `ws`, `xl`; metadata-only until resolved |
| IA item | when ingesting an IA item, optionally also fetch `https://archive.org/download/<id>/<id>_archive.torrent` (origin `ia_item`, `torrent.source = ia_torrent`); reuses the same file list as the IA download plan, so blobs dedupe |
| Page containing a torrent/magnet link | crawler hook: `Content-Type: application/x-bittorrent` or `magnet:` links captured as torrent ingest jobs (opt-in) |
| DHT discovery | `dht_discoveries` → `torrent_enrich` fetches metadata via BEP 9 |
| Directory of .torrents | `localwayback import torrents <dir>` |

Validation (reject with a recorded reason, never panic): bencode depth/size limits (≤ 64 MiB, depth ≤ 32), info dict present, `piece length` power of two in `[16 KiB, 64 MiB]`, `pieces` length multiple of 20 matching piece count, total size within `max_torrent_bytes` (default 4 TiB), file count ≤ 100k, path sanitisation (no `..`, no absolute, no NUL, no leading `/`, collapse duplicates, reject Windows device names), duplicate `info_hash` merges sources rather than re-downloading.

### 10.4 Content retrieval

Two independent mechanisms, both writing into the normal blob store so archived torrent content **is ordinary archived content**:

1. **BitTorrent via `librqbit`** (feature `torrent-download`):
   - `torrent_fetch` job: add magnet/torrent, wait for metadata, select only the files allowed by policy (`include` globs, size cap, `max_files`), download, verify pieces (SHA-1 per v1 piece; SHA-256 tree leaves for v2), then stream each completed file into `StorageRouter` exactly like an upload.
   - Per-torrent caps: `max_download_bytes`, `max_ratio`, peer limit, listen port range, upload rate limit (0 by default — seed back is opt-in).
   - Partial success is normal: files land as `present` as they complete; `torrents.state = partial` until all selected files are done.
   - Pause/resume/cancel via job control; a fetch job never blocks a worker for hours — it holds a handle and ticks, re-enqueueing itself.
2. **Direct HTTP** (`torrent_fetch_direct`), for when peers are gone but the bytes are still served somewhere:
   - BEP 19 `ws` / BEP 17 web seeds: fetch byte ranges for the pieces we need from the web seed URL, verify against `pieces`, then assemble files.
   - Explicit per-file HTTP URLs in `torrent_sources.include_json` (`{"files": [{"idx": 3, "url": "..."}]}`) for mirrors, IA's own file endpoints, or an operator's object store.
   - Same politeness limiter and SSRF guard as the crawler; `Range` requests required, retries with backoff, no whole-file buffering.

Because both paths end in `blobs` + `items` (+ `torrent_files.blob_hash`), a file fetched by torrent and the same file downloaded from IA **dedupe to one blob**. `torrent_files.blob_hash` is the join that makes that visible.

**Direct download of archived torrent content (required):** once a file has `state = present`, it is a normal archive item — browsable in the files section, streamed over `Range`, covered by previews and FTS, and included in exports. Torrent provenance shows as an origin (`torrent`) plus a link to the torrent page, but nothing about it is gated behind a BitTorrent client. The torrent page lists files with per-file "download" links that point at the ordinary `/api/v1/items/{id}/raw` route.

### 10.5 Serving, seeding and distribution

- **Seed back** is opt-in (`seed_policy = "off" | "allowlist" | "all"`), with global upload bandwidth cap, ratio cap, and a schedule window. Seeding only ever serves blobs already `present`.
- **Torrent export:** any item, collection, or crawl run can be packaged as a `.torrent` (generated piece hashes, our tracker-less magnet with `ws` pointing at `/torrents/{infohash}`). Useful for handing a collection to others without rsync.
- **BEP 19 HTTP seeding endpoint** (`/torrents/{infohash}?file=<idx>`): implements the `X-WebSeed` convention (range requests for arbitrary piece offsets) so a swarm can bootstrap from the archive. Read-only, no auth for public items, rate-limited.
- **Tracker:** do not run one in v1. Optional private tracker (opentracker-style) is out of scope; document why (abuse surface, operator liability).

### 10.6 DHT crawler (bitmagnet-style)

Goal: passively discover info hashes on the public BitTorrent DHT, fetch their metadata, and index the resulting file lists so the operator can decide what to archive. Bounded and polite by design.

- **Node bootstrap:** configurable bootstrap list (router.bittorrent.com, dht.transmissionbt.com, …), own node id persisted in `schema_meta`, routing table in `dht_nodes` (not in memory only) so restarts don't lose the swarm view.
- **Crawl loop** (`dht_crawl`): maintain K closest nodes, issue `get_peers` with random-ish infohashes `find_node`-style, collect `announce_peer`/`get_peers` responses, harvest `info_hash`, store in `dht_observations`, roll up into `dht_discoveries`. Epoch every N minutes to refresh the node set.
- **Rate limits:** default `max_infohashes_per_hour = 20000`, `max_outstanding_queries = 256`, `query_timeout_ms = 2000`, per-node backoff. Configurable down to near-zero; the crawler is off by default.
- **Metadata fetch** (`dht_metadata_fetch`): for each new discovery, connect to observed peers, perform BEP 9 `ut_metadata` handshake, fetch info dict, validate (§10.3), create `torrents` row, mark `metadata_state = fetched`. Failure after N peer attempts → `failed`, retried later on new observations.
- **Filters at discovery time** (cheap, prevents junk): minimum/maximum total size, file-count cap, name pattern include/exclude, extension allow/deny, blocklist hash check. Rejected → `dht_discoveries.metadata_state = skipped` with reason, no torrent row.
- **Retention:** raw `dht_observations` rolled up daily and pruned after 30 days (configurable); `dht_discoveries` kept indefinitely (they are small and are the useful index).
- **Scale honesty:** v1 targets ~10–50k new hashes/day on a small VPS, not bitmagnet-scale millions. Document the knobs; do not promise more.
- **Never** fetch payloads from DHT discoveries; content download is always a separate, explicit `torrent_fetch` on an indexed torrent with `download_policy = files`.

### 10.7 Classification & safety

- Classify torrents by dominant extension/`media_kind` of their files (same detector as uploads), plus size bucket and name heuristics; expose as facets (`torrent:software`, `torrent:video`, `size:>10GiB`).
- **Blocklist enforcement:** a required hash list (SHA-1 infohash and/or per-file SHA-1) checked before metadata indexing for content and before any fetch. Matching torrents are recorded as `blocked` **without** file names or payload, so the operator can prove the check ran without retaining the material. Admin can import CSV blocklists.
- Known-malware/abuse guard: `torrent_sources` can restrict downloads to allowlisted infohashes, an allowlist of publishers, or "only torrents whose files already exist in the archive" (availability check) — the safest default for a public instance.
- `robots`/`noai` conventions do not apply to torrents; licences do. Store the `.torrent` comment/metadata and show it; do not infer a licence.

### 10.8 UI

- **Torrent page** `/torrents/{infohash}`: name, size, file count, info hash (v1/v2), magnet copy button, trackers, web seeds, availability %, our piece map (held/missing), peer list if fetching, `.torrent` download, "fetch files" control (policy-gated), "seed this" toggle (policy-gated).
- **Files list** links straight to normal item pages/downloads; a file we don't hold is shown greyed with "not archived" and an action to fetch it (if policy allows).
- **Torrent browse** `/torrents` with facets: source (`ia`, `dht`, `upload`), size, kind, state, availability. IA-derived torrents are cross-linked with their IA item.
- **Admin** — see §13.11.

### 10.9 Invariants

1. A `.torrent` is archived as a blob before any content fetch is attempted; the index survives even if the swarm dies.
2. No payload is fetched from a DHT discovery without an explicit per-torrent `download_policy` change (or an allowlist rule).
3. Blocklisted infohashes never produce file names, payloads, or previews.
4. Torrent content is ordinary archive content: if it is `present` it is previewable, searchable, and downloadable over HTTP.
5. Piece verification failure is never silently accepted; mismatched data is discarded, the file stays `missing`, and the failure is counted per peer.
6. All outbound peer/webseed traffic goes through the same politeness limiter, SSRF guard, and bandwidth accounting as the crawler.

---

## 11. Categorisation, metadata & search

- **Media kind detection**: magic bytes (`infer`) → declared MIME → extension (`mime_guess`) → fallback `other`. Store both sniffed MIME and claimed MIME.
- **Facets**: `namespace:value` tags, auto-derived where possible: `year:`, `decade:`, `lang:` (from metadata/HTML `lang`), `medium:`, `source:ia|git|upload|crawl`, `license:`, `repo:`, `domain:` (for web captures), `format:`.
- **Auto-rules** (`rules_json` on collections): match conditions (`source_type`, `mime` prefix, filename glob, size range, extracted-text regex) → actions (assign collection, tag, tier, visibility, embargo).
- **Metadata extraction**: EXIF (images), ID3/Vorbis/MP4 atoms (audio/video), PDF info + text, EPUB/OPF, Office document core properties, archive entry lists, HTML `<title>`/`<meta>`/OpenGraph, WARC target URI.
- **Text extraction** for FTS: PDF (`pdftotext` sidecar or `lopdf`), HTML→text (`scraper`/`html2text`), DOCX/ODT/EPUB (zip + XML), plain text/code, plus optional OCR/transcription sidecars.
- **Search UX**: single box; facets sidebar (kind, year, collection, tag, source, license, has-preview, size); sort by relevance/date/added/size; saved searches; RSS per search (token-gated for private).
- **Related items**: shared content hash, shared `source_ref` prefix, same title, near-duplicate images (perceptual hash, optional sidecar).

---

## 12. Previews & derivatives

Derivatives are **regenerable caches**, stored in a separate `derived` tier/local dir, never in the archive tier, always deletable.

| Kind | Preview | Notes |
|---|---|---|
| image | inline `<img>` + thumbnails (256/1024) | `image` crate; EXIF orientation applied; huge images downscaled; SVG sanitised (`usvg` optional) before inline serving |
| video | `<video>` with range streaming + poster from sidecar ffmpeg | HLS not required; direct `206` |
| audio | `<audio>` + waveform image (optional ffmpeg) | tags shown |
| pdf | `pdf.js` viewer (bundled static) + page-1 thumbnail | text extraction separately |
| text/code | syntax highlighted (`syntect` or `tree-sitter` via `two-face`) | truncate >2 MiB with link to raw |
| markdown | rendered + sanitised | same engine as git rendering |
| json/yaml/toml/csv | tree view / table view (client-side, size-capped) | parse server-side to validate |
| zip/tar/tar.gz/7z | entry tree, per-entry extract & preview | read central directory without full extraction; guard zip bombs (max ratio, max entries) |
| warc | capture list, target URLs, replay links | |
| html (single file) | sandboxed iframe via replay, rewritten | |
| epub | chapter list + text render | zip + OPF |
| font | specimen render (optional) | |
| fallback | icon + metadata + hex/text peek of first 4 KiB | always something |

Rules: previews run in `preview` workers with timeouts (10s default, 120s for video poster), memory caps, and a per-item error record so a poison file never retries forever. Range support is mandatory on `/api/v1/items/{id}/raw` and `/git/.../raw`.

---

## 13. Admin dashboard (`/admin`)

Design: server-rendered (askama) + HTMX for partial updates + SSE for live counters. No SPA build step.

### 13.1 Overview
- Service health, version, uptime, DB size, instance id.
- Storage: per-tier used/max, watermark bars, replica counts by state, growth rate (7/30d), top collections by bytes.
- Ingest: jobs queued/running/failed, throughput (items/h, bytes/h), IA throttle state, last crawler activity.
- Alerts: disk above watermark, tier unreachable, integrity failures, expiring tokens, failed backups, at-risk format count.

### 13.2 Storage & tiers
- Add/edit/disable tiers (validated: probe connect + write/read/delete a canary blob).
- Per-tier: replica counts, last scrub, corrupt/missing lists, "verify now", "rebalance", "evict to watermark".
- Placement policy editor with live "what would this do" simulation for a sample item.
- Per-blob inspector: hash, size, replicas with state/verified, download, repair, pin, delete (two-phase).
- Dedupe report (bytes saved), orphan/quarantine queue with import/delete actions.

### 13.3 Jobs
- Queue list with filters (kind/status/age), sortable, per-job detail with payload, attempts, error, progress, logs.
- Actions: retry, cancel, pause kind, boost priority, dead-letter purge.
- Concurrency limits per kind editable at runtime.

### 13.4 Ingest
- IA: run a search / paste identifiers / paste CDX query with dry-run preview (counts, estimated bytes), then enqueue. Job tree view (parent → children) with per-child status. Columns show origin (`IA · item` / `IA · wayback`) and verification verdict; a "fixity failures" list links to quarantined blobs.
- Crawler (§8.5.9): seed CRUD, schedule, dry run, live run view, per-host state, kill switch, gap report vs IA.
- Watched folders: configured paths, last scan, diff preview.
- Uploads in progress, failed uploads.
- Origin coverage widget: bytes and item counts per origin, filterable; unmapped/unknown origins flagged.

### 13.5 Wayback
- Captures count by domain, top domains, storage by source.
- URL inspector: paste URL → timeline of captures, "replay", "export WARC slice".
- Rewrite policy config (offline/passthrough/fallback), banner toggle.
- Crawl blocklist, robots cache inspector.

### 13.6 Git sources
- Source CRUD (kind, base URL, token, includes), connectivity test, rate-limit budget.
- Repo table: last fetch, head SHA, snapshot count, size, failures, "sync now".
- Issue/PR/attachment counts, backfill progress, vanished-upstream list.

### 13.7 Users, quotas, access
- User CRUD, roles (admin/curator/uploader/viewer), quota + usage, disable, force logout, API tokens.
- Per-collection visibility; share links (signed, expiring).
- Takedown queue: request → review → apply (tombstone payload, keep metadata, public notice) with audit trail.

### 13.8 Integrity & maintenance
- Run scrub (scope: tier/collection/sample), view results, one-click heal.
- `doctor` report: DB vs storage reconciliation, FTS consistency, migration status, orphan temp files, stuck jobs.
- Reindex FTS, rebuild derivative cache, verify all manifests.
- Vacuum/optimize DB (SQLite), analyze stats.

### 13.9 Backups
- Configure: DB snapshots (`VACUUM INTO` for SQLite), metadata export (JSONL + BagIt manifests), target tier/dir, schedule, retention.
- "Backup now", list backups with size/checksum/verify status, restore instructions, restore drill (verify a backup by reading N random blobs).
- Export presets: whole archive, one collection, one source (IA ident / git repo / domain), metadata-only.

### 13.10 Config & observability
- Config viewer with secrets redacted; validation; "apply" for runtime-safe keys (rate limits, watermark, preview toggles); restart required flagged clearly.
- Logs: ring buffer in memory + optional file; filter by level/module/job; download.
- Metrics page + `/metrics` Prometheus endpoint (counters, gauges, histograms: jobs, bytes, latency, replica states).
- Audit log viewer with filters and CSV export.
- Notification settings (webhook/email/ntfy) with test button.

### 13.11 Torrents & DHT (§10)
- Torrent index with filters: source (`ia`/`dht`/`upload`), state, size, kind, availability; per-row "fetch files", "re-seed", "block".
- Torrent detail: piece map (held/missing), per-file state, peers, trackers, webseeds, `.torrent` download, policy editor (`metadata`/`files`/`all`).
- DHT crawler panel: on/off, live infohash rate, node count, queue depth, metadata success/failure rate, discovery filters editor, retention settings.
- Blocklist management: import CSV, count by reason, matches in last 24 h, "verify blocklist applied" self-test.
- Bandwidth panel: peer up/down, webseed fetches, per-torrent caps, current seeding ratio.
- Storage impact: bytes held by torrent content vs. other origins; "torrents whose files already exist in the archive" availability report (dedupe wins).
- Logs: ring buffer in memory + optional file; filter by level/module/job; download.
- Metrics page + `/metrics` Prometheus endpoint (counters, gauges, histograms: jobs, bytes, latency, replica states).
- Audit log viewer with filters and CSV export.
- Notification settings (webhook/email/ntfy) with test button.

---

## 14. HTTP API & auth

- Convention: JSON in/out, `application/problem+json` errors (`type`, `title`, `status`, `detail`, `instance`), cursor pagination (`?cursor=&limit=`), `ETag`/`If-None-Match` on reads, `Idempotency-Key` on creates.
- Streaming: `Range` on raw/derived endpoints; `text/event-stream` for job progress (`/api/v1/jobs/{id}/events`) and admin counters.
- Endpoint groups: `auth`, `items`, `blobs`, `collections`, `tags`, `search`, `uploads`, `web` (cdx/timemap/replay), `git`, `ingest`, `jobs`, `storage`, `admin`, `export`, `health`.
- Auth: cookie sessions for UI (HttpOnly, SameSite=Lax, CSRF token), bearer tokens for API. Roles enforced by extractor middleware. Argon2id password hashing. Optional TOTP. Optional OIDC behind a feature flag.
- Public read access configurable per deployment (`public_read = true|false`) plus per-collection visibility.
- Rate limiting on auth endpoints and uploads; body size limits; timeouts; slow-loris protection via hyper/tower settings.

---

## 15. Operations, resilience & security

### 15.1 Data directory

```
$LW_DATA (default /var/lib/localwayback)
├── localwayback.db          # SQLite (+ -wal, -shm)
├── tmp/                     # staging; safe to clear when stopped
├── derived/                 # regenerable previews/thumbs
├── git/
│   ├── work/<repo-id>.git   # working bare mirrors
│   └── bundles/             # (mirrored into blobs; kept for fast restore)
├── quarantine/
├── logs/
└── backups/
```

Config lives at `/etc/localwayback/config.toml` (or `$LW_CONFIG`), secrets via env (`LW_MASTER_KEY`, `LW_DB_URL`).

### 15.2 Crash safety
- Every write path: temp → fsync → atomic rename → DB commit. If crash happens between rename and commit, `doctor` finds the orphan blob and adopts or quarantines it.
- DB: WAL mode, `synchronous=NORMAL` (documented tradeoff), `foreign_keys=ON`, `busy_timeout=5000`.
- Jobs are claimable with a lease (`locked_at` + heartbeat); crashed workers' jobs are reclaimed after lease expiry.
- Uploads and downloads resumable; crawler and IA jobs persist cursors in payload.

### 15.3 Backup & disaster recovery (documented in `docs/OPERATIONS.md`)
- Minimum viable backup: DB snapshot + all `present` replicas on a tier with `role = archive`. Because blobs are content-addressed and self-describing, a tier copy + DB is a full restore.
- Restore: new instance → `localwayback restore --db backup.db --tier-root /mnt/nas/archive` → `doctor --fix` → `reindex`.
- Tested restore drill in CI against a container with a small fixture archive.

### 15.4 Security
- Replay is sandboxed (iframe + CSP; strip `Set-Cookie` from archived responses; never serve archived HTML on the main origin).
- SSRF protection in crawler/importers (DNS resolve, block private ranges, block redirects into them, cap redirects).
- Zip-bomb and decompression-bomb guards on archive/preview/extraction paths (ratio + size + entry caps).
- Upload: size limits per user/role, MIME-agnostic storage, no execution, no path traversal in extracted names.
- Secrets: encrypted at rest; redacted in logs, errors, and admin UI; tokens never placed in job payloads (store `secret_ref`).
- Audit every destructive or privilege action.
- Legal hygiene: robots.txt respected, `User-Agent` identifies the operator, per-source opt-out/blocklist, takedown workflow, tombstone semantics (metadata retained, payload removed, notice recorded).
- Torrent/DHT: hash blocklist enforced before metadata is stored or payload fetched; no payload download from DHT discovery; peer/webseed sockets use the same SSRF and bandwidth guards; seeding off unless explicitly enabled.
- Supply chain: `cargo deny` (licenses + advisories), `cargo audit` in CI, pinned `Cargo.lock`, minimal features (`rustls` not openssl).

### 15.5 Observability
- `tracing` spans around HTTP, job runs, backend I/O; JSON logs optional.
- `/healthz` (liveness), `/readyz` (DB + at least one writable tier reachable), `/metrics` (Prometheus).
- Slow query log, job duration histograms, per-tier I/O latency and error rates.

---

## 16. Implementation phases

Each phase is a shippable increment with tests. Do not start a phase before the previous phase's done-criteria pass.

### Phase 0 — Skeleton (small)
- Workspace, crates, `cargo fmt/clippy`, CI stub, `config.example.toml`, `tracing`, error types, `localwayback --help`, `serve` returning a health page.
- **Done:** `cargo run -- serve` serves `/healthz`; `cargo test` green.

### Phase 1 — Core + storage backends
- Migrations for blobs/tiers/replicas/jobs/items/collections/tags/users (schema complete enough to avoid churn later).
- `StorageBackend` trait, `LocalFsBackend`, `S3Backend`; `BackendFactory`; canary probe.
- `StorageRouter`: put with hashing, get with range, replica bookkeeping, read failover.
- `tier_replicate` job; DB-backed job runner with lease/retry.
- **Done:** integration test writes a 64 MiB stream to two tiers concurrently, verifies digests, simulates one tier failing mid-read and confirms failover; job retries survive a process kill.

### Phase 2 — Archive ingest, tiers, integrity
- Chunked upload API + CLI `import dir|url`; MIME/kind detection; dedupe; items/collections/tags CRUD.
- Watermark eviction, trash + GC, age-based migration.
- Scrubber, `doctor` reconciliation, quarantine.
- **Done:** upload 100 files incl. duplicates; assert one blob per unique content, correct placement; force watermark overflow and observe eviction only of unpinned multi-replica blobs; corrupt a file on disk and observe detection + heal.

### Phase 3 — Search + previews + basic UI
- FTS5 sync + search API/UI with facets; item/collection pages; upload UI with progress.
- Origin badges + provenance panel from §2.4 on item cards and detail pages (data must be present from Phase 2 ingest, so surface it here).
- Previewers: image, audio, video (range), pdf, text/code, markdown, json/csv, zip/tar tree; derivative cache + worker with limits.
- **Done:** e2e browser-ish test (reqwest) over fixtures for each preview kind; range request returns `206` with correct `Content-Range`; every item fixture renders its origin badge and title-adjacent "Archived copy. Original: …" notice.

### Phase 4 — Admin dashboard
- All §13 pages that correspond to systems existing so far (overview, storage, jobs, items, users, audit, logs, metrics, doctor).
- SSE live counters; runtime toggles.
- **Done:** an operator can diagnose and repair a deliberately broken replica entirely from the UI.

### Phase 5 — WARC + Wayback
- WARC read/write (warc.gz), import job, `web_captures` index, URL canonicalisation.
- Replay with HTML/CSS rewriting, banner, sandbox, nearest-capture logic, Memento TimeMap/TimeGate, `/api/v1/cdx`.
- Capture timeline UI; URL inspector in admin.
- **Done:** import a real fixture WARC; replay a page and assert rewritten links point at `/web/...`; resolving a URL with only an older capture returns it with nearest headers; two zones (http/https, www) fall back correctly.

### Phase 6 — Internet Archive ingestion
- IA client (metadata/download/search/CDX), rate limiter, retries, resumability; `ia_item_ingest`, `ia_query_ingest`, `ia_cdx_ingest`, `ia_timemap_ingest`.
- Dry-run plan preview + job tree in admin.
- **Done:** against recorded fixtures (or live with tiny limits) ingest an IA item and a 5-capture CDX range; re-run to prove idempotency; kill mid-job and resume.

### Phase 7 — Crawler
- Seed kinds (url/sitemap/feed/ia_cdx/manifest), scope policy, durable frontier, URL canonicalisation + traps, robots cache, per-host limiter + circuit breaker, SSRF guards, conditional GET/revisits.
- WARC 1.1 writer with fsync/rename, per-run manifest, indexing into `web_captures`, scheduling/ budgets/ kill switch.
- Admin crawler page, dry run, host table, gap report; CLI `crawl *`.
- **Done:** crawl a local mock site (fixture server with sitemap, robots, redirect chains, 304s, duplicate pages); assert scope never exceeded, frontier resumes exactly after a kill, `robots.txt` disallow never fetched, self-signed/private targets blocked, and the resulting WARC replays correctly.

### Phase 8 — Torrent archival
- Bencode parser + validation, `.torrent`/magnet ingest, IA `_archive.torrent` integration, file-list UI, origin `torrent`.
- Direct HTTP / webseed fetching into `StorageRouter`; `librqbit` piece fetching behind `torrent-download`; per-file state; dedupe against existing blobs.
- Torrent page, `Range` download of archived files, `BEP 19` web-seed endpoint, optional seeding.
- **Done:** ingest a fixture `.torrent` and fetch one file via a local webseed server; assert piece hashes verified, blob deduped with the same file uploaded directly, file previews and downloads work over `Range`, and a piece-hash mismatch is rejected and counted.

### Phase 9 — DHT crawler
- Bootstrap/routing table in DB, `get_peers` sampling, observation rollup + retention, discovery filters, blocklist enforcement.
- BEP 9 metadata fetch → `torrents` rows; queue limits and rate caps.
- Admin DHT panel, run history, queue depths.
- **Done:** against a local DHT test network (two nodes in-process) discover an infohash, fetch its metadata, and index it; assert the hourly cap is honoured, blocklisted hashes produce no file names, and raw observations prune by retention.

### Phase 10 — Git archival
- `git_sources`/`git_repos`/`git_repo_snapshots`; bare mirror + bundle snapshot; incremental fetch; LFS (feature-flagged).
- Thread sync: issues, PRs (+reviews/comments), releases, wiki; markdown render at capture; attachments to blobs.
- Browse UI: repo tree/commits/diff at snapshot, issue/PR lists and timelines; search integration.
- **Done:** mirror a local fixture repo and a public small repo through a mock API server; assert bundle restore yields identical `git rev-parse --all` output; issue timeline renders comments, labels, and attachment; vanished issue keeps last snapshot.

### Phase 11 — Hardening & "great archive" pass
- Backups + restore drill, PAR2 parity for one collection, BagIt export, OAI-PMH/JSONL metadata export, saved searches + RSS, related items, at-risk format report, notifications, webhooks.
- Security pass: SSRF tests, zip bombs, replay sandbox checks, `cargo deny`.
- Performance pass: streaming memory ceilings (target <64 MiB RSS growth for a 10 GiB stream), DB indexes, query plans for search and replay.
- **Done:** documented runbook reproduces a full restore on a clean machine in CI; `cargo clippy -D warnings` and `cargo deny` clean.

---

## 17. Extensibility contracts

| Extension | Trait / hook | Where | Registration |
|---|---|---|---|
| Storage backend | `StorageBackend` | `storage` | `BackendFactory` by `backend_type` string |
| Ingest source | `IngestSource` | `ingest` | `IngestRegistry` by `kind` |
| Job kind | `JobHandler` | `core::jobs` | `JobRegistry` by `kind` |
| Metadata extractor | `MetadataExtractor` (`fn matches(&Sniffed) -> bool`) | `preview` | ordered registry, first match wins |
| Text extractor | `TextExtractor` → `String` for FTS | `preview` | ordered, size-capped |
| Previewer | `Previewer` (returns HTML fragment + assets) | `preview` | registry by `media_kind`/MIME glob |
| Placement/tier policy | `PolicyPredicate` + `PolicyAction` | `core::policy` | config `[[storage.placement.rules]]` and `collections.rules_json` |
| Auth provider | `AuthProvider` | `server` | feature flag `oidc` |
| Notifier | `Notifier` | `core` | config list |
| External tool | sidecar definition (`cmd`, `timeout`, `concurrency`, `feature`) | `preview::sidecar` | config `[[tools]]` |
| Crawler scope rule | `ScopeRule` (`matches(url, depth, ctx) -> bool`) | `ingest::crawl` | `scope_json` + registry for custom kinds |
| Crawler link extractor | `LinkExtractor` (html/css/sitemap/feed → URLs) | `ingest::crawl` | ordered registry by content type |
| Torrent fetcher | `TorrentFetcher` (`fetch(torrent, files) -> BoxStream<FileChunk>`) | `ingest::torrent` | feature + config (`librqbit`, `http`, `webseed`) |
| DHT discovery filter | `DiscoveryFilter` (size/name/ext/blocklist) | `ingest::dht` | ordered registry + config |

Rules: new trait impls must ship with at least one integration test; a new backend must pass the shared `backend_conformance_suite` in `crates/testing` (put/get/range/head/delete/list/verify/large-stream/interrupt).

---

## 18. Testing strategy

- **Unit**: URL canonicalisation, WARC header parsing, link rewriting (table-driven with nasty URLs: relative, protocol-relative, `//`, `../`, encoded, `<base>`, srcset, CSS escapes), placement policy, retry/backoff timings.
- **Integration**: temp-dir SQLite, `LocalFsBackend` ×2, optional MinIO container for S3 (skipped if absent), `mockito`/`wiremock` for IA and git APIs.
- **Conformance suite** for backends; **fault injection** wrappers that fail on the Nth chunk read/write.
- **Property tests** (`proptest`) for canonicalisation idempotency and hash/size accounting.
- **Fixtures**: small real `.warc.gz` (public domain capture), tiny zip/tar/pdf/png/mp4, a git repo bundle, IA metadata/CDX JSON snapshots, GitHub issue/PR JSON snapshots.
- **E2E**: scripted HTTP flows with `reqwest` against a booted server on an ephemeral port; browser smoke tests optional (`chromium` + `playwright-rs` only if cheap; otherwise manual checklist).
- **CI**: fmt, clippy `-D warnings`, test, `cargo deny`, restore drill, `cargo doc` warning-free.

---

## 19. Configuration reference (abridged)

```toml
[server]
bind = "0.0.0.0:8420"
base_url = "http://archive.local"
public_read = true
workers = 4
max_upload_bytes = 10737418240

[database]
url = "sqlite:///var/lib/localwayback/localwayback.db"
# url = "postgres://user:pass@host/localwayback"   # feature = postgres

[storage]
data_dir = "/var/lib/localwayback"
trash_retention_days = 14
verify_sample_pct_per_day = 2

[[storage.tiers]]
name = "nvme-hot"
backend = "local"
role = "hot"
priority = 10
root = "/srv/archive/hot"

[storage.placement]
default = { write = ["nvme-hot"], replicate = ["nas-warm"], mode = "hot_then_replicate" }

[ingest.ia]
enabled = true
user_agent = "LocalWayback/0.1 (+https://example.org/contact)"
max_concurrent = 2
min_interval_ms = 1000

[ingest.git]
enabled = true
work_dir = "/var/lib/localwayback/git/work"
git_binary = "git"

[ingest.crawl]
enabled = false
user_agent = "LocalWayback/0.1 (+https://example.org/contact)"
allow_private_targets = false          # only for operator-owned internal hosts
global_concurrency = 8
per_host_concurrency = 2
default_delay_ms = 1000
crawl_window = "02:00-06:00"           # empty = any time
max_object_bytes = 268435456
max_pages_per_run = 500
max_bytes_per_run = 2147483648
max_bytes_per_host_per_day = 1073741824
warc_max_bytes = 1073741824
robot_ttl_hours = 24
store_payload_blobs = false
prefer_ia = false                      # import from IA instead of fetching when IA is newer
tracking_params = ["utm_*", "fbclid", "gclid", "mc_cid", "ref"]

[ingest.torrent]
enabled = false
download_policy = "metadata"           # metadata|files|all
librqbit = true                        # feature torrent-download
listen_port_range = [51413, 51430]
max_download_bytes_per_torrent = 53687091200
max_files_per_torrent = 20000
include = []                           # globs; empty = all
exclude = ["*.exe", "*.scr"]
seed_policy = "off"                    # off|allowlist|all
seed_upload_rate_kib = 0
seed_max_ratio = 2.0
blocklist_file = "/etc/localwayback/blocklist.sha1"
webseed_fetch = true
direct_fetch = false

[ingest.dht]
enabled = false
bootstrap = ["router.bittorrent.com:6881", "dht.transmissionbt.com:6881"]
listen_port = 6881
max_infohashes_per_hour = 20000
max_outstanding_queries = 256
query_timeout_ms = 2000
metadata_peer_attempts = 8
min_size_bytes = 1048576
max_size_bytes = 1099511627776
observation_retention_days = 30

[replay]
missing_asset_policy = "offline"   # offline|passthrough|fallback_ia
banner = true

[preview]
enabled = true
max_inline_bytes = 2097152
ffmpeg = "ffmpeg"
pdftotext = "pdftotext"

[tools]
concurrency = 2

[auth]
session_days = 30
require_totp_for_admin = false

[backup]
enabled = true
target_tier = "nas-warm"
cron = "0 3 * * *"
keep = 14
```

Env overrides: `LW_CONFIG`, `LW_DATA`, `LW_DB_URL`, `LW_MASTER_KEY`, `LW_LOG`, `LW_BIND`.

---

## 20. Open decisions (resolve during implementation, log in `docs/DECISIONS.md`)

1. **`warc` crate vs in-house reader** — try the crate first; if streaming gzip + offsets are awkward, own the parser (≈400 lines).
2. **Askama vs Maud** for templates — pick whichever gives usable HTMX partials with least friction.
3. **Git engine** — shelling to `git` is acceptable and preferred for fidelity; `gix` only if no binary present.
4. **Postgres in v1 or v2** — schema must stay portable either way; ship `postgres` feature in Phase 8 if cheap.
5. **Server-side syntax highlighting vs client** — prefer server (`syntect`) for consistency, cache derivatives.
6. **Perceptual hashing / near-duplicate images** — Phase 11, sidecar-based, optional.
7. **`librqbit` vs external client (Transmission/qBittorrent RPC)** — embed `librqbit` first; the `TorrentFetcher` trait keeps the external option open.
8. **DHT scale target** — v1 aims at tens of thousands of hashes/day. If the operator wants bitmagnet scale, move observations to a dedicated store (Postgres partitioned table or ClickHouse) in a later change.
9. **Torrent content retention** — whether a public instance should ever fetch payloads is an operator decision; defaults keep it metadata-only, and the plan assumes that.
10. **Incoming torrents from the crawler** — capturing `magnet:`/`.torrent` links found while crawling is opt-in per seed; decide per deployment whether that noise is wanted.

---

## 21. Worker ground rules

1. Read this file completely before coding. Follow phase order.
2. Never buffer whole blobs in memory; if a code path needs it, redesign the path.
3. Every destructive operation: verify first, log to `audit_log`, make it recoverable (trash/quarantine).
4. No `unwrap()`/`expect()` in request, job, or storage paths (tests and startup config validation excepted).
5. All timeouts explicit; no indefinite network or subprocess waits.
6. Never log secrets, tokens, signed URLs, or full request bodies.
7. Run `cargo fmt`, `cargo clippy --all-targets -- -D warnings`, `cargo test` before every commit.
8. Update `CHANGELOG.md` and `docs/DECISIONS.md` when you deviate.
9. Keep the app runnable with zero optional sidecars and a single local tier. Everything else is an enhancement.
10. If a phase runs long, ship the phase's *done-criteria* and defer the rest into an explicit `TODO(phase-N)` note — never leave the tree broken.
