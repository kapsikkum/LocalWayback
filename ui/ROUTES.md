# Reader routes

Routes implemented by this tree. The backend server will mount the same paths;
handler names live in `src/routes.rs`.

| Route | Template | Fixture struct / data | Handler |
|---|---|---|---|
| `/` | `reader/index.html` | `fixtures::core::Stats` | `index` |
| `/search` | `reader/search.html` | `fixtures::core::{search_total, search_elapsed}`, `query` from `?q=` | `search` |
| `/items/{id}` | `reader/item.html` | `fixtures::core::Item` | `item` |
| `/collections` | `reader/collections.html` | none (static cards) | `collections` |
| `/collections/{slug}` | `reader/collection.html` | `fixtures::core::Collection` | `collection` |
| `/tags/{tag}` | `reader/tag.html` | `fixtures::core::Tag` | `tag` |
| `/web` | `reader/wayback.html` | `fixtures::core::Capture` → `CaptureView` | `web` |
| `/web/{timestamp}/{url}` | `reader/wayback.html` | path params → `CaptureView`, title from `Capture` | `web_replay` |
| `/web/timemap/{url}` | `reader/timemap.html` | path `url` → `TimemapPage::target` | `timemap` |
| any unmatched path | `reader/not_found.html` | requested path | `fallback` |
| `/healthz` | none (`text/plain`) | — | `healthz` |
| `/static/{*path}` | embedded `static/` | — | `web::assets::serve` |

## Fixture values

| Struct | Known ids |
|---|---|
| `Item` | `ia-gd1977-05-08`, `up-static-bloom-7`, `warc-deadlists-2004` |
| `Collection` | `dead-tapes`, `small-web`, `zines` |
| `Tag` | `year:1998`, `year:1977`, `medium:zine`, `source:ia` |

Unknown ids return `404` with the shared chrome. `/web` and `/web/{timestamp}/{url}`
accept any timestamp/url for preview purposes.

## Not in this tree

Owned by the admin worker: `/admin`, `/admin/users`, `/admin/audit`,
`/admin/backups`, `/admin/config`, `/admin/logs`, `/admin/blobs/{hash}`,
`/admin/crawl`, `/admin/integrity`, `/admin/torrents`, `/admin/takedowns`.

Owned by the content worker: `/git/{source}/{owner}/{repo}` and its
`issues/{n}`, `pulls/{n}`, `releases`, `wiki/{page}` children; `/torrents`,
`/torrents/{infohash}`; `/export`; `/ingest`; `/upload`; `/jobs`;
`/preferences`.

Both groups use the same `base.html`, `partials/ui.html` macros and
`design-system.css` tokens; see `CONTRACT.md`.
