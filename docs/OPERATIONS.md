# Operations runbook

Short, honest operational notes for a single-operator LocalWayback instance.
Commands assume the binary is on `PATH` and `$LW_CONFIG` (or
`/etc/localwayback/config.toml`) points at the running configuration.

## Release gate

Run the same checks locally and in CI:

```sh
nix develop -c ./scripts/check.sh
```

It runs `cargo fmt --check`, `clippy -D warnings`, the full test suite,
`cargo deny check` and, when an instance is reachable at `$BASE`, the fixture
data audit. The GitHub workflow in `.github/workflows/ci.yml` invokes the same
script on a clean machine.

The PostgreSQL conformance test runs when `LW_TEST_POSTGRES_URL` is set:

```sh
LW_TEST_POSTGRES_URL=postgres://postgres@127.0.0.1:5432/localwayback_test \
  cargo test -p localwayback-testing --test postgres
```

It drops and recreates the `public` schema, so point it only at a disposable
database. CI supplies one as a service container.

## Backups

### PostgreSQL

PostgreSQL is the default database. The admin snapshot button is intentionally
SQLite-only; use `pg_dump` so the backup includes roles, indexes and the
`tsvector` data:

```sh
pg_dump --format=custom --no-owner --file=localwayback.dump "$LW_DB_URL"
pg_restore --clean --if-exists --no-owner --dbname="$LW_DB_URL" localwayback.dump
```

Stop writers (or use a transaction-consistent `pg_dump`) before restoring.
Blob bytes are separate on the configured tiers. `localwayback reindex`
rebuilds PostgreSQL `tsvector` values as well as SQLite FTS5.

### SQLite

The admin screen `Admin → Backups` has one real action: **Backup now**. It runs
SQLite `VACUUM INTO` and stores a timestamped file under
`<storage.data_dir>/backups`. Each row records size, SHA-256 and one of
`created`, `verified`, `mismatch` or `missing`.

- **Verify** re-hashes the file. A tampered or truncated file is reported as a
  mismatch; the row is not silently marked good.
- **Delete** removes the file and the database row. It is audited as
  `backup.delete`.
- A snapshot contains the database only. Blob bytes live on the configured
  storage tiers. A database snapshot plus the `role = archive` tier is the
  minimum viable restore. Because blobs are content-addressed, the tier needs no
  database to be readable.

Verify a snapshot and its tier before touching the live database:

```sh
nix develop -c ./scripts/restore-drill.sh \
  --snapshot <data>/backups/<snapshot>.db --tier <archive-tier-root>
```

It opens a copy, runs `PRAGMA integrity_check`, and checks every `present`
replica has a file under the tier. It never writes to the tier.

### SQLite restore (manual, CLI only)

There is no restore UI and no `localwayback restore` command in this build.

1. Stop the service.
2. Keep the archive tier root mounted and untouched.
3. Copy the chosen snapshot over the live database:
   ```sh
   cp <data>/backups/<snapshot>.db <data>/localwayback.db
   rm -f <data>/localwayback.db-wal <data>/localwayback.db-shm
   ```
4. Run the existing maintenance commands:
   ```sh
   localwayback doctor --fix
   localwayback reindex
   ```
5. Start the service and check `/readyz`.

`doctor --fix` reconciles database replicas against tier files. `reindex`
rebuilds the full-text index from canonical rows.

## Retention

`[retention]` deletes completed jobs (`job_days`) and failed/dead jobs
(`failed_job_days`, 90 by default) plus old audit rows in bounded batches.
Failed jobs keep their payload and error in `/jobs` until retried, cancelled or
swept. The worker node holding the PostgreSQL scheduler advisory lock runs the
sweep every `retention.sweep_interval_hours`. Set `enabled = false` to keep
history forever.

## Takedowns

`Admin → Takedowns` records requests, previews the exact effect, then applies or
rejects.

