# Final UI confirmation and security audit, 2026-12-05

Scope: tree `fb85e14` plus the fixes in this commit. Everything below was **read and
probed against the existing debug binary**; the fixes themselves are source-only and
were not built by the auditor (cargo, clippy and tests are the orchestrator's job).

How it was run:

- The auditor had no interactive browser tool. Screenshots come from headless Firefox 158,
  window 1000 px wide (985 px content), 1500 px tall, `?theme=light|dark` to force the theme.
  Widths above 1000 px were not rendered.
- Instance W: copy of the binary, fresh data, auth off, `[parity] enabled = true`, seeded
  with real uploads (text, PNG, zip, `.swf`, `.wpd`, `.wmv`, random bytes), one collection,
  tags, a saved search and a user. Instance A: same binary, auth on, `public_read = true`,
  users `admin1` / `curator1` / `up1` / `up2` / `view1`, parity and crawl and torrents left at
  their defaults. The demo on `:8450` was only read (`/oai`, `/api/v1/*`), never written.
- Screenshots: `/tmp/opencode/final-shots/NN-<route>-<light|dark>.png` (68 files, 31 routes ×
  light and dark; two extra routes `/tags/x` and `/nope` are the 404 pages).
  Text dumps of every route: `/tmp/opencode/final/txt/`.

## Routes checked

`/`, `/search?q=nightowl`, `/items/<id>`, `/collections`, `/collections/zines`,
`/tags/year:1997`, `/web`, `/web/timemap/example.org`, `/git`, `/torrents`, `/export`, `/ingest`,
`/upload`, `/login`, `/preferences`, `/admin`, `/admin/users`, `/admin/audit`, `/admin/integrity`,
`/admin/at-risk`, `/admin/notifications`, `/admin/blobs`, `/admin/blobs/<hash>`, `/admin/crawl`,
`/admin/torrents`, `/admin/takedowns`, `/admin/backups`, `/admin/config`, `/admin/logs`, `/jobs`,
`/oai?verb=Identify`, `/setup/torrents`. A link crawl from the main pages followed 144 internal
URLs: no 404 and no dead link. The only non-200s were the raw/download of a blob whose files the
auditor deleted on purpose (503).

## UI result

No fixture, bogus or invented data was found on any route (`gratefuldead`, `18,402`, invented
repos, hashes, counts, thumbnails: none). Empty states are honest and say what is empty.
Findings, all fixed in this commit unless noted:

| ID | Sev | Route | Finding | Status |
|---|---|---|---|---|
| U-01 | medium | `/admin/blobs/<hash>` | Panel "Not implemented … parity controls are not implemented yet (Phase 5)" although parity exists. Release blocker copy. | fixed (panel removed) |
| U-02 | medium | `/admin/integrity` | The "Parity sets" panel was nested inside the "At-risk formats" card (missing `</section>`): no card border or heading rhythm in light or dark. | fixed |
| U-03 | medium | `/ingest` (torrents enabled) | The torrent panel carried non-functional Policy / Include (`*.iso,*.zip,*.txt`) / Max bytes (`50 GiB`) controls, unbalanced `</div>`s and "the hash blocklist is checked before anything is stored". Not visible while torrents are off, but visible after consent. | fixed (replaced by an honest CLI note) |
| U-04 | low | `/ingest` | "Folder on disk" panel rendered twice (same `id`). | fixed |
| U-05 | low | `/items/<id>` | Two panels called "Provenance" (the document and the origin sidebar). | fixed (main one is "Ingest record") |
| U-06 | low | `/upload` | "4194304 byte chunks". | fixed (4.0 MiB) |
| U-07 | low | `/admin/at-risk` | "format families 0 / in the register" read as an empty register. | fixed ("matched by stored items") |
| U-08 | low | admin form errors | Plain text, no chrome, no way back. | fixed (F-33) |
| U-09 | low | `/admin/users` banner | "…the table below … may be empty" shown even when users exist (auth off). Honest but noisy. | **fixed** — phrase removed |
| U-10 | info | logout form | The hidden `csrf_token` input is injected twice. Harmless. | **fixed** — template no longer hard-codes it; the injector adds exactly one |
| U-11 | info | `/admin/notifications` | Job-failure messages embed absolute temp and Nix store paths (`/tmp/…/derived/tmp/render-XXXX/input.bin`, `/nix/store/…-ffmpeg`). Admin-only, but the same text is the webhook payload. | **fixed** — `WebhookPayload` replaces absolute `/tmp`, `/nix/store`, `/home`, `/var`, `/mnt`, `/private`, `/Users`, `/run` paths in the message and detail with `[path]`; test `webhook_payload_drops_absolute_paths` |

Layout: no overflow, clipping or contrast failure at 985 px content width in either theme on
any route, including the new at-risk, notifications and parity panels and the git pages (the git
pages were empty-state only: no repository was mirrored, so releases and wiki rendering with data
was **not** exercised). Search page: the facet panel sits above the query box at this width, which
is intended by the responsive rules but looks odd; left alone.

## Flows exercised

| Flow | Result |
|---|---|
| Chunked upload | out-of-order 409, replayed chunk 409, complete 200; another user sees 404 |
| Duplicate upload | `deduplicated: true` |
| Range download | `bytes=0-9` 206, `-5` 206, past EOF 416, multi-range 416, full bytes equal, CSP `sandbox` and `X-LW-*` headers present |
| Export create/download, backup | exercised in the first audit; not repeated |
| Admin user create, token, force logout, last admin | create 201, raw token returned once (list and reload never show it), `read` token 403 on write and admin, force logout kills the session, last-admin demote/disable/delete 409 |
| Saved search + feed | create, cross-user 404 on delete/patch/feed, anonymous 401, feed 200 XML, revoke then 404, forged/short/traversal tokens 404, token absent from the server log |
| OAI | see security table |
| Notification mark read | page renders real rows (job failures), "Mark read" and "Mark all read" forms present |
| Parity (W, enabled) | create ready; verify; repair after losing 1 shard and the source (source restored, byte-identical); 3 losses refused with 409 and audited; disabled message verified on A and in the default config |
| Crawl dry-run (off) | `POST /admin/crawl/seeds/x/dry-run` 409, `/api/v1/admin/crawl` says `enabled: false`; no crawl or torrent job kinds exist after uploads |
| Torrents (off) | `/torrents` disabled page, `/api/v1/torrents*` and `/api/v1/admin/dht` 404 with the opt-in message, `/setup/torrents` consent page with the legal warning and two separate acknowledgements |

## Security result

No blocker. No high. Medium and lower:

| ID | Sev | Where | Finding | Status |
|---|---|---|---|---|
| N-01 | medium | `core::repos::parity::hash_referenced_elsewhere`, parity delete | Deleting a parity set released every shard blob that no *item, trash row or other set* used. A shard whose bytes equal a blob used only by a web capture, WARC import, git bundle or attachment, torrent file or derivative lost all replicas (data loss). | fixed: those tables are counted; test added |
| N-02 | medium | `/oai` | Always public, even with `auth.enabled = true` and `public_read = false`, so a private instance leaked item metadata. | fixed: `/oai` needs read access (`public_read` or a sign-in) |
| N-03 | medium | `/oai` XML | The escaper kept C0 control characters. One title or description containing U+0001 made every `ListRecords` page ill-formed XML (any curator could break all harvesters). Feeds already stripped them. | fixed; test added |
| N-04 | medium | `/metrics` | Public although README says it needs admin with auth on (the admin gate after the public allow-list was dead code). Leaks storage topology and job counts. | fixed (`Need::Admin`) |
| N-05 | low | `/oai` resumption token | Unsigned: a forged token could name any collection id (including a private one) or any prefix string. Items were still filtered by the public rule, so only membership could leak. | fixed: set must be a public collection, prefix must be a served format |
| N-06 | low | token responses | `POST …/tokens` JSON and the admin HTML page carrying a raw token had no `Cache-Control`. | fixed: `no-store` for signed-in JSON/HTML |
| N-07 | low | `/search/saved/{id}/feed` | The page's "Back" link was `/search?saved=ID&feed=<raw token>`, putting the secret into history and any same-origin Referer. | fixed |
| N-08 | low | `/admin/config` | `notifications.webhook_url` was shown with only userinfo and `token=` queries removed; Slack/Discord webhooks keep the secret in the path. | fixed: any `*webhook*` key is redacted; test added |
| N-09 | low | parity verify/repair | If a replica row said "present" but the file was gone, the first verify/repair returned 500 (the read failed mid-stream); a second call worked. | fixed: a failed read is a lost shard (or an unreadable source); test added |
| N-10 | low | `/oai` | `GET /oai?from=2026-12-04T10:00:00Z` was accepted but truncated to the day while `Identify` declares second granularity. | **fixed** — `from`/`until` take full RFC 3339 date-times and filter on exact `created_at` (`until` includes the whole named second); day-only values keep whole-day bounds; mixing the two is `badArgument`; datestamps are now emitted at second granularity. Test `from_and_until_accept_exact_date_times_and_day_only_values`. Datestamps are still `created_at` only (an edited item is not re-harvested): documented in D055, not changed. |
| N-11 | low | `/oai` Identify | `adminEmail` was synthesised as `admin@<host>`; `baseURL` followed `server.base_url` (default `127.0.0.1:8420`, wrong behind another bind). | **fixed** — `[oai] admin_email` (validated; empty omits the element, nothing is invented) and optional `[oai] base_url` override of `<server.base_url>/oai`; the bind/base_url caveat is in `config.example.toml`. Tests `identify_admin_email_comes_from_config_and_is_omitted_when_empty`, `identify_base_url_follows_the_oai_override_then_server_base_url`, `oai_config_defaults_omit_admin_email_and_validate_input`. |
| N-12 | low | parity | Shards are content addressed. A highly repetitive blob (zeros, a repeated pattern) produces identical shards; they collapse to one blob, so losing it loses several shards at once and a 2-parity set may not cover it. | **fixed** — create refuses a set whose shards are not distinct, with a clear message; test `repetitive_shards_are_refused_instead_of_collapsing` |
| N-13 | info | raw/download | If a replica row was present but the file missing, the response had `Content-Length` and then failed mid-body. | **fixed** — `StorageRouter::get` now heads and opens the first replica (size must equal the blob size) before returning; missing or short replicas are marked corrupt and skipped; if all are gone the request fails *before headers* with 410 (`ReplicaMissing`), 503 if a backend only failed transiently. `HEAD` runs the same check without opening a body. Range handling unchanged. Tests in `crates/server/tests/raw_replicas.rs` and two router tests. |
| N-14 | info | webhook | A configured `HTTP(S)_PROXY` would resolve the target itself and bypass the pinned-IP check. | **fixed** — the webhook client is built through `harden_webhook_client`: `.no_proxy()` (clears env and explicit proxies), redirects off, timeout, pinned resolve. Tests `webhook_client_ignores_configured_proxies_and_uses_the_pinned_address` (a proxy set on the builder never sees traffic) and `webhook_client_does_not_follow_redirects`. A live public webhook is still not exercised. |
| N-15 | info | git discussions | PLAN §9.2 lists discussions; none were archived and the repo tab did not exist. | **fixed** — opt-in GraphQL sync (`include_discussions`, `git sync --discussions`), `/git/{source}/{owner}/{repo}/discussions[/{n}]` pages, tab and index counts. D055. Not exercised against live GitHub (mock GraphQL server only). |

Checked and found sound: OAI never returned private, unlisted, deleted or embargoed items in
`ListRecords`, `ListIdentifiers`, `GetRecord`, `ListMetadataFormats`, with or without a token
(embargo set directly in SQL, since no API sets it); duplicate arguments, unknown arguments, bad
and inverted dates, bad verbs, bad prefix and unknown set all return OAI errors with escaped
echoes; `ListRecords` is capped at 100 rows with a token. Feeds: 256-bit secret, SHA-256 only in
the database, constant-time compare, rotation on mint, revocation, `no-store`, the span redacts
`/feeds/search/…`, XML escaping of name/query/title; SQL probes in saved-search name, query, filter
and sort were rejected or stored literally (`sort` is an enum). Users and tokens: CSRF 403 with a
missing or wrong token on form and JSON paths, viewer/uploader/curator/anonymous all denied on
`/admin/users` and the API, token scopes enforced, password length and username length enforced.
Parity: blob ids are 4–64 hex characters (traversal strings 422/404), `max_blob_bytes` and
`shard_max_bytes` caps, delete touches parity rows and unshared shard blobs only, repair never
deletes the source and refuses more losses than parity, every mutation is audited under the acting
user (`admin` is the explicit single operator when auth is off). Crawl, torrents and DHT are off by
default and answer with a disabled message; no job of those kinds was queued.
Earlier audit checks still hold: CSP and `sandbox` on raw responses, `nosniff`, range parsing,
session cookie flags, login timing and rate limit (10 per minute then 429).

## Fixed in this commit (see the status column of the first audit and D054, D055)

F-09 and F-11 residuals (owner column, blocklist), F-29 (`/metrics`), F-30, F-31 (limiter bound,
cookie notes), F-32 (`no-store`, OpenAPI list), F-33 (error pages), F-34 (copy), plus U-01..U-08
and N-01..N-15 (N-12 in the earlier commit).

## Not covered

Torrent-enabled and DHT paths, crawl-enabled runs, the S3 backend, a live webhook, live GitHub
GraphQL (discussions are tested against a local mock only), git releases/wiki pages with data, rendering above 1000 px, and any load or fuzz testing.
