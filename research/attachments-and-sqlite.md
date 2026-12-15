# Attachments (PDF / Office / OCR / HTML→PDF) and SQLite FTS5 — Rust port research

Reference: `proton-mail-bridge-client` (TS) at `10ce6e2`. Crate versions are the latest
stable on crates.io at the time of research; claims marked *(src)* were checked in the
published `.crate` source, not just docs.

## 1. Recommendations (one per feature)

| Feature | TS today | Rust pick | Pure Rust? |
|---|---|---|---|
| PDF text, per page | `unpdf` 2.2.3 (pdf.js) `getDocumentProxy` + `page.getTextContent()` | **`pdf_oxide` 0.3.78** `PdfDocument::from_bytes` / `page_count` / `extract_text(page)`; fallback `pdf-extract` 0.12.1 `extract_text_from_mem_by_pages` | yes (with `default-features = false`) |
| PDF page image for OCR | `unpdf.extractImages` + `png.ts` encoder | `pdf_oxide` `page_image_handles(page)` (width/height before decode) → `decode()` → `PdfImage::to_png_bytes()`; deletes `png.ts` | yes |
| Hard timeout / memory cap / crash isolation | `child-job.ts` fork + SIGKILL, `--max-old-space-size` | Re-exec own binary (`std::env::current_exe()` + hidden subcommand), payload on stdin, result on stdout pipe, `Child::kill` on timeout | yes (std) |
| DOCX/XLSX/PPTX | hand-written ZIP reader + linear XML scanner | `zip` 9.9 (`default-features=false, features=["deflate-flate2-zlib-rs"]`) + `quick-xml` 0.42 event reader; port the three walkers 1:1 | yes |
| XLSX via `calamine` | — | **Not recommended** (see Traps T9) | yes |
| OCR | external `PROTONMAIL_OCR_COMMAND` via `execFile` | `std::process::Command` (argv, no shell) + temp dir (0600) + timeout + stdout cap | yes (std) |
| HTML→PDF (`export_email` format `pdf`) | headless Chromium `--print-to-pdf` | **Keep the Chromium subprocess** (`std::process::Command`, `process_group(0)`, kill `-pgid`). No pure-Rust option renders sanitised arbitrary mail HTML/CSS faithfully | yes (std + `libc`/`rustix` for `kill(-pgid)`) |
| SQLite + FTS5 | `better-sqlite3` 13.2 (SQLite 3.54.1) | **`rusqlite` 0.44 `features=["bundled","functions"]`** (SQLite 3.55.0) | **no — compiles SQLite C via `cc`**, but links statically, so the single-binary goal still holds |

Rejected:
- `pdfium-render` 0.9.7 — needs Pdfium (C++). Dynamic: ship `libpdfium.{so,dylib,dll}` per target from bblanchon/pdfium-binaries. Static (`static` feature) needs a self-built or third-party `libpdfium.a` + `libc++`/`libstdc++` link; the crate "will not build Pdfium for you". Best extraction quality, highest distribution cost. Source: https://github.com/ajrcarey/pdfium-render#static-linking
- `mupdf` 0.8.0 — C library, **AGPL-3.0** (`Cargo.toml` `license = "AGPL-3.0"` *(src)*). Licence blocker. https://github.com/messense/mupdf-rs
- `hayro` 0.10 — pure-Rust *rasterizer* (Apache/MIT). `hayro-interpret` exposes a `Device` trait with `draw_glyph_run`/`draw_image` and `Glyph::as_unicode()` *(src: `device.rs`, `font/mod.rs`)*, but the README says its API is "only really useful for rendering to PNG or SVG". Text layout would be ours to write. Keep as the option if OCR should read a rendered page instead of the largest image. https://github.com/LaurenzV/hayro
- `lopdf` alone — parser only; `pdf-extract` is the text layer on top of it.
- `printpdf` 0.13 `from_html` — README: "works for basic layouts … still evolving"; azul-layout XHTML subset. Not mail HTML. https://github.com/fschutt/printpdf
- `typst` 0.15 as a library — input is Typst markup, not HTML; would need an HTML→Typst converter. https://github.com/typst/typst
- `genpdf` 0.2.0 — last release 2021-06-17, no HTML input. https://crates.io/crates/genpdf

