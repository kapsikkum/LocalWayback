# Preview and derivative engine

`crates/preview` (`localwayback-preview`) turns an archived blob into cached
derivative files plus metadata. It has **no HTTP, no database and no policy**:
the server supplies a stream and sniffed metadata, then serves or records the
result. Derivatives are always regenerable and may be deleted at any time.

## API

```rust
use localwayback_preview::{
    BlobReader, Kind, PreviewConfig, PreviewRequest, PreviewService, ToolPaths,
};

// Once at startup.
let mut config = PreviewConfig::new("/srv/archive/derived");
config.cache_bytes = 8 * 1024 * 1024 * 1024;
config.max_input_bytes = 256 * 1024 * 1024;
config.concurrency = 2;
config.tools = ToolPaths::discover(); // or pin absolute paths
let previews = std::sync::Arc::new(PreviewService::new(config)?);

// On an ingest job, after the blob is durable.
let request = PreviewRequest {
    blob_hash: &blob_hash,          // exactly 64 hex characters
    mime: &sniffed.mime,            // e.g. "image/jpeg"
    media_kind: &sniffed.media_kind,// core MediaKind string, e.g. "image"
    filename: sniffed.filename.as_deref(),
    size: blob_size,
};
let records = previews
    .render(&request, BlobReader::from_file(staged_path).await?)
    .await?;

// On a reader request.
if let Some(record) = previews.cached(&blob_hash, Kind::ImageThumb256).await? {
    // stream record.path, with record.mime, record.width/height and text.
}

// On blob deletion / GC.
previews.purge_blob(&blob_hash).await?;
```

`BlobReader` wraps any `tokio::io::AsyncRead + Send`. `PreviewService` is
`Send + Sync`; build it once and share it behind an `Arc`.

### Types

- `PreviewConfig`: derived directory, cache byte budget, input byte cap,
  per-render timeouts, tool paths, concurrency, text cap and archive limits.
  `PreviewService::new` validates it and canonicalises `derived_dir`.
- `PreviewRequest<'a>`: hash, MIME, media kind, optional filename and declared
  size. The hash must be 64 hex characters; filenames are only used for
  extension detection, never for path construction.
- `DerivativeRecord`: kind, final path, bytes, static MIME, optional image
  dimensions, optional extracted text and a JSON `meta` object.
- `Previewer`: `id()`, `supports(&PreviewRequest)`, `kinds()` and
  `async render(StagedInput) -> Result<Vec<DerivativeRecord>>`.
- `StagedInput`: the stream is spooled once into
  `<derived>/tmp/render-*/input.bin` under a hard byte cap, plus a private work
  directory for previewer output. Removed on drop.

## Registry order

The first previewer whose `supports` returns true wins. Fallback is last and
claims everything.

| # | id | Derivative kinds | Needs a sidecar |
|---|---|---|---|
| 1 | `image` | `image_thumb_256`, `image_thumb_1024` | no |
| 2 | `video` | `video_poster` | `ffmpeg` |
| 3 | `audio` | `audio_waveform` | `ffmpeg` |
| 4 | `pdf` | `pdf_page_1`, `pdf_text` | `pdftoppm` / `pdftotext` |
| 5 | `markdown` | `markdown_html` | no |
| 6 | `text` | `text_highlight` (text **and** code) | no |
| 7 | `archive` | `archive_tree` (zip, tar, tar.gz) | no |
| 8 | `epub` | `epub_content` | no |
| 9 | `warc` | `warc_records` (plain WARC only) | no |
| 10 | `fallback` | `fallback_peek` | no |

If a sidecar is unconfigured or not executable, its previewer does **not**
claim the input, so the item degrades to a later previewer (usually fallback)
instead of producing an error. Sidecar failures and render timeouts surface as
typed errors; the server records them per item and does not retry forever.

### What each previewer produces

- **image**: 256 px and 1024 px longest-edge thumbnails, EXIF orientation
  applied. Alpha is preserved and encoded as PNG; other images become JPEG
  (quality 82). JPEG, PNG, WebP, GIF and BMP decode. Declared dimensions and
  byte size are checked before decoding.
