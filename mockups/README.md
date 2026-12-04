# LocalWayback UI mockups

Static, hand-built HTML/CSS screens for the archive described in
[`../PLAN.md`](../PLAN.md). No framework, no build step, no external assets.

Serve the folder over HTTP so the theme choice persists across pages:

```
python3 -m http.server 8899
```

Then open `http://127.0.0.1:8899/index.html`. Opening the files directly with
`file://` works for everything except cross-page persistence: Chromium gives
each `file://` document its own storage origin.

## Design direction

**Product.** A self-hosted archive and Wayback Machine that one archivist runs,
where every record has to say where its bytes came from.

**Character.** Exact, catalogue-like, quietly warm.

**World.** The library catalogue and the finding aid: index cards, accession
numbers, a highlighter, ink on paper. Light is the default because the screens
are dense data tables and daylight is how catalogues are read; dark is a
separate, deliberately warm "reading room at night" theme, not an inversion.

**Moments.** Three places get colour and craft, everything else stays quiet:

1. Origin pills and the origin tab.
2. The Wayback capture histogram and calendar.
3. Tier watermark meters and the torrent piece map.

**Signature.** The origin tab: a 3px left edge in the origin colour on every
record (cards, result rows, file rows, comments, calendar days, replay banner).
Together with the text pill it makes origin impossible to miss, which is the
mandatory rule in PLAN §2.4.

**Origin colour logic.** Cool hues mean the bytes came from the Internet
Archive; warm hues mean they were made or supplied locally; slate means a
swarm. Colour never carries the meaning alone — every pill has a text label and
a tooltip with the upstream identifier.

### Why these choices

- Dense over airy: this is an operator tool, not a landing page.
- Serif page titles, sans body, mono for hashes and identifiers. The mono is
  not decoration; every value in it is something you might copy or compare.
- One accent only (highlighter yellow), plus ink blue for links and focus. A
  second accent would compete with the origin colours, which are the actual
  information.
- Squarer radii and 1px borders, because index cards do not float.

## Design system (all in `design-system.css`)

### Tokens

Light is `:root`; dark is `html[data-theme="dark"]`. Components never hardcode a
colour — the whole theme is a token set.

| Role | Light | Dark |
|---|---|---|
| page | `#f4f1ea` | `#171512` |
| card | `#fcfbf8` | `#1f1c18` |
| raised | `#eeeae1` | `#2a2621` |
| sunk | `#e3ded1` | `#363029` |
| ink | `#1f1b16` | `#ece6db` |
| ink-2 | `#585046` | `#c3bbae` |
| ink-3 | `#655d51` | `#a89f92` |
| line | `rgba(31,27,22,.16)` | `rgba(236,230,219,.18)` |
| mark | `#f3dd7e` | `#5c4a12` |
| link / focus | `#1f4570` | `#9cc4ef` |
| ok / bad / warn | green / rust / ochre on pale grounds | brighter foregrounds on deep grounds |

Origin tokens exist in both themes for `ia-item`, `ia-wayback`, `crawl`, `warc`,
`git`, `torrent`, `upload`; see the token block for exact values.

### Theme control

One button in the header: a sun in dark mode (click for light), a moon in light
mode (click for dark). No stored choice means **follow the system**; the first
click pins an explicit choice in `localStorage` (`lw_theme`) and the icon then
shows the next state. `?theme=light|dark` overrides for one page load.

Why a single toggle rather than a three-state segment: the segment was tried
first and read as UI chrome competing with the archive filters. The requirement
is "default to the system, let people switch"; the toggle satisfies it with one
control, and `aria-label`/`title` state exactly what the click will do
("Switch to dark theme"). Resetting to system mode is a settings action, not a
header action — it belongs in user preferences (PLAN §13.7), not here.

The resolved theme is set on `<html data-theme>` before first paint by a small
inline script, so there is no flash of the wrong theme. `theme-color` follows
the resolved `--paper-1`.

### Archived content is never themed

The replayed page, PDFs, images and any artefact preview keep their own colours
in both themes. Only the chrome changes. Thumbnails drawn by us use tokens.

### Type scale

`28/36` serif page title · `20/28` serif section · `16/24` sans section ·
`14/20` body · `13/20` dense rows and hints · `12/16` metadata · `11-12/16`
mono for hashes, IDs and counts.

### Density and rules

4px spacing grid. 32px control height, 36px table row, 44px panel header.
Focus ring is a 2px `--focus` outline with 2px offset. Status is always a text
label; colour is secondary.

### Component inventory

`panel`/`panel-h`/`panel-b`/`panel-f` · `btn` variants · `seg`, `tabs`,
`theme-toggle`, `menu` · `field`, `input`, `textarea`, `check` · `origin`
pills, `status`, `chip`, `label`, `tier` · `tbl`, `files`, `kv`, `meter`,
`bar-stack`, `stat`, `alert` · `card-item`, `result`, `collection-card`,
`thumb-box` · `tl`, `comment`, `attach`, `commit`, `sha`, `diffstat` ·
`histo`, `cal`, `replay-bar`, `replay-frame`, `pieces`, `wave` ·
`dropzone`, `steps`, `upload-row` · `subnav`, `tier-row`, `replica-grid`.

## Screens

### Reader