### Why `pdf_oxide` over `pdf-extract`
- Per-page text, page count, image handles with dimensions before decoding, `to_png_bytes`, `is_encrypted`/`authenticate`, and it tries the empty user password on open (`handler.authenticate(b"")`, `document.rs:1473` *(src)*). Covers every unpdf call the TS makes.
- `pdf-extract` has per-page text and empty-password decrypt (`maybe_decrypt`, `lib.rs:2230` *(src)*) but **no image extraction**; OCR would need raw `lopdf::Document::get_page_images` (`document.rs:929` *(src)*) plus our own DCT/Flate/CCITT decoding.
- Cost: `pdf_oxide` is young (0.3.x, frequent releases), a large dependency tree (`taffy`, `office_oxide`, `image`, `regex`…), and its "100 % pass on 3,830 PDFs" is a vendor claim. Pin the exact version. Default features (`icc` → `qcms`, `legacy-crypto` → `md-5`) are pure Rust; **avoid** `fips` (`aws-lc-rs`, C), `icc-lcms2` (C), `ocr`/`gpu` (`ort` = ONNX Runtime, C++), `rendering` (pulls `system-fonts`). Source: `pdf_oxide-0.3.78/Cargo.toml` *(src)*, https://github.com/yfedoseev/pdf_oxide
- **UNVERIFIED:** text quality vs pdf.js on our corpus. Gate the choice on a golden test (see T1).

## 2. Inventory of the TS code

### PDF — `src/utils/pdf-text.ts`, `pdf-text-worker.ts`
- unpdf APIs: `getDocumentProxy(bytes, {useSystemFonts:false, disableFontFace:true, useWorkerFetch:false, isOffscreenCanvasSupported:false, enableXfa:false, verbosity:0, maxImageSize:20_000_000 when OCR})` (`pdf-text.ts:119`), `pdf.numPages`, `pdf.getPage(n)`, `page.getTextContent()`, `page.cleanup()`, `pdf.loadingTask.destroy()`, `extractImages(pdf, n)` (`:195`). **No `extractText`, no `renderPageAsImage`.**
- Text join: concat `item.str`, `\n` on `hasEOL`, then `/[ \t]+\n/→\n`, `/\n{3,}/→\n\n` (`:208-217`).
- Output: `--- Page N of M ---\n<trimmed text>` joined by `\n\n`; truncation footer naming `PROTONMAIL_PDF_MAX_PAGES` (`:38-47`).
- Limits: `PROTONMAIL_PDF_MAX_MB` default 10 (1–100), `PROTONMAIL_PDF_MAX_PAGES` default 50 (1–2000) (`config-env.ts:475-476`); timeout 30 s in child + 2 s backstop (`:13,:87`); heap cap 512 MB (`:70`); 2 concurrent, queue 16, then `busy` (`:68`); OCR image ≤ 20 Mpx (`:16`).
- Errors: `encrypted` (pdf.js `PasswordException`), `invalid`, `no-text-layer` (no page has text and no OCR image), `timeout`, `busy` (`:50-58,:219-229`).
- Detection `looksLikePdf`: `application/pdf`/`x-pdf`, or `%PDF-` in first 1024 bytes with generic/no type or `.pdf` name (`:60-65`).
- Worker isolation: `child-job.ts` forks Node with empty env, stdio `ignore/ignore/pipe/ipc`, SIGKILL on timeout; Electron falls back to worker threads.

### Callers — `src/services/simple-imap-service.ts`
- `getAttachmentText` dispatch order: PDF → Office → OCR image → plain text (`:2029-2066`).
- PDF + OCR: up to `OCR_MAX_PDF_PAGES=10` text-less pages, OCR each PNG, re-format; OCR failure keeps text pages with `ocrError` (`:2069-2117`).
- Index path (`PROTONMAIL_INDEX_ATTACHMENTS`, default off): no OCR, PDF ≤ 20 pages / 10 s, 8 000 chars per doc, 32 000 per message, page markers stripped, any error → skip (`:147-150,:2161-2196`).
- Export: `findPdfBrowser` + `renderPdf` (`:5218,:5236`).

