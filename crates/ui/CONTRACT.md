# UI contract

Shared agreements for the LocalWayback server-rendered UI. Three workers build
into the same `ui/` crate. This file is the boundary; do not change it without
telling the others.

## 1. `templates/base.html` blocks

`base.html` owns `<html data-theme>`, `<head>`, the SVG sprite, the skip link,
the site header, the `<main id="main" class="page">` wrapper and the footer.
Screens extend it and fill exactly these blocks:

| Block | Purpose | Default |
|---|---|---|
| `{% block title %}` | text inside `<title>` | `LocalWayback` |
| `{% block head %}` | extra `<head>` children, e.g. per-page CSS `<link>` | empty |
| `{% block content %}` | screen body, placed inside `<main id="main" class="page">` | empty |
| `{% block body_class %}` | attributes for `<body>`, e.g. `class="…"` or `data-x="…"` | empty |

Screens must **not** emit their own `<html>`, `<head>`, `<body>`, `<main>`,
header, footer, sprite, skip link or `<script>` tags. Scripts are loaded once by
`base.html` (`/static/theme.js` in `<head>`, blocking; `/static/app.js` at the
end of `<body>`, `defer`).

## 2. Template context required by `base.html`

Every render struct passed to a screen template must provide:

```rust
theme: &'static str, // "light" | "dark" — already resolved server-side
nav:   &'static str, // "browse" | "web" | "git" | "torrents" | "ingest" | "admin" | ""
```

`nav` marks the active header item. Anything else is screen-specific.

## 3. `templates/partials/ui.html` macros

Exact names, exact positional arguments. Import with
`{% import "partials/ui.html" as ui %}` and call `{% call ui::origin(kind, label) %}`.

```jinja
{% macro origin(kind, label) %}<span class="origin o-{{ kind }}" data-tip="origin: {{ kind }}">{{ label }}</span>{% endmacro %}
{% macro status(kind, label) %}<span class="status s-{{ kind }}">{{ label }}</span>{% endmacro %}
{% macro tier(name, icon) %}<span class="tier"><svg class="i"><use href="#{{ icon }}"/></svg>{{ name }}</span>{% endmacro %}
{% macro meter(pct, warn) %}<progress class="meter-ctl{% if warn %} warn{% endif %}" value="{{ pct }}" max="100">{{ pct }}%</progress>{% endmacro %}
{% macro hash(value) %}<span class="hash">{{ value }}</span>{% endmacro %}
```

`meter` is the CSP-safe replacement for the mockups' inline-width `.meter`
markup. Its styling lives in `design-system.css` (`progress.meter-ctl`, both
themes). Never emit an inline `style` attribute or a `<style>` element.

## 4. Template layout

```
templates/<area>/<screen>.html
```

| Area | Owner | Files |
|---|---|---|
| `reader/` | core worker | `index.html`, `search.html`, `item.html`, `collections.html`, `collection.html`, `tag.html`, `wayback.html`, `web_replay.html`, `timemap.html` |
| `admin/` | admin worker | one file per admin screen |
| `content/` | content worker | git, torrents, ingest, upload, export, jobs, preferences |

Screens live under their area directory, extend `base.html`, and import
`partials/ui.html`. Do not add files directly under `templates/`.

## 5. Handlers

Each area exposes one router constructor:

```rust
pub fn router() -> axum::Router
```

- `src/routes.rs` — reader router. `src/lib.rs` exposes `router(state)` and merges admin, content and upload.
- `src/admin.rs` — admin worker.
- `src/content.rs` — content worker.

The assembled app is:

```rust
Router::new()
    .merge(routes::router())
    .merge(admin::router())
    .merge(content::router())
```

until the other two files land. `src/routes.rs` keeps the `admin`/`content`
merge behind `#[cfg(feature = "full")]`? No — keep it plain and let the core
worker add the two `mod`/`merge` lines when the files exist. Until then the
preview serves the reader routes and a 404 with the same chrome.

## 6. Fixtures

```
src/fixtures/mod.rs      // declares the areas
src/fixtures/core.rs     // reader data
src/fixtures/admin.rs    // admin worker
src/fixtures/content.rs  // content worker
```

`src/fixtures/mod.rs` declares all three unconditionally and behind no feature
flag:

```rust
pub mod admin;
pub mod content;
pub mod core;
```

The core tree ships empty placeholder files at `src/fixtures/admin.rs` and
`src/fixtures/content.rs` **only** so the standalone preview compiles. Their
owners overwrite those two files in full; the placeholders contain no code.

Fixture structs are plain `serde::Serialize` values, no DB handles, no
blocking I/O. They are replaced one-for-one by repository calls later; template
fields stay the same.

## 7. CSP and assets

Every response carries:

```
Content-Security-Policy: default-src 'self'; img-src 'self' data:; style-src 'self'; script-src 'self'; frame-ancestors 'self'
X-Content-Type-Options: nosniff
Referrer-Policy: same-origin
```

No inline scripts, no inline styles, no inline event handlers, no external
origins. Static files are embedded with `rust-embed`, served from `/static/*`
with `Cache-Control: public, max-age=3600` and an `ETag`.

Theme: server resolves `lw_theme` cookie (or `?theme=light|dark`) into
`data-theme`. `static/theme.js` runs blocking in `<head>`; when no cookie is
present it upgrades to the system preference before paint. The header toggle
writes the cookie + `localStorage`. No flash.

## 8. Rendering and tests

- Templates compile at build time. Handlers return `Html<ScreenTemplate>`.
- Askama auto-escaping stays on. `|safe` only for fixture markup you own and
  document at the call site.
- `ui/tests/core.rs` renders every reader route through
  `tower::ServiceExt::oneshot`, asserts `200`, non-empty HTML, `data-theme`,
  the skip link, and no unescaped fixture `<script>`.
