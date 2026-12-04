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

## Backups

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

### Restore (manual, CLI only)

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

## Logs

`Admin → Logs` reads a bounded in-memory ring buffer (10,000 lines) fed by the
process `tracing` layer. It is lost on restart. Filter by minimum level and
module substring. Tokens, cookies, authorization values and URL userinfo are
redacted before retention; the API is `/api/v1/admin/logs`.
