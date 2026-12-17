# LocalWayback UI

Server-rendered Askama screens mounted by `crates/server` on the same router as
the JSON API. Reader pages read the live repositories through the shared
`localwayback-app::AppState`; admin and content screens still use fixtures until
their backends land.

## Run

```sh
nix develop -c cargo run -p localwayback-cli -- serve
```

Then open <http://127.0.0.1:8420/>. The server also serves `/api/v1`,
`/healthz`, `/readyz`, `/metrics` and `/static/*`.

## Layout

```
crates/ui/
├── CONTRACT.md                 template blocks, macros and handler contract
├── ROUTES.md                   route → data source table
├── Cargo.toml                  workspace crate (no [workspace] table)
├── src/
│   ├── lib.rs                  router(state), fallback, security layer
│   ├── routes.rs               reader handlers (real repositories)
│   ├── view.rs                 owned view models + formatting/highlighting
│   ├── upload.rs               /upload page + streaming multipart fallback
│   ├── account.rs              /account self-service (theme, password, tokens, sessions)
│   ├── admin.rs                /admin* fixtures (isolated)
│   ├── content.rs              /git*, /torrents*, /web*, /ingest, /export
│   ├── fixtures/               fixture data for the two modules above
│   └── web/                    CSP, embedded static assets, theme resolution
├── templates/                  base, partials, reader/, admin/, content/
└── static/                     design-system.css, app.js, theme.js, upload.js
```

## Tests

Workspace checks from the repository root:

```sh
nix develop -c cargo fmt --all -- --check
nix develop -c cargo clippy --all-targets -- -D warnings
nix develop -c cargo test --workspace
```

Reader integration (upload, HTML, FTS search, Range downloads) lives in
`crates/testing/tests/phase3.rs`; template escaping and UI unit tests live in
`crates/ui/src/view.rs` and `crates/ui/tests/`.
