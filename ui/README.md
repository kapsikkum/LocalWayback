# LocalWayback UI (reader preview)

Server-rendered Askama screens for the archive reader surface, built from
`mockups/` and meant to merge into the backend server crate. This crate is
standalone: it has its own `[workspace]` table and no dependency on
`crates/core`. Fixtures stand in for repository calls.

## Run

From the worktree root:

```sh
nix develop -c bash -c 'cd ui && cargo run'
```

Then open <http://127.0.0.1:8421/>. The server binds only to loopback.

Checks:

```sh
nix develop -c bash -c 'cd ui && cargo fmt --all --check'
nix develop -c bash -c 'cd ui && cargo clippy --all-targets -- -D warnings'
nix develop -c bash -c 'cd ui && cargo test'
```

## What is here

```
ui/
├── CONTRACT.md                 shared template/handler/fixture contract
├── ROUTES.md                   route → template → fixture table
├── Cargo.toml                  [workspace] + axum/askama/rust-embed
├── src/
│   ├── lib.rs                  app(), router assembly, security layer
│   ├── main.rs                 preview server on 127.0.0.1:8421
│   ├── routes.rs               reader handlers + templates
│   ├── fixtures/
│   │   ├── mod.rs              declares core + admin + content
│   │   ├── core.rs             reader fixture data
│   │   ├── admin.rs            placeholder, owned by admin worker
│   │   └── content.rs          placeholder, owned by content worker
│   └── web/
│       ├── mod.rs              CSP + security headers middleware
│       ├── assets.rs           rust-embed /static serving, ETag, cache
│       └── theme.rs            lw_theme cookie / ?theme resolution
├── templates/
│   ├── base.html               html/head/sprite/header/main/footer
│   ├── partials/ui.html        origin/status/tier/meter/hash macros
│   └── reader/                 one file per reader screen
├── static/                     design-system.css, app.js, theme.js
└── tests/core.rs               route, escaping, theme, header, timing tests
```

## Template map (reader)

| Screen | Route | Template |
|---|---|---|
| Archive home | `/` | `reader/index.html` |
| Search | `/search` | `reader/search.html` |
| Item detail | `/items/{id}` | `reader/item.html` |
| Collections index | `/collections` | `reader/collections.html` |
| Collection detail | `/collections/{slug}` | `reader/collection.html` |
| Tag | `/tags/{tag}` | `reader/tag.html` |
| Capture lookup / replay | `/web`, `/web/{timestamp}/{url}` | `reader/wayback.html` |
| TimeMap | `/web/timemap/{url}` | `reader/timemap.html` |
| Unknown id | any 404 | `reader/not_found.html` |

`/healthz` returns `ok\n`. Admin, git, torrent, ingest, upload, export, jobs
and preferences routes belong to the other two workers and are not mounted in
this tree yet; they fall through to the same 404 chrome.

## Theme and CSP

- `base.html` renders `<html data-theme="{{ theme }}">`. The handler resolves
  `?theme=light|dark` first, then the `lw_theme` cookie, then light.
- `static/theme.js` is a blocking classic script in `<head>`. With no cookie it
  upgrades light to the OS preference before body paints; the header sun/moon
  toggle writes both the cookie and `localStorage` and updates its
  `aria-label`.
- All responses carry a strict CSP with no `unsafe-inline`:
  `default-src 'self'; img-src 'self' data:; style-src 'self'; script-src
  'self'; frame-ancestors 'self'`, plus `X-Content-Type-Options: nosniff` and
  `Referrer-Policy: same-origin`.
- No template emits `<style>`, a `style=` attribute or an inline event handler.
  The mockups' inline style attributes became `rw-*` utility classes in
  `design-system.css`; the replay page's `.p90` block moved there too (archived
  content keeps its own colours in both themes).

## Static assets

`static/` is embedded with `rust-embed`; there is no runtime filesystem path.
`/static/{*path}` serves with `Cache-Control: public, max-age=3600` and a
deterministic FNV-1a `ETag`; `If-None-Match` returns `304`.

## Merge into the backend crate

1. Move `routes.rs` handlers into the server crate's HTTP layer. They already
   return `Html<Template>`, so they slot into the existing router unchanged.
2. Replace `fixtures::core` calls with repository/service calls. Template field
   names are the contract; keep them (`item`, `collection`, `tag`, `capture`,
   `stats`, `query`, `total`, `elapsed`). Each handler resolves the theme and
   passes `theme` and `nav` exactly as `src/routes.rs` does.
3. Add `mod admin; mod content;` routers and `.merge()` them in
   `localwayback_ui::app` (or the backend's app assembly) when those files land.
   The placeholder fixture files are overwritten by their owners.
4. Keep `base.html`, `partials/ui.html` and `design-system.css` as the single
   shared chrome; other areas extend the same base and blocks.
5. Static assets move behind the backend's existing rust-embed bundle or the
   same `web::assets` handler. Keep the CSP middleware on the whole app.

## Known gaps

- Fixtures stop at identifiers and headline values. Collection cards, facets,
  result rows, digest tables and the capture histogram are still literal mockup
  markup; their data shapes must come from the repository layer at merge.
- `/web/{timestamp}/{url}` reuses the wayback screen. The replay is a styled
  `div`, not the sandboxed separate-origin iframe and `<lw-replay-bar>` from
  PLAN §8.3.
- `/web/timemap/{url}` renders the Memento screen; the `application/link-format`
  body is shown as static example text, not served with that content type.
- Search facets, active chips, sort and pagination are visual only. `q` is
  server-rendered and escaped; the rest is not wired.
- Admin/content screens and their routes are deliberately absent from this
  worktree; clicking the Git, Torrents, Ingest or Admin nav item returns the
  shared 404 screen until their routers merge.
- No HTMX/SSE live counters, no saved searches, no RSS, no preview derivatives.