### Office — `src/utils/office-text.ts`, `office-text-worker.ts`, `zip-reader.ts`
- Formats: **DOCX, XLSX, PPTX only** (no ODT/ODS/ODP, no legacy .doc/.xls) (`office-text.ts:10,:38-42`). Detection by MIME, or by extension when content starts with `PK\x03\x04` and type is generic (`:45-52`).
- Limits: input ≤ 20 MiB, output ≤ 500 000 chars, timeout 10 s, heap 256 MB, 2 concurrent / queue 16 (`:12-14,:62-65`); cell/shared-string ≤ 32 767 chars, attribute ≤ 4 096 (`:17-19`); ZIP: ≤ 5 000 entries, ≤ 32 MiB per entry, ≤ 64 MiB total inflated (`:20`).
- ZIP reader: EOCD scan, rejects ZIP64, only methods 0/8, skips encrypted entries, unsafe names dropped (abs, `\`, NUL, drive, `..`), **first duplicate name wins**, inflate stopped at budget via `maxOutputLength` (declared sizes untrusted) (`zip-reader.ts:43-121`).
- XML: linear scanner; **any `<!` other than comment/CDATA (i.e. a DTD) → `unsupported` error**; only 5 predefined entities + numeric refs; C0/C1 controls (except `\t\n`) stripped; invalid code points → U+FFFD (`office-text.ts:187-323`). Unknown named entities stay literal.
- DOCX: text in `w:t`; `tab`/`br`/`cr` inside runs; `\n` after `p`/`tr`, `\t` after `tc` (`:347-371`).
- XLSX: sheets from `workbook.xml` + rels; `--- Sheet: name ---`; cells tab-joined per row; `t="s"` shared string, `b` → TRUE/FALSE, numbers raw `<v>` (no date formatting); `rPh` phonetic runs skipped (`:375-478`).
- PPTX: slide order from `presentation.xml` `sldId` + rels; `--- Slide i of n ---` (`:482-521`).
- Post-process: trimEnd each line, `\n{3,}`→`\n\n`, trim; empty → `empty` error (`:127-134`).

### OCR — `src/utils/ocr.ts`
- `PROTONMAIL_OCR_COMMAND` (off when unset). `splitCommand`: whole string if it is an existing file, else whitespace split with `'`/`"` grouping, no escapes (`:46-73`).
- Invocation: `<argv...> <tmpdir>/image<ext> stdout`, no shell, `mkdtemp` + file mode 0600, timeout 60 s with SIGKILL, stdout cap 1 000 000 bytes (over → truncated, kept), ENOENT → "not found", stderr first line ≤ 300 chars (`:75-104`).
- Image types: png/jpeg/gif/webp/tiff/bmp (`:26-34`); image ≤ 20 MiB (`:15`).
- `png.ts`: 8-bit gray/RGB/RGBA → PNG, filter 0, `deflateSync`.

### HTML→PDF — `src/utils/html-pdf.ts`
- Not a library: spawns Chrome/Chromium/Edge/Brave (`PROTONMAIL_PDF_BROWSER` absolute path, else per-OS candidate list `:25-44`) with headless/incognito/no-network flags (`:66-90`), own process group, SIGKILL group on timeout 45 s / exit, stderr tail 2 000 chars, verifies `%PDF-` header, removes temp dir with retries (`:92-150`).

### SQLite — `src/services/local-index-service.ts`
- `new Database(path)` → implicit `timeout: 5000` (better-sqlite3 default, `node_modules/better-sqlite3/lib/database.js:40`); chmod 0600 on db/-wal/-shm after open (`:1935-1995`).
- `db.function("FOLD", {deterministic:true}, searchKey)` (`:1940`).
- Pragmas: `auto_vacuum=INCREMENTAL` (+ one-time `VACUUM` if not 2), `journal_mode=WAL`, `foreign_keys=ON`, `synchronous=NORMAL` (`:1958-1969`); `incremental_vacuum` (`:2498`); `data_version` (`:3190`); `integrity_check` (`:1900`).
- FTS5: `messages_fts(email_id UNINDEXED, subject, preview, folder, labels, participants, attachment_names, tokenize='porter unicode61')` (`:2667-2676`). Stored text is `searchKey(...)` (folded + spelled-out variants, newline-joined); query terms are each quoted, OR'd over folded forms, AND'd (`:2895-2930`). `ftsKeyVersion` in `metadata` triggers rebuild (`:2518`).
- `db.transaction(fn)` used for batches (`:2158,:2506,:2531,:2578`).

## 3. Mapping table

| Original (file:line) | Rust |
|---|---|
| `pdf-text.ts:119` `getDocumentProxy(bytes, opts)` | `pdf_oxide::PdfDocument::from_bytes(bytes.to_vec())?` (`document.rs:1087`) |
| `pdf-text.ts:133` `pdf.numPages` | `doc.page_count()?` (`document.rs:4484`) |
| `pdf-text.ts:140-143` `getPage`+`getTextContent`+join | `doc.extract_text(i)?` (`document.rs:5758`, 0-based) → same `[ \t]+\n` / `\n{3,}` cleanup |
| `pdf-text.ts:192-204` `extractImages` + filter ≤20 Mpx + `encodePng` | `doc.page_image_handles(i)?` filter `w*h <= 20_000_000`, max by area, `.decode()?.to_png_bytes()?` (`document.rs:23742`, `images.rs:377,3437`) |
| `pdf-text.ts:222` `PasswordException` | `doc.is_encrypted()` after open + `Error::EncryptedPdf` on extract (`error.rs:136`) |
| `pdf-text.ts:173-188` in-child timeout | Not cancellable in-thread; rely on parent kill |
| `pdf-text.ts:68`, `office-text.ts:62` `JobSlots(2,16)` | `tokio::sync::Semaphore::new(2)` + atomic queue counter (≤16 waiting) → `busy` |
| `child-job.ts` `fork` + IPC + SIGKILL | `Command::new(current_exe()).arg("__extract").env_clear().stdin(piped).stdout(piped).stderr(null)`; `tokio::process::Child::kill` on `tokio::time::timeout`; set `kill_on_drop(true)` |
| `pdf-text.ts:70`, `office-text.ts:64` heap caps | child calls `setrlimit(RLIMIT_AS)` (Linux) via `rustix::process::setrlimit`; see T7 for macOS/Windows |
| `zip-reader.ts:48` `openZip` | `zip::ZipArchive::new(Cursor::new(&bytes))?`; check `len() <= 5000` |
| `zip-reader.ts:92-119` capped inflate | `archive.by_index(i)?` → `.take(budget + 1).read_to_end()`; `> budget` → `too-large` |
| `zip-reader.ts:43-46` `isSafeName` | `ZipFile::enclosed_name()` is close but not identical; keep the TS predicate on `name_raw()` |
| `office-text.ts:187` `scanXml` | `quick_xml::Reader::from_str`; `config_mut().check_end_names = false`; `Event::DocType` → `unsupported` |
| `office-text.ts:295` `decodeXmlText` | `Event::Text` raw + `Event::GeneralRef` (`BytesRef::resolve_char_ref`, five predefined names; unknown → literal `&name;`) + control-char strip + cap |
| `ocr.ts:75-104` `runOcr` | `tempfile::TempDir` (0700) + `OpenOptions::mode(0o600)`; `Command::new(prog).args(..).arg(file).arg("stdout").stdin(null)`; read stdout via `.take(1_000_001)`; `timeout(60s)` → `kill()`; `ErrorKind::NotFound` → "not found" |
| `ocr.ts:46` `splitCommand` | port verbatim (~25 lines); do **not** use `shell-words` (it implements backslash escapes, TS does not) |
| `png.ts:16` `encodePng` | delete; `pdf_oxide` returns PNG. If ever needed: `png` 0.18 crate |
| `html-pdf.ts:92-131` `runBrowser` | `std::process::Command` + `CommandExt::process_group(0)` + `rustix::process::kill_process_group(pid, SIGKILL)`; stdout `Stdio::null()` (MCP owns stdout) |
| `html-pdf.ts:133-150` `renderPdf` | `tempfile::TempDir`, write html 0600, check `%PDF-` |
| `local-index-service.ts:1935` `new Database(p)` | `rusqlite::Connection::open(p)?` (sets busy_timeout 5000 — `inner_connection.rs:91` *(src)*) |
| `:1940` `db.function("FOLD", {deterministic})` | `conn.create_scalar_function("FOLD", 1, FunctionFlags::SQLITE_UTF8 \| FunctionFlags::SQLITE_DETERMINISTIC, ...)` (`functions.rs:490`, needs `functions` feature) |
| `:1958-1962` `db.pragma(...)` | `conn.pragma_update(None, "journal_mode", "WAL")?` etc.; read with `pragma_query_value` (`pragma.rs:166,245`) |
| `:2158` `db.transaction(fn)` | `let tx = conn.transaction()?; …; tx.commit()?` |
| `:2667` FTS5 table | identical SQL; bundled build has `-DSQLITE_ENABLE_FTS5` (`libsqlite3-sys build.rs:207` *(src)*) |
| `:2927` `MATCH ?` | `stmt.query_map(params![match_expr, limit], …)` |
| `:1986` chmod after open | create the file with `OpenOptions::mode(0o600)` before `Connection::open`; SQLite then creates -wal/-shm with the db file's mode (`findCreateFileMode`, sqlite3.c *(src)*) |

## 4. SQLite parity facts

- FTS5 in `bundled`: yes — `libsqlite3-sys` 0.41.0 `build.rs` passes `-DSQLITE_ENABLE_FTS5` *(src)*. https://github.com/rusqlite/rusqlite/blob/master/libsqlite3-sys/build.rs
- Porter: built into FTS5 itself (no flag): https://sqlite.org/fts5.html#porter_tokenizer — `porter` appears 52× in the bundled `sqlite3.c` *(src)*.
- busy timeout: rusqlite `Connection::open` sets `sqlite3_busy_timeout(db, 5000)` (`inner_connection.rs:91` *(src)*); better-sqlite3 default `timeout` = 5000 ms (`lib/database.js:40`). **Parity.**
- WAL: not a default in either; the TS sets it explicitly — keep the pragma.
- Compile-time differences (better-sqlite3 `deps/defines.gypi` vs rusqlite `build.rs`):
  - `SQLITE_DEFAULT_CACHE_SIZE=-16000` (16 MB) in better-sqlite3; rusqlite uses SQLite's default -2000 (2 MB). Add `PRAGMA cache_size = -16000` for performance parity.
  - `SQLITE_DEFAULT_WAL_SYNCHRONOUS=1` in better-sqlite3 — moot, the TS sets `synchronous=NORMAL`.
  - `SQLITE_DQS=0` in better-sqlite3 (double-quoted string literals are errors); rusqlite allows them. Harmless, but a Rust-only SQL typo would pass silently.
  - Both set `SQLITE_DEFAULT_FOREIGN_KEYS=1`.
  - SQLite 3.54.1 (better-sqlite3 13.2) vs 3.55.0 (libsqlite3-sys 0.41). DB file format is compatible both ways.
- Pure-Rust SQLite: none production-ready for FTS5. `bundled` compiles C with `cc` and links statically, so `cargo build --release` still yields one binary; cross-compiling needs a C toolchain per target (`cargo-zigbuild` works).

## 5. Traps

- **T1 PDF text order/whitespace.** pdf.js joins `TextItem.str` in content-stream order with `hasEOL` newlines; `pdf_oxide::extract_text` uses its own "row-aware ordering, inline table rendering, and artifact filtering" (doc comment, `document.rs:5745` *(src)*); `pdf-extract` uses its own space/newline heuristics. Output **will** differ (spacing, column order, hyphenation, ligatures). Build a golden corpus: run the TS `extractPdfTextDirect` over ~30 real attachments, store outputs, diff Rust output by normalised word sequence, not byte-for-byte. Keep the TS `[ \t]+\n` and `\n{3,}` cleanup and the page-marker format exactly — the index strips markers by regex (`simple-imap-service.ts:2183`).
- **T2 Encrypted PDFs.** pdf.js opens owner-password-only PDFs (empty user password) and reads text. Both Rust candidates also try `""`. Only a real user password must map to `encrypted`; check `is_encrypted() && !authenticate(b"")?` rather than `is_encrypted()` alone, or you'll refuse PDFs the TS reads.
- **T3 "no text layer".** TS errors only if *no* page has text *and* no OCR image was found. Pages whose text is whitespace count as empty (`trim()`).
- **T4 Panics.** `pdf-extract` has ~75 `panic!`/`unwrap()` sites in `lib.rs` *(src)*; any young PDF crate can panic, loop, or blow the stack on hostile input. `catch_unwind` doesn't stop infinite loops, OOM aborts, or stack overflow (a stack overflow aborts the process). That's why the subprocess is required, not optional — a crash must not kill the MCP server.
- **T5 Subprocess and stdout.** MCP JSON-RPC runs on the parent's stdout. Children get piped or null stdout, never inherited. `env_clear()` mirrors `child-job.ts` (no secrets in the child); on Windows keep `SystemRoot`.
- **T6 Timeout semantics.** The Office limit counts from job start, not from slot wait (`office-text.ts:96`). The PDF child limit is `timeoutMs`, with the parent kill at `+2000 ms`. Index-path PDFs use 10 s and 20 pages.
- **T7 Memory cap.** `RLIMIT_AS` works on Linux. macOS doesn't enforce `RLIMIT_AS`/`RLIMIT_DATA` for typical allocations (**UNVERIFIED** on this macOS version — test with a 1 GB allocation in the child). Windows needs a Job Object (`windows-sys` `SetInformationJobObject`, `JOB_OBJECT_LIMIT_PROCESS_MEMORY`). Alternative that works everywhere: a counting `#[global_allocator]` in the child that aborts past 512/256 MB — pure Rust, ~30 lines.
- **T8 Zip bombs.** Don't trust `ZipFile::size()` (declared). Enforce the budget on the *inflated stream* with `Read::take(budget+1)`, per entry (32 MiB) and running total (64 MiB), plus `len() <= 5000` before touching entries. Disable `zip` default features: defaults pull `zstd` → `zstd-sys` (C), `bzip2`, `lzma`, `aes-crypto`, `deflate64`, `ppmd` (`zip-9.9.0/Cargo.toml` *(src)*). The TS rejects ZIP64 and methods other than 0/8; with `default-features=false` the crate returns `UnsupportedArchive` for other methods. It does read ZIP64, which the TS rejects — decide whether to keep refusing it. Duplicate names: the TS takes the first. `zip` keys names in an `IndexMap`, and `by_name` may return a different entry (**UNVERIFIED** — iterate `by_index` and keep the first match, plus a test).
- **T9 calamine is not a drop-in.** It formats numbers/dates through styles, reads whole sheets into `Range<Data>`, has no `rPh` skipping, and opens the ZIP itself without our inflate budget. Output would no longer match `--- Sheet: … ---` / raw-`<v>` text. Port the TS walker on `quick-xml` instead.
- **T10 quick-xml vs the TS scanner.** The TS scanner is lenient: unterminated tags end the scan silently, end-tag names aren't checked, and unknown entities stay literal. With quick-xml, set `check_end_names = false` and treat `Error` at EOF as "stop". Handle `Event::GeneralRef` yourself: since 0.37, entity refs arrive as separate events and don't come inside `Text`. Map `Event::DocType` to the `unsupported` error so DTDs are still refused. quick-xml never expands DTD entities, so billion-laughs is safe.
- **T11 Character counting.** The TS caps count UTF-16 code units (`string.length`): 500 000 chars, 32 767 per cell, 8 000/32 000 for the index. Rust `str::len()` counts bytes and `chars().count()` counts scalars. Pick one (scalars) and accept small boundary differences, or count `encode_utf16()` for exact parity. Never slice a `&str` at a byte cap without `floor_char_boundary`.
- **T12 FTS5 tokenizer.** Same SQLite FTS5 code on both sides, so `porter unicode61` tokenises identically. The real risk is `searchKey`/`foldSearchText` (`helpers.ts:793-823`). JS `normalize("NFKD")` + strip U+0300–036F + `toLowerCase()` + the ß/æ/œ/ø/ł/đ/ð/þ/ı map must equal the Rust `unicode-normalization` `nfkd()` + `to_lowercase()` output. Unicode table versions differ between V8 and the crate. A mismatch makes existing indexed rows unfindable. Bump `ftsKeyVersion` on the first Rust release to force one rebuild, or prove equality with a property test over the existing fixtures. `unicode61` `remove_diacritics` defaults to 1, which already folds most accents at token level.
- **T13 FTS query quoting.** Every term is wrapped in `"…"` with `"` doubled; FTS5 keywords (`AND`/`OR`/`NOT`/`NEAR`) only work quoted. Port `searchFtsIds` verbatim. On a MATCH error, the TS returns a warning plus the metadata scan — keep that, not `?`.
- **T14 File permissions.** better-sqlite3 needed a chmod after open. In Rust, create the empty file 0600 first; SQLite copies the db file's mode to -wal/-shm. The chmod pass is still worth keeping for DBs created by the TS version.
- **T15 auto_vacuum.** Setting it on an existing DB is a no-op until `VACUUM` (TS comment `:1943-1957`). Keep the read-back-and-VACUUM-once logic.
- **T16 Chromium.** Keep `--incognito` (Chrome 151 on macOS hangs without it). Don't use `--blink-settings=scriptEnabled=false` (it exits 0 and writes no file). Kill the whole process group, or renderer children survive. Remove the temp dir with retries, because the profile is briefly locked after exit.

## 6. Proposed Cargo dependencies

```toml
pdf_oxide = { version = "=0.3.78" }                 # pin; defaults (icc, legacy-crypto) are pure Rust
zip = { version = "9.9", default-features = false, features = ["deflate-flate2-zlib-rs"] }
quick-xml = "0.42"
rusqlite = { version = "0.44", features = ["bundled", "functions"] }
tempfile = "3"
rustix = { version = "1", features = ["process"] }  # setrlimit, kill_process_group
```

No crate is needed for OCR or HTML→PDF: both stay external programs, as in the TS.

## Sources

- crates.io API (versions, repos): https://crates.io/api/v1/crates/{name}; crate sources from https://static.crates.io/crates/{name}/{name}-{ver}.crate
- pdf_oxide: https://github.com/yfedoseev/pdf_oxide · https://docs.rs/pdf_oxide/0.3.78
- pdf-extract: https://github.com/jrmuizel/pdf-extract · https://docs.rs/pdf-extract/0.12.1
- lopdf: https://github.com/J-F-Liu/lopdf · https://docs.rs/lopdf/0.48.0
- pdfium-render: https://github.com/ajrcarey/pdfium-render · https://github.com/bblanchon/pdfium-binaries
- mupdf-rs: https://github.com/messense/mupdf-rs
- hayro: https://github.com/LaurenzV/hayro
- zip: https://github.com/zip-rs/zip2 · https://docs.rs/zip/9.9.0
- quick-xml: https://github.com/tafia/quick-xml · https://docs.rs/quick-xml/0.42.0
- calamine: https://github.com/tafia/calamine
- printpdf: https://github.com/fschutt/printpdf · typst: https://github.com/typst/typst · genpdf: https://git.sr.ht/~ireas/genpdf-rs
- rusqlite / libsqlite3-sys: https://github.com/rusqlite/rusqlite · https://docs.rs/rusqlite/0.44.0
- SQLite FTS5 tokenizers: https://sqlite.org/fts5.html#tokenizers · DQS: https://sqlite.org/quirks.html#dblquote
- better-sqlite3 compile options: https://github.com/WiseLibs/better-sqlite3/blob/master/deps/defines.gypi · API `timeout`: https://github.com/WiseLibs/better-sqlite3/blob/master/docs/api.md#new-databasepath-options