- **Apply** sets `items.deleted_at` and `items.takedown_notice`, writes an audit
  row (`takedown.apply`) and makes raw/download responses stop resolving. The
  public item page still renders metadata, provenance and the notice.
- **Reject** records the reason (`takedown.reject`) and leaves payload serving
  unchanged.
- Nothing is physically deleted by a takedown. Replica bytes and metadata stay
  in the database. Removing bytes is a separate, two-phase trash/GC operation.
- **Apply also blocks the blob.** The BLAKE3 goes into `blocked_blobs`; uploading,
  importing or ingesting the same bytes fails with HTTP 451 until an admin runs
  `DELETE /api/v1/admin/blocked-blobs/{hash}` (audited as `takedown.unblock`).
  `GET /api/v1/admin/blocked-blobs` lists what is blocked. Blobs written straight
  to storage by the WARC and git importers are not checked.

## Access, cookies and caches

- With `auth.enabled = true`, `/oai`, `/api/v1/openapi.json` and the reader follow
  `auth.public_read`; `/metrics` and everything under `/admin` need an admin
  session or an `admin`-scoped token (`curl -H "Authorization: Bearer …" /metrics`).
  `/healthz` and `/readyz` stay public for orchestrators; `/readyz` lists tier
  names and booleans only.
- The session cookie is `HttpOnly; SameSite=Lax` and gets `Secure` only when
  `server.base_url` is `https://`. It has no `__Host-` prefix on purpose: that
  prefix requires `Secure` and would stop `http://localhost` logins. Behind a TLS
  proxy set `server.base_url` to the public https URL. Each login mints a new
  random session; older sessions stay valid (several devices) until the account
  is disabled, `user passwd` is run, an admin forces a logout, or they expire.
- Signed-in JSON and HTML are sent `Cache-Control: no-store`. Previews are
  `public` only for fully public items.
- The login limiter is per peer address (10 a minute) and tracks at most 4096
  addresses; behind one proxy address every client shares a bucket, so rate-limit
  at the proxy as well.
- Items record the signed-in uploader (`items.created_by`). Uploaders may edit and
  delete their own items; curators and admins may edit any. Items from the CLI,
  importers or an auth-disabled instance have no owner and are curator-only.

## Parity (PAR2-style)

Parity is off unless `[parity] enabled = true`. It is never created
automatically; every set is an explicit choice about CPU and disk.

```sh
# What would this cost? (reads metadata only)
localwayback parity create <blake3> --dry-run

# Write data + parity shards for a small, irreplaceable blob
localwayback parity create <blake3> --collection zines

# Re-read every shard and check the set
localwayback parity verify <set-id-or-blake3>

# Rebuild missing or corrupt shards (and the blob, if it is gone)
localwayback parity repair <set-id-or-blake3> --dry-run
localwayback parity repair <set-id-or-blake3>

# List sets and their states
localwayback parity status
```

The same operations exist as `parity_create`, `parity_verify` and
`parity_repair` jobs and under `/admin/integrity`. Repair refuses more than
`parity.parity_shards` losses and never deletes the source blob; deleting a set
removes parity only. A parity set never marks a blob healthy — `blob_replicas`
stays the only health record, so keep the scrubber running.

Cost: every shard, data and parity, is its own blob, so a set stores
`(data_shards + parity_shards) / data_shards` times the blob size in shard
bytes (1.25× with the 8 + 2 defaults) on top of the original blob. Shards are
content-addressed, so identical chunks are stored once. The default
`max_blob_bytes` (256 MiB) also bounds repair memory: the whole blob is read to
encode or repair it.

## Logs

`Admin → Logs` reads a bounded in-memory ring buffer (10,000 lines) fed by the
process `tracing` layer. It is lost on restart. Filter by minimum level and
module substring. Tokens, cookies, authorization values and URL userinfo are
redacted before retention; the API is `/api/v1/admin/logs`.