- **video**: one poster frame at 1 s (or 10% of duration for videos ≥ 10 s),
  scaled to fit 1024 px and encoded as JPEG. Metadata: duration, source
  dimensions, codecs, container.
- **audio**: an 800×120 waveform PNG via `showwavespic`. Duration/codec/sample
  rate come from the ffmpeg banner. ID3/Vorbis tags are deliberately **not**
  extracted (`tags: null`), as allowed by the plan.
- **pdf**: page 1 at 96 dpi via `pdftoppm` when present, and text via
  `pdftotext -layout` bounded to 1 MiB. Either derivative can be produced
  without the other.
- **text/code**: UTF-8 strict read, display cap 1 MiB, `syntect` highlighting
  capped at 256 KiB of input with a 2 s wall-clock budget checked between lines.
  On budget expiry the partial spans are discarded and the whole display text is
  escaped instead (`highlighted: false`, `highlight_timeout: true`). Each
  fragment is HTML-escaped **before** it is wrapped in a `<span>`, so input can
  never become markup. Unknown languages are escaped without spans. Highlight
  work, markdown render/sanitise, archive tree assembly and hex fallback all run
  in `spawn_blocking`, never on the async executor.
- **markdown**: `pulldown-cmark` → `ammonia` sanitisation with relative URLs
  denied. Invalid UTF-8 falls back to a bounded, escaped `<pre>` view.
- **archive**: entry tree with path, size, compressed size, depth and directory
  flag. Zip reads the central directory only. Tar/tar.gz streams headers and
  skips payloads. Unsafe entries are skipped and reported; bomb violations abort
  the render.
- **epub**: OPF manifest + spine, chapter title and plain text, bounded per
  chapter and in total.
- **warc**: plain `.warc` record list with type, target URI, byte offset and
  record/payload length. `.warc.gz` is intentionally not claimed: offsets in a
  decompressed stream are not file offsets. It falls back to a hex peek.
- **fallback**: size/MIME/kind plus the first 4 KiB as a hex dump and printable
  text. Always available.

## Cache layout

```
<derived>/
  image_thumb_256/<blob-hash>/<params-hash>.png|jpg
  image_thumb_256/<blob-hash>/<params-hash>.meta.json
  ...
  tmp/render-<random>/input.bin       # staging, same filesystem
```

- `blob-hash` is the lower-cased 64-hex blob id. Nothing else is accepted.
- `params-hash` is the first 16 hex characters of a BLAKE3 hash over the kind's
  versioned parameter descriptor (`Kind::params`). Changing encoder parameters
  changes the path, so stale files are never reused.
- The derivative path is always `<kind>/<hash>/<params>.<ext>`. The companion
  `<params>.meta.json` stores the kind, parameter hash, MIME, dimensions, text
  and JSON metadata. `cached` resolves the extension through the sidecar, so
  PNG/JPEG variants work; entries from an older parameter hash are ignored.
- Previewers write into the render's work directory. On success the service
  `rename`s each file into the cache (atomic on the same filesystem, with a
  copy+rename fallback for `EXDEV`) and only then writes the metadata file the
  same way. On any failure, every kind claimed by that previewer for that blob
  is removed from both the index and disk before the error is returned.
- The index is rebuilt by scanning `*.meta.json` at startup. A cache entry whose
  derivative is missing, has the wrong size, or has mismatched metadata is
  dropped and re-rendered.
- After a commit, least-recently-used entries are evicted until `cache_bytes`
  fits. Records produced by the current render are protected. A single
  derivative larger than the budget is kept rather than evicted immediately.
- `purge_blob` removes all kind directories for the hash.

## Guards

| Guard | Default |
|---|---|
| Input size (declared and streamed) | `max_input_bytes`, 2 GiB |
| Image declared pixels | 64 MP |
| Image decoder allocation | `max_pixels * 8`, at least 64 MiB |
| Text / PDF text / EPUB chapter display | 1 MiB |
| Syntax highlighting | 256 KiB input, 2 s budget |
| EPUB total text | 4 MiB, max 500 chapters |
| Archive entries | 50,000 |
| Archive declared uncompressed total | 4 GiB |
| Archive compression ratio | 100:1 (entry and archive) |
| Archive path depth | 16 components |
| Archive rejected-entry reporting | 200 |
| WARC records / header | 20,000 / 256 KiB |
| Render timeout | 10 s (120 s video poster, 30 s PDF) |
| Concurrency | `concurrency` semaphore; queue wait 60 s |
| Sidecar stdout / stderr | 64 KiB – 1 MiB, drained continuously |