| File | Shows |
|---|---|
| `index.html` | Archive home: search, collections with origin mix bars, recent items for every origin, on this day, origin coverage, decades, tier summary |
| `search.html` | Results with facet sidebar (origin, verification, kind, decade, collection, storage), active chips, highlighted hits, origin pill and verdict per result |
| `collections.html` | Collection tree, collection cards with counts and bytes, per-collection rules (auto-assign, default tier), recently added |
| `tag.html` | Faceted tag page: facet sidebar, active chips, result rows, co-occurring tags, pagination |
| `item.html` | IA item: preview, per-file digest verdicts, provenance panel, digest comparison, replicas per tier, versions and duplicates, download headers |
| `wayback.html` | Capture timeline (IA vs local crawl), replay banner naming the capturer, calendar, capture list, replayed 1998 page with a missing-asset placeholder |
| `timemap.html` | Memento TimeMap/TimeGate: resolution, capture list, `application/link-format` body, calendar, CDX/WARC interop |
| `git-repo.html` | Repo at a snapshot: snapshot picker, tree, commits, README, issue/PR list including a vanished-upstream entry |
| `git-issue.html` | Issue #42: event timeline, labels, stored attachments, provenance, snapshot notice |
| `git-pr.html` | PR #77: review timeline with changes-requested, CI results at merge time, files changed, labels and people, raw payload link |
| `git-release.html` | Releases with assets, sizes, SHA-256, per-asset state (archived / not archived) and origin |
| `git-wiki.html` | Wiki page rendered from the wiki repo, build instructions, full commit history, provenance |
| `torrents.html` | Torrent index: stats, facets (source, state, content), availability meters, metadata-only vs held, DHT discovery feed, policy note |
| `torrent.html` | Torrent detail: piece map, per-file state, files shared with the archive (dedupe), download policy, trackers/web seeds, peers, seeding opt-in |
| `export.html` | Export scope and format (BagIt, WARC, JSONL, torrent), manifest preview, estimates, recent exports, verification commands |
| `ingest.html` | Four ingest paths with dry runs: Internet Archive, WARC, torrent/magnet, folder — counts, bytes, duplicates and refusals shown before writing |

### Upload

| File | Shows |
|---|---|
| `upload.html` | Chunked progress, new file, exact duplicate, similar item as a version, metadata form, placement preview across tiers |

### Admin

All admin screens share the `cols-side` layout and the same subnav. Nav entries
that belong to screens not yet designed point at the overview anchors.

| File | Shows |
|---|---|
| `admin.html` | Alerts, tier watermarks, job queue, live crawl run, origin coverage, fixity failures |
| `admin-users.html` | Users, roles, quotas with meters, API tokens, quota policy |
| `admin-takedowns.html` | Request queue, apply-takedown panel, tombstone notice preview, policy |
| `admin-audit.html` | Append-only log with filters, entry detail for a fixity mismatch, retention |
| `admin-backups.html` | Schedule, snapshots with verification state, restore drill results, restore procedure |
| `admin-config.html` | TOML editor, validation warnings, live-appliable vs restart-required keys, redacted secrets |
| `admin-logs.html` | Level/module filters, live tail, job logs, sinks and redaction rules |
| `admin-blob.html` | Blob identity (blake3/sha256), replicas per tier, referencing items, maintenance actions, raw peek |
| `admin-crawl.html` | Seeds, live run with budgets, host table (robots, delay, circuit), new-seed scope, dry-run result, politeness |
| `admin-integrity.html` | Fixity failures, quarantine, orphans, doctor report, scrub schedule |
| `admin-torrents.html` | DHT crawler state, blocklist, bandwidth, content holdings, seeding policy |

## Verified

- Every screen rendered in the in-app Chromium at 985px and 1163px widths and
  checked for horizontal overflow: none, including the six-item main nav and
  the admin subnav.
- Automated audit over all 28 screens in **both themes**: no clipped panel,
  header, footer or table container; all sampled text pairs meet contrast
  targets — body ≥ 12:1 light / ≥ 12:1 dark, muted and hints ≥ 4.8:1, links
  ≥ 4.5:1 on page and card, origin pill text ≥ 5.6:1, status pills ≥ 4.5:1.
- Theme toggle exercised over HTTP: sun/moon swap, `aria-label` updates, choice
  persists across navigation, no stored choice follows `prefers-color-scheme`,
  no flash of the wrong theme.
- All internal links resolve; tags balance; no emoji; no external requests.

## Known gaps for the implementer

- Mockups only. The sprite, header and theme script are repeated in each file
  because there is no template step. In `askama`, move them into the base
  template and keep the tokens as the single source of colour.
- The replayed 1998 page is a styled `div`. The real replay is a sandboxed
  iframe on a separate origin with the shadow-DOM `<lw-replay-bar>` from PLAN
  §8.3. The banner shows what that component must say.
- Not designed as separate screens: per-file diff view inside a PR, a git
  release asset detail, search grid layout, and mobile layouts. The CSS only
  collapses columns at 1240/1040px.
- `upload.html` and `ingest.html` overlap by design: one is the quick path, one
  is the operator path with dry runs. Confirm both are wanted in the nav.
- Thumbnails are SVG stand-ins. Real thumbnails are derivatives (PLAN §12) and
  can be missing, so an empty-thumbnail state is still needed.
- "Held on" counts treat an evicted hot replica as `missing` in the data model
  but call it "evicted" in the UI. Keep that wording.
- Verdict wording for local origins is `not published` / `not checked` because
  there is no upstream digest. Confirm with the product owner.
- Mock figures, identifiers and people are invented but consistent across
  screens.

## Coverage

`COVERAGE.md` maps every PLAN surface — reader routes, admin pages, ingest
paths, policies — to the screen that demonstrates it, including deliberate
deferrals.
