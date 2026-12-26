# LocalWayback

A self-hosted archive and Wayback Machine. Keep the files you care about, replay the web pages you save, mirror git repositories, and search it all from one PostgreSQL-backed service. SQLite remains available for a single-node local install.

[![CI](https://github.com/kapsikkum/LocalWayback/actions/workflows/ci.yml/badge.svg)](https://github.com/kapsikkum/LocalWayback/actions/workflows/ci.yml)
[![License: AGPL-3.0](https://img.shields.io/badge/license-AGPL--3.0-blue.svg)](LICENSE)
[![Rust 1.99](https://img.shields.io/badge/rust-1.99-orange.svg)](rust-toolchain.toml)

![LocalWayback home](docs/screenshots/home-light.png)

## What it does

- **Archive files** with content-addressed storage, deduplication, resumable uploads, range downloads and previews for images, video, audio, PDFs, text, archives, EPUBs and WARC files.
- **Replay web captures** from WARC files or the Internet Archive, with Memento TimeMap/TimeGate, a sandboxed iframe, and a full-page Wayback-style viewer.
- **Crawl politely** with a durable frontier, robots.txt, per-host limits, redirects, conditional GET and scheduled re-crawls. Pages are saved with the pictures, styles and scripts they use. Off by default.
- **Mirror git repositories** by pasting a URL. Browse folders and files from the bare mirror, and archive issues, pull requests, releases, wiki pages and discussions.
- **Ingest from the Internet Archive** by item identifier or CDX range.
- **Search** titles, descriptions, tags and collections with PostgreSQL full-text search (`tsvector`/GIN), or SQLite FTS5 in local mode; save searches and subscribe with RSS or Atom.
- **Export** BagIt bags and JSONL metadata; serve OAI-PMH.
- **Operate it** with tiered storage, integrity checks, PAR2-style parity, backups, webhooks, an audit log and a real admin console.

Torrent metadata, the DHT crawler and the live web crawler are **off by default**. Torrents and DHT require a recorded risk acknowledgement; the crawler requires a separate opt-in. Nothing is fetched until you turn it on.

## Screenshots

| Web captures | Git mirror |
|---|---|
| ![Web captures](docs/screenshots/web-dark.png) | ![Git repository](docs/screenshots/git-repo-light.png) |

| Ingest | Admin |
|---|---|
| ![Ingest](docs/screenshots/ingest-light.png) | ![Admin overview](docs/screenshots/admin-dark.png) |

| Folder browser | Home, dark |
|---|---|
| ![Git folder](docs/screenshots/git-tree-light.png) | ![Home dark](docs/screenshots/home-dark.png) |

## Quick start with Docker

The fastest path is Docker Compose. It starts PostgreSQL and the server with auth enabled, named volumes, and health checks wired up.

```sh
git clone https://github.com/kapsikkum/LocalWayback.git
cd LocalWayback
docker compose up -d --build
```

Create the first administrator. The password is prompted, never placed in your shell history:

```sh
docker compose exec localwayback localwayback user add admin --role admin
```

Open <http://localhost:8420> and sign in.

Blobs and previews live in the `localwayback-data` volume; the metadata database lives in `localwayback-postgres`. To use a host directory for blobs instead, edit `compose.yaml`:

```yaml
volumes:
  - ./data:/app/data
```

Then make sure the host directory is writable by UID `10001`:

```sh
mkdir -p data && sudo chown -R 10001:10001 data
```

Common settings can be supplied through the environment:

```sh
LW_BASE_URL=https://archive.example.com docker compose up -d
```

`LW_BASE_URL` is used for cookies, absolute links and OAI/Memento URLs. Set it to the address people actually open.

## Quick start with Nix

The repository pins its Rust toolchain and build tools in a flake.

```sh
nix develop -c cargo build -p localwayback-cli
nix develop -c cargo run -p localwayback-cli -- serve --sqlite
```

That listens on `127.0.0.1:8420`, uses SQLite and a single `hot` tier under `./data`, and creates the database on first start. Drop `--sqlite` to use the default PostgreSQL URL. The NixOS module below provisions PostgreSQL automatically. Check it with:

```sh
curl -fsS http://127.0.0.1:8420/healthz
curl -fsS http://127.0.0.1:8420/readyz
```

To use a config file:

```sh
cp config.example.toml config.toml
nix develop -c cargo run -p localwayback-cli -- config check --config config.toml
nix develop -c cargo run -p localwayback-cli -- serve --config config.toml
```

`config.toml` is gitignored. An explicitly requested but missing file is an error; with no config file the built-in defaults apply.

### Environment overrides

| Variable | Purpose |
|---|---|
| `LW_CONFIG` | Config file path |
| `LW_BIND` | Listen address, e.g. `0.0.0.0:8420` |
| `LW_BASE_URL` | Public origin used in links and cookies |
| `LW_DB_URL` | Database URL: `postgres://…` (default) or `sqlite://…` |
| `LW_DATA` | Data directory |
| `LW_AUTH_ENABLED` | `true` or `false`; `false` is only allowed on a loopback bind |
| `LW_CRAWL_ENABLED` | `true` turns on saving pages from the live web; off by default |
| `LW_LOG` | Tracing filter, e.g. `info` or `localwayback=debug` |
| `GIT_TOKEN` | Optional GitHub token; raises API limits and enables GraphQL discussions |

### NixOS module

The flake exports a package, an overlay and a NixOS module with typed options:

```nix
{
  inputs.localwayback.url = "github:kapsikkum/LocalWayback";

  outputs = { self, nixpkgs, localwayback, ... }: {
    nixosConfigurations.archive = nixpkgs.lib.nixosSystem {
      system = "x86_64-linux";
      modules = [
        localwayback.nixosModules.default
        {
          system.stateVersion = "24.11";

          services.localwayback = {
            enable = true;
            baseUrl = "https://archive.example.com";
            openFirewall = true;

            settings = {
              server.public_read = true;

              crawl.enabled = true;
              crawl.operator_contact = "archive@example.org";

              storage.tiers = [
                {
                  name = "hot";
                  backend = "local";
                  role = "hot";
                  priority = 10;
                  root = "/var/lib/localwayback/hot";
                }
                {
                  name = "warm";
                  backend = "local";
                  role = "warm";
                  priority = 50;
                  root = "/var/lib/localwayback/warm";
                }
              ];
            };
          };
        }
      ];
    };
  };
}
```

The module creates a `localwayback` system user and group, a hardened
`localwayback.service`, and — unless `configFile` is set — a generated
configuration at `/etc/localwayback/config.toml`. It also enables local
PostgreSQL and creates the database and role by default; set
`databaseUrl` and `createDatabase = false` to use an external server, or set a
`sqlite://` URL for a single-node install. Every key in
`config.example.toml` works under `settings`; it is plain TOML mapped onto the
option tree. Setting `configFile` skips generation and uses your own file
instead. Point `environmentFile` at a secrets file for `GIT_TOKEN` and S3
(`AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`) rather than storing them in the
Nix store.

Create the first administrator after the service is up:

```sh
sudo -u localwayback env LW_CONFIG=/etc/localwayback/config.toml localwayback user add admin --role admin
```

`dataDir` defaults to `/var/lib/localwayback`, holds blobs and previews, and is
the only path the systemd sandbox allows writes to — any local tier `root` you
configure must stay under it. The metadata database lives in PostgreSQL.

For several hosts, point every host at the same external PostgreSQL
(`createDatabase = false`), give them a shared S3 tier, and set `role = "web"`
on HTTP nodes and `role = "worker"` on background nodes. The worker holding the
advisory lock schedules crawls and retention; the others retry and take over.

## First things to try

Upload a file from the web UI, or import a directory:

```sh
localwayback import dir ~/pictures --collection photos --tags year:2026,source:local
```

Archive a public web page:

```sh
localwayback crawl add --seed https://example.com/ --name example --match prefix --max-pages 25
localwayback crawl run <seed-id> --foreground
```

Or open **Web**, type an address and press **Save**. By default that saves the one page with its pictures and styles; you can also save up to 50 pages under it, or repeat every hour, day or week. The page shows progress while it runs. To save a whole site, add it on **Admin → Crawler**, which shows what was saved, what failed and why. When a pasted URL is a GitHub/GitLab/Codeberg/Bitbucket repository, the same action also registers a git mirror and queues the clone.

Mirror a repository from the Git page, or with the CLI:

```sh
localwayback git add https://github.com/owner/repo --source default
localwayback git sync owner/repo --releases --wiki
```

Import an Internet Archive item:

```sh
localwayback ia item <identifier> --collection ia
localwayback ia cdx 'example.com/*' --from 2024 --max-captures 500
```

Signed-in accounts open **Account** from the username menu in the header to change appearance, update their password, mint or revoke API tokens (`read` / `write`) and log out other sessions.

## Replay and archive guarantees

- Web captures are stored in **WARC 1.1** and indexed in the metadata database. Replay serves stored bytes only; missing payloads follow the configured policy and do not silently hit the live web.
- Archived pages render in a sandboxed iframe with **HTML and CSS**, and archived **JavaScript is blocked by default**. Running untrusted archived scripts with the admin UI's origin would let a captured page act as the logged-in operator.
- To run archived JavaScript, opt in to a separate replay origin: set `[wayback] replay_bind` and `replay_base_url` to a second listener on a **different site** (cookies ignore ports; the replay host must not equal, be a parent/sibling of, or share the registrable site with `server.base_url`'s host; IPs and `localhost` are distinct; for example UI `localhost:8420`, replay `127.0.0.1:8421`). Scripted replay is emitted only when the request Host (or HTTP/2 URI authority) equals the normalized `server.base_url` host and differs from the replay host, so **reverse proxies must preserve the original Host header**. The UI origin never mounts `/r/...` or `/__lw/replay.js`; only the replay listener does. The banner iframe loads from that origin with `sandbox="allow-scripts allow-same-origin allow-forms"` (no popups or top navigation), and with auth enabled the chrome page mints a 12-hour HMAC token bound to the capture timestamp and the top-level archived origin (`scheme://host[:port]`). The rewriter mints a separate token for every rewritten URL's own archived origin, including cross-host nested resources; expired, forged or wrong-host tokens are rejected with 403. The token grants read access to the archive at that origin and timestamp. An archived page can obtain tokens for any origin it names in its markup, so scripts in one capture can read other captures from that time; the replay origin is not a confidentiality boundary inside the archive. Archived scripts can also navigate their own frame to the live web (CSP does not block navigation). Enable scripted replay only when every viewer may read the whole archive and live-web contact from replayed pages is acceptable. Empty values keep the default same-origin scripts-blocked behaviour.
- Git folders and files are read from the **mirrored head**, not from GitHub.
- A 304 revisit is not indexed as a separate capture: it has no body, and the previous capture still holds the bytes.
- Deduplication is content-addressed: identical bytes are stored once, even across different items.

## CLI

| Command | Purpose |
|---|---|
| `localwayback serve [--role web\|worker\|all] [--sqlite]` | HTTP server, job workers and scheduler; split roles for multiple nodes |
| `localwayback doctor [--fix]` | Config, database, migration and tier health; adopt orphans and repair |
| `localwayback migrate` | Apply embedded migrations |
| `localwayback import dir <path>` | Walk a directory and ingest every file |
| `localwayback reindex` | Rebuild the FTS index |
| `localwayback user add\|passwd\|list\|disable` | Local accounts |
| `localwayback token create\|list\|revoke` | API bearer tokens |
| `localwayback ia item\|cdx` | Internet Archive ingest |
| `localwayback crawl add\|run\|status\|pause\|resume\|export-warc` | Opt-in polite crawler |
| `localwayback git add\|sync\|list` | Git mirror and issue/PR/wiki/release archive |
| `localwayback warc import` | Import a local `.warc` / `.warc.gz` |
| `localwayback export bagit\|jsonl` | BagIt tar or JSONL metadata export |
| `localwayback tier migrate\|probe` | Tier movement and canaries |
| `localwayback blob verify` | Recompute BLAKE3 and update replica state |
| `localwayback parity create\|verify\|repair` | Reed-Solomon parity sets |
| `localwayback setup torrents\|dht --accept-risk` | Record consent for opt-in features |

## Configuration

`config.example.toml` documents every section. The important ones:

- `[server]` bind address, public `base_url`, body limits, timeouts, worker count.
- `[storage]` data directory, tiers (`hot`, `warm`, S3), watermarks and placement.
- `[database]` PostgreSQL URL (default) or a SQLite URL; connection pool size.
- `[auth]` cookie sessions and roles. `auth.enabled = false` is accepted only on a loopback bind.
- `[wayback]` replay policy: `missing_asset`, payload/rewrite caps, passthrough hosts, and the optional separate `replay_bind` / `replay_base_url` listener for running archived scripts on an isolated origin.
- `[crawl]` crawler opt-in, contact address, concurrency, delays, page and byte budgets.
- `[git]` allowed transports, local-path policy, GitHub API root.
- `[torrents]` and `[dht]` are off by default and need database acknowledgements.
- `[preview]` tool paths for `ffmpeg` and `pdftoppm`/`pdftotext`.
- `[notifications]` webhook delivery.
- `[oai]` `admin_email` and optional `base_url`.
- `[retention]` terminal-job and audit-log retention; the worker role sweeps it on the scheduler leader.

## Docker details

The image is a multi-stage build: Rust builds `localwayback`, then a slim Debian runtime carries the binary plus `git`, `ffmpeg`, `poppler-utils`, `curl` and `tzdata`. The app runs as UID/GID `10001`. Compose starts the service as that user, so `docker compose exec` writes with the same owner; a plain `docker run` starts the entrypoint as root, hands `/app/data` to the user, then drops privileges.

Build and run a self-contained SQLite container with:

```sh
docker build -t localwayback .
docker run --rm -p 8420:8420 \
  -e LW_BIND=0.0.0.0:8420 \
  -e LW_BASE_URL=http://localhost:8420 \
  -e LW_AUTH_ENABLED=true \
  -v localwayback-data:/app/data \
  localwayback \
  localwayback serve --sqlite
```

For PostgreSQL, use `docker compose up -d --build`, or pass `LW_DB_URL=postgres://…` pointing at a server the container can reach and leave off `--sqlite`.

The health check is `GET /healthz`. The compose file publishes only `8420`, waits for PostgreSQL health, and restarts unless stopped. Tagged releases publish `ghcr.io/kapsikkum/localwayback:<tag>` and `:latest` from CI; CI also builds the image and smoke-tests its health endpoint on every push.

## Development

```sh
nix develop
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

The release gate is:

```sh
nix develop -c ./scripts/check.sh
```

It runs fmt, clippy, the whole test suite, `cargo deny check`, and — when a demo instance is reachable at `BASE` — the fixture-data audit. The repository also ships `scripts/audit_bogus.sh`, which fails if placeholder or fixture markers are served.

CI runs the same Nix check, evaluates the flake outputs and NixOS module, and builds the Docker image on every push and pull request.

### Repository layout

```
crates/core       config, DB, domain, repositories, jobs, policy
crates/storage    local/S3 backends, router, integrity, tiering
crates/app        shared AppState
crates/server     JSON API, health, metrics, graceful serving
crates/ui         Askama screens and browser routes
crates/admin      admin console
crates/preview    image/video/audio/PDF/text/archive/EPUB/WARC previews
crates/ingest     detection, uploads, folder import
crates/ia         Internet Archive items, CDX and WARC replay
crates/crawl      polite durable crawler and scheduler
crates/git        bare mirrors, browsing, issues/PRs/releases/wiki/discussions
crates/torrent    torrent metadata and opt-in DHT
crates/export     BagIt and JSONL
crates/parity     Reed-Solomon parity
crates/cli        the localwayback binary
migrations/sqlite  SQLite schema and FTS5 triggers
migrations/postgres PostgreSQL schema, tsvector and GIN indexes
docs/             decisions, operations, preview notes and audits
```

## Scaling out

PostgreSQL is the default metadata store. It removes the SQLite single-writer ceiling and supports multiple application nodes:

- **Web and worker roles.** `localwayback serve --role web` serves HTTP only; `--role worker` runs job workers, the crawl scheduler and retention without opening a listener. `--role all` is the single-process default.
- **Job claims.** PostgreSQL workers claim with `FOR UPDATE SKIP LOCKED`; SQLite keeps its `BEGIN IMMEDIATE` claim. Concurrent workers cannot take the same job.
- **Scheduler leadership.** The crawl scheduler and retention sweeper take a PostgreSQL advisory lock. Only one worker node schedules; the lock is released when that process exits, and other workers retry every 30 seconds so one takes over automatically.
- **Full-text search.** PostgreSQL uses a `tsvector` column with a GIN index and `ts_rank_cd`; SQLite keeps FTS5. The search API and facets are the same on both.
- **Retention.** Terminal jobs and audit rows are deleted in batches. Configure `[retention]`; the leader runs the sweep.

SQLite mode is deliberately single-node. For more than one node, use PostgreSQL and shared blob storage (S3 or a shared tier). Local tiers and bare git mirrors are node-local: a web node cannot read a blob or mirror that only exists on a worker's disk.

Upgrading an existing SQLite install: PostgreSQL starts empty. Keep the old
database by setting `database.url` to its `sqlite://` path or by running
`serve --sqlite`. The server logs a warning when it sees an unused
`localwayback.db` beside a PostgreSQL configuration.

## Security notes

- Content-addressed keys are validated before filesystem or network use. Symlink escapes, traversal and paths outside a tier root are rejected.
- Webhooks use a proxy-free client and do not follow redirects.
- Replay documents are sandboxed and keep their own CSP. Archived scripts are blocked unless the operator configures a separate replay origin (`wayback.replay_bind` + `replay_base_url` on a different site; reverse proxies must preserve Host); archived CSS is always allowed. Scripted replay loads the replay shim, which shadows `document.cookie`, storage, IndexedDB, CacheStorage and ServiceWorker and blocks WebSocket/EventSource/sendBeacon; the replay listener strips cookies, never sets cookies, rejects non-loopback binds when auth is disabled, and only accepts minted replay tokens bound to timestamp and archived origin when auth is enabled.
- API tokens are stored hashed, shown once, and scoped `read` / `write` / `admin`.
- Request limits, header-read timeouts, request timeouts and graceful draining are enabled by default.
- The crawler enforces scope, robots.txt, per-host concurrency and a private-address SSRF guard.

## Known limits

- SQLite mode is single-node and serializes writes. Use PostgreSQL for web/worker splits or more than one application node.
- PostgreSQL backups are made with `pg_dump`; the admin snapshot button is SQLite-only. Blob backups are separate.

- Browser WARC uploads are capped by `server.request_body_limit_bytes` (16 MiB by default). Use `localwayback warc import` for larger files.
- Git mirroring clones the full history. Large repositories can be several gigabytes and take minutes; the State column shows progress.
- GitHub issue/PR/discussion sync is rate limited without `GIT_TOKEN`. Public repositories still mirror without one.
- Discussions keep the first 100 top-level comments; replies are not stored.
- OAI-PMH datestamps use `created_at`, so editing an item does not make it re-harvestable until an `updated_at` field is used.

## License

AGPL-3.0-only. See [LICENSE](LICENSE).