Traversal (absolute names, `..`, Windows drive prefixes), NUL bytes and
over-deep paths are rejected. For zip those entries are skipped and listed in
`rejected`; for tar they are skipped likewise. Ratio/size/count violations abort
with `PreviewError::ArchiveBomb`.

## Sidecar safety

- Executable paths come from `PreviewConfig.tools` and must be absolute.
- Invocations are `Command` argument arrays only. No shell, no inherited
  user-controlled arguments; only staging paths and fixed flags.
- stdin is `/dev/null`; stdout/stderr are piped and drained with caps so a
  chatty child cannot fill a pipe or grow memory without bound.
- Every child starts in a new process group and has `kill_on_drop(true)`.
  Timeouts send `SIGKILL` to the group, reap the child, and a drop guard repeats
  the group kill if the render future is cancelled.
- `tesseract` is accepted in config and checked for absoluteness but reserved
  for a future OCR previewer; it does not run today.

## Server integration points

1. **Startup**: construct `PreviewService::new(config)` once, store it in shared
   state. Map `[previews]` config to `PreviewConfig`; either pin absolute tool
   paths or call `ToolPaths::discover()`.
2. **Ingest job** (`preview_render` or inside the post-commit ingest job):
   build `PreviewRequest` from `items`/`blobs` rows, open a `BlobReader` from the
   storage backend (`StorageBackend::get_stream`), call `render`. Persist
   `DerivativeRecord.meta` if the UI needs it; the files are the cache.
   A failed render should be recorded on the item so a poison file is not
   retried indefinitely.
3. **Reader request**: call `cached(blob_hash, kind)`. On `Some`, stream
   `record.path` with `record.mime`, using `record.width/height` for `<img
   width height>` and `record.text` for text panels. On `None`, enqueue a
   render job and show the fallback/metadata until it completes.
4. **GC / blob delete**: call `purge_blob(blob_hash)` after the blob's last
   replica is gone. Derivatives are never part of the archive tier.
5. **Admin**: expose cache size and per-kind counts by walking `derived/`, or add
   a small accounting method later; no DB rows are required.

## Known limitations

- AVIF is not decoded in this build (`image` has no AVIF decoder enabled); AVIF
  files fall back to the hex/printable peek. SVG is deliberately excluded.
- Audio tags are not extracted; only waveform and ffmpeg banner metadata.
- `.warc.gz` is not indexed; it falls back to the peek. A gzip-aware indexer can
  be added without changing the service contract.
- PDF page and text previews require poppler tools; without them PDFs fall back.
  7z and other archive formats are not claimed.
- `tesseract` is reserved for a future OCR previewer and is currently unused.

## Test coverage

`cargo test -p localwayback-preview` runs 41 tests (30 unit, 11 integration):

- image: 4000×3000 generated checkerboard, two thumbnail sizes, EXIF
  orientation mapping, deterministic bytes across purge/re-render, cache hit
  without rewrite.
- text: 1 MiB fixture containing `<script>`, escaped HTML, no raw script,
  truncation reported; 1 MiB Python-like input renders under 5 s in debug and
  reports a capped/plain highlight; a 4 KiB Rust file still highlights and is
  byte-deterministic across purge/re-render.
- archives: zip with three files plus a traversal entry, tar.gz tree, crafted
  high-ratio zip bomb, entry-count limit, tar traversal.
- PDF: byte-wise single-page fixture. With neither poppler tool installed the
  render falls back to a hex peek; with both installed it checks text and
  deterministic page bytes.
- EPUB: generated container/OPF/chapter zip.
- Cache: LRU eviction, purge removes files, invalid hashes rejected, every
  record path stays under `derived_dir`.
- Sidecar: sleeping fake sidecar killed on timeout, capped-but-drained output.
- Optional: audio waveform test runs when `ffmpeg` is on `PATH`, otherwise it
  prints a skip message and passes.

No test requires an external binary. Tests that exercise sidecars skip
themselves when the tool is unavailable.
