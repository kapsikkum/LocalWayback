# Reader routes

Routes served by `crates/ui`. Reader screens query the live repositories through
`AppState`; fixture-backed screens are listed separately and never share a
template with live data.

| Route | Template | Data source |
|---|---|---|
| `/` | `reader/index.html` | `items::count/list`, `collections::list_with_counts`, `items::count_by_origin`, `tags::list_with_counts`, `replicas::tier_present_count` |
| `/search` | `reader/search.html` | `core::search::{search,facets}` with `origin`/`media_kind` filters |
| `/items/{id}` | `reader/item.html` | `items::get/origin_checks/find_by_blob` (skipped when tombstoned), `tags::for_item`, `collections::for_item`, `replicas::list_for_blob`, `blobs::get` |
| `/collections` | `reader/collections.html` | `collections::list_with_counts`, recent `items::list` |
| `/collections/{slug}` | `reader/collection.html` | `collections::{get_by_slug,ancestors,list_with_counts}`, `items::list_by_collection`, `items::count_by_origin_in_collection` |
| `/tags/{tag}` | `reader/tag.html` | `tags::{get_by_name,item_count,co_occurring}`, filtered `items::list` |
| `/upload` | `content/upload.html` | `collections::list_with_counts`, chunked `/api/v1/uploads` or streaming multipart fallback |
| `/account` | `account/index.html` | `AuthService` session, `users::get/set_password`, own `api_tokens` list, `sessions::list_sessions`; `/account/password`, `/account/tokens*`, `/account/sessions/logout-others` mutate only the signed-in user. `/preferences` redirects here. |
| any unmatched path | `reader/not_found.html` | requested path |

## API downloads

| Method / path | Purpose |
|---|---|
| `GET`, `HEAD /api/v1/items/{id}/raw` | stream payload inline for safe MIME, with `Range` |
| `GET`, `HEAD /api/v1/items/{id}/download` | stream payload as an attachment, with `Range` |
| `GET /api/v1/items/{id}/preview/{kind}` | cached derivative (`thumb256`, `thumb1024`, `poster`, `waveform`, `pdf_page1`, `text`, `archive`, `epub`, `warc`, `fallback`); `202` on a miss |

## Fixture-backed for now

`/admin*`, `/git*`, `/torrents*`, `/web*`, `/ingest` and `/export` render
`fixtures/` until their repositories exist. `/web*` templates are shared with the
future capture backend but currently use the fixture capture.
