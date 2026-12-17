# UI routes

Routes served by `crates/ui`. Every screen reads live repositories through
`AppState`; there are no fixture-backed screens or demo routers.

## Reader routes

| Route | Template | Data source |
|---|---|---|
| `/` | `reader/index.html` | `items::count_visible/list`, `collections::list_with_counts`, `items::count_by_origin_visible`, `tags::list_with_counts`, `replicas::tier_present_count`; Storage link only for admins |
| `/search` | `reader/search.html` | `core::search::{search,facets}` with `origin`/`media_kind`/`tag`/`collection` filters |
| `/items/{id}` | `reader/item.html` | `items::get/origin_checks/find_by_blob` (skipped when tombstoned), `tags::for_item`, `collections::for_item`, `replicas::list_for_blob`, `blobs::get` |
| `/collections` | `reader/collections.html` | `collections::list_with_counts`, recent `items::list` |
| `/collections/{slug}` | `reader/collection.html` | `collections::{get_by_slug,ancestors,list_with_counts}`, `items::list_by_collection`, `items::count_by_origin_in_collection` |
| `/tags/{tag}` | `reader/tag.html` | `tags::{get_by_name,item_count,co_occurring}`, filtered `items::list` |
| `/upload` | `content/upload.html` | `collections::list_with_counts`, chunked `/api/v1/uploads` or streaming multipart fallback |
| `/torrents` | `reader/torrents.html` | Index tab: `torrent` repository list/count/stats/facets |
| `/torrents/setup` | `reader/setup_torrents.html` | Setup tab: merged torrent + DHT acknowledgement form; admins also see DHT observation, recent runs and blocklist |
| `/torrents/{infohash}` | `reader/torrent.html` | `torrent` detail, files, policy and archived `.torrent` download |
| `/account` | `account/index.html` | `AuthService` session, `users::get/set_password`, own `api_tokens` list, `sessions::list_sessions`; `/account/password`, `/account/tokens*`, `/account/sessions/logout-others` mutate only the signed-in user. `/preferences` redirects here. |
| any unmatched path | `reader/not_found.html` | requested path |

## Content routes

| Route | Template | Data source |
|---|---|---|
| `/git*` | `content/git_*.html` | live `localwayback-git` repositories, snapshots, threads, releases, wiki and mirrors |
| `/web*` | `reader/timemap.html`, `reader/replay.html`, `reader/wayback.html` | IA captures and replay payloads |
| `/ingest*` | `content/ingest*.html` | live ingest services and torrent gate |
| `/export` | `reader/export.html` | `localwayback-export` |

## Admin console routes

The admin subnav is grouped Monitor / Sources / Operations. Integrity owns its
own tabs for the Blob inspector, At-risk formats and Notifications.

| Route | Template | Purpose |
|---|---|---|
| `/admin` | `admin/overview.html` | summary, tiers, job queue preview, integrity summary + link |
| `/admin/integrity` | `admin/integrity.html` | Integrity tab: replica failures, scrub/doctor, parity, quarantine, trash |
| `/admin/integrity/blobs` | `admin/blob_index.html` | Blob inspector tab |
| `/admin/integrity/blobs/{hash}` | `admin/blob.html` | blob detail, verify and Create parity |
| `/admin/integrity/at-risk` | `admin/at_risk.html` | At-risk formats tab |
| `/admin/integrity/notifications` | `admin/notifications.html` | Notifications tab |
| `/admin/jobs` | `admin/jobs.html` | job queue, detail, retry/cancel, kind pause/resume |
| `/admin/logs` | `admin/logs.html` | retained log lines |
| `/admin/crawl` | `admin/crawl.html` | crawler seeds, runs and host rules |
| `/admin/users` | `admin/users.html` | user list and create form |
| `/admin/users/{id}` | `admin/user.html` | user detail: role, quota, single disable control, force logout, tokens |
| `/admin/takedowns` | `admin/takedowns.html` | takedown queue and decisions |
| `/admin/backups` | `admin/backups.html` | database backup records and actions |
| `/admin/audit` | `admin/audit.html` | append-only audit log |
| `/admin/config` | `admin/config.html` | read-only running configuration |

Legacy URLs redirect to the canonical routes:

| Old URL | Redirect |
|---|---|
| `/jobs` | `/admin/jobs` (query preserved) |
| `/admin/blobs`, `/admin/blobs/{hash}` | `/admin/integrity/blobs`, `/admin/integrity/blobs/{hash}` |
| `/admin/at-risk` | `/admin/integrity/at-risk` |
| `/admin/notifications` | `/admin/integrity/notifications` |
| `/admin/torrents` | `/torrents/setup` |
| `/setup/torrents`, `/setup/torrents/dht` | `/torrents/setup` |
| `/admin/users?user={id}` | `/admin/users/{id}` |

## API downloads

| Method / path | Purpose |
|---|---|
| `GET`, `HEAD /api/v1/items/{id}/raw` | stream payload inline for safe MIME, with `Range` |
| `GET`, `HEAD /api/v1/items/{id}/download` | stream payload as an attachment, with `Range` |
| `GET /api/v1/items/{id}/preview/{kind}` | cached derivative (`thumb256`, `thumb1024`, `poster`, `waveform`, `pdf_page1`, `text`, `archive`, `epub`, `warc`, `fallback`); `202` on a miss |
