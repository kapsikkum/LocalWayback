# Plan → mockup coverage

Every surface named in `../PLAN.md`, and where it is demonstrated. `—` means
deliberately not designed as a screen yet; the reason is in the last column.

## Reader surface (PLAN §2.1)

| Plan surface | Screen | Notes |
|---|---|---|
| `/` archive home | `index.html` | search, collections, recent, on this day, origin coverage, tiers |
| `/items/{id}` | `item.html` | preview, provenance, digest verdicts, replicas, versions |
| `/collections/{slug}` | `collections.html` | tree, cards, rules, recently added |
| `/tags/{tag}` | `tag.html` | facets, co-occurring tags, origin pills, pager |
| `/search` | `search.html` | facets, chips, highlights, verdicts |
| `/web/` capture lookup | `wayback.html` | histogram, calendar, capture list |
| `/web/{ts}/{url}` replay | `wayback.html` | replay banner, replayed page, missing-asset placeholder |
| `/web/timemap`, `/web/timegate` | `timemap.html` | link-format, calendar, resolution, interop |
| `/git/{src}/{repo}` | `git-repo.html` | snapshot picker, tree, commits, PR/issue list |
| `/git/.../issues/{n}` | `git-issue.html` | timeline, labels, attachments, provenance |
| PR / pull request detail | `git-pr.html` | review states, CI at merge, files changed |
| Releases | `git-release.html` | assets, checksums, archived/not-archived |
| Wiki | `git-wiki.html` | rendered page, history, provenance |
| `/torrents` | `torrents.html` | index, facets, availability, discovery feed |
| `/torrents/{infohash}` | `torrent.html` | piece map, files, dedupe, policy, peers |
| `/export/...` | `export.html` | BagIt/WARC/JSONL/torrent, manifest, estimates |
| Upload | `upload.html` | progress, duplicate, version, placement |

## Ingest (PLAN §7, §8.5, §10)

| Plan surface | Screen | Notes |
|---|---|---|
| IA item / search / CDX ingest + dry run | `ingest.html#ia` | counts, bytes, torrent found, digest check |
| WARC import + record indexing | `ingest.html#warc` | dropzone, origin, index option |
| Torrent / magnet add + policy | `ingest.html#torrent` | dedupe preview, blocklist warning |
| Folder import + diff | `ingest.html#folder` | new/duplicate/too-large/unreadable |
| Upload protocol | `upload.html` | chunks, duplicate, derived placement |
| Crawl seeds, scope, dry run | `admin-crawl.html` | seed table, scope panel, dry-run result |
| Crawl live run + budgets | `admin-crawl.html`, `admin.html` | counters, pause/cancel, host circuits |
| Host politeness / robots / blocks | `admin-crawl.html` | host table, robots cache note |
| DHT discovery + filters + blocklist | `admin-torrents.html` | caps, blocklist, bandwidth |
| Torrent fetch policy + seeding | `torrent.html`, `admin-torrents.html` | metadata/files/all, seeding off |

## Categorisation, search, previews (PLAN §11, §12)

| Plan surface | Screen | Notes |
|---|---|---|
| Origin badges and provenance panel | `item.html`, all result rows | mandatory §2.4 |
| Digest verdicts (verified/mismatch/…) | `item.html`, `admin-audit.html` | per-algorithm expectations |
| Facets and namespaced tags | `tag.html`, `search.html` | `year:`, `format:`, `source:` |
| Collection rules | `collections.html` | conditions → actions, dry-run state |
| Search results + saved search hook | `search.html` | saved-search editor not designed |
| Media previews (image/audio/video/pdf/text/archive) | `item.html`, `git-repo.html` | waveform, PDF, tree; not one screen per type |
| Preview fallback / missing asset | `wayback.html` | "not archived" placeholder |

## Admin (PLAN §13)

| Plan surface | Screen | Notes |
|---|---|---|
| Overview, tier watermarks, jobs, fixity | `admin.html` | includes live crawl + origin coverage |
| Storage tiers and placement | `admin.html` | tiers panel; placement editor not a separate screen |
| Jobs queue and detail | `admin.html#jobs` | detail drawer not designed |
| Blob inspector | `admin-blob.html` | identity, replicas, references, raw peek |
| Integrity, quarantine, orphans, doctor | `admin-integrity.html` | scrub schedule, heal actions |
| Users, roles, quotas, tokens | `admin-users.html` | quota meters, role matrix |
| Takedowns | `admin-takedowns.html` | queue, apply panel, tombstone preview |
| Audit log | `admin-audit.html` | filters, entry detail |
| Backups and restore drill | `admin-backups.html` | snapshots, verification, runbook |
| Config editor | `admin-config.html` | live vs restart-required, redacted secrets |
| Logs | `admin-logs.html` | tail, job logs, redaction |
| Crawler admin | `admin-crawl.html` | seeds, hosts, budgets, kill switch |
| Torrents and DHT admin | `admin-torrents.html` | DHT state, blocklist, bandwidth |
| Wayback admin (URL inspector, policy) | `wayback.html`, `timemap.html` | inspector as a separate admin page `—` |
| Git sources admin | `admin.html#git` | source CRUD screen `—` |
| Notifications | `—` | settings are a form, not a screen; plan §13.10 |
| Metrics / Prometheus | `admin.html` | stat strip only; no chart page |

## Operations and policy made visible

| Plan rule | Where |
|---|---|
| Origin set at ingest, immutable | `item.html` panel, `admin-audit.html` correction entry |
| Archived copy never masquerades as original | item title line, replay banner |
| Archived content never re-themed | `wayback.html` replayed canvas keeps its colours |
| Status never colour-only | every pill has text; verified in both themes |
| Two-phase destructive actions | `admin-blob.html` delete, `admin-takedowns.html` apply |
| No silent deletion | `admin-takedowns.html` tombstone notice |
| Dedupe across sources | `torrent.html` shared-files panel, `upload.html` duplicate |
| Fixity mismatch is never auto-repaired | `admin-integrity.html`, `admin-audit.html` |
| Seeding and payload fetch are opt-in | `torrent.html`, `admin-torrents.html` |
| Blocklist before metadata | `admin-torrents.html` |
| Budgets are hard stops, not failures | `admin-crawl.html` |

## Deliberate deferrals

| Not designed | Reason |
|---|---|
| Collection detail page | `collections.html` already shows rules and a tree; a dedicated page can reuse those panels |
| Search grid layout | result rows carry more information; grid is a preference |
| Saved searches / RSS pages | settings-level UI, no unique layout |
| Job detail drawer | `admin.html#jobs` shows the table; detail is a panel |
| Storage placement rule editor | simulation UI needs real policy grammar; plan §6.4 owns it |
| Git source CRUD | form-only, reuses `admin-config` controls |
| Wayback admin URL inspector | `timemap.html` already shows resolution; admin view duplicates it |
| OAI-PMH / JSONL export screens | `export.html` covers the flow; format list is a select |
| Per-file PR diff | diff viewer needs a real renderer, out of mockup scope |
| Mobile layouts | desktop operator tool; CSS collapses columns but no phone design |
| All preview types individually | one item screen demonstrates the container contract |
