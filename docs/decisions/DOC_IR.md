# Decision: structured document IR adapters (S2-11, Phase 2 spike)

Status: accepted for Phase 3 (spike complete, 2026-12-22).

This note records the mandatory Phase 2 spike for SCAS ingestion: the
structured document IR model, pure-Rust DOCX parsing, the PDF backend
comparison (PDFium vs pure-Rust `lopdf`), AIS ruling-line / ETSI heading /
Verzeichnisse feasibility findings, the `.doc` -> `.docx` `soffice` boundary,
and the Phase 3 integration and real-document validation plan.

## Decision

- **DOCX** is parsed in-process in pure Rust with `zip` (existing workspace
  dependency) for safe in-memory container handling and `quick-xml` for
  WordprocessingML (`word/document.xml` and optional `docProps/core.xml`).
  No pandoc, Python, Node, or external command is involved.
- **PDF** uses a pure-Rust `lopdf` content-stream adapter as the default
  backend for Phase 3 and CI. PDFium is not available in the offline build/CI
  environment and cannot be assumed as a runtime shared library; the `lopdf`
  prototype proved the required fixture gates (positioned text tokens, ruling
  lines, AIS strike/underline classification, ETSI headings/fields and
  Verzeichnisse spec/version rows) with no native system dependency. PDFium
  remains the preferred higher-fidelity backend if a deployment later provides
  the library and the real-document M-doc gate exposes gaps that the pure-Rust
  adapter cannot close cleanly; the adapter boundary keeps that swap local.
- **Legacy `.doc`** conversion stays behind an optional fixed-argv `soffice`
  boundary (`--headless --norestore -env:UserInstallation=file://<profile>
  --convert-to docx --outdir <dir> <doc>`) with a private temporary profile,
  hard timeout/process-group kill, output validation and atomic rename.
  Real LibreOffice `.doc` conversion is **not** exercised in tests and remains
  a manual M-doc check before cutover.

### Chosen crates and versions

| Concern | Crate | Version / features |
| --- | --- | --- |
| DOCX ZIP container | `zip` | `9.10.0`, workspace features `deflate-flate2-zlib-rs` |
| DOCX XML | `quick-xml` | `0.43.0` |
| PDF parsing/content streams | `lopdf` | `0.48.0`, `default-features = false` (no `chrono-clock`/`rayon`) |
| IR/envelope serialization | `serde` / `serde_json` | existing workspace versions (`serde_json` test-only) |
| Converter process boundary | `rustix`, `url`, `tempfile` | existing workspace versions |
| Shared IR modules | `glue-scas::{ir,docx,pdf,doc_convert}` | new additive modules; existing read-path APIs unchanged |

All new dependencies are pure-Rust crates (no pkg-config/native libraries
added). `Cargo.lock` pins exact versions and all new transitive crates.
`#![forbid(unsafe_code)]` is preserved.

## Structured IR model (`crates/glue-scas/src/ir.rs`)

`DocumentIr` (`schema_version = 1`) is pure data (`Clone`, `Debug`,
`PartialEq`, `Serialize`/`Deserialize`):

- `DocumentMetadata { title, section_count, page_count }`;
- `blocks`: `Heading { level, text, number, range }`,
  `Paragraph { text, style, label, value, runs, range }`,
  `PageBreak { page }`, `Table { rows, range }` where `rows` hold
  `IrTableCell { text, label, value, row, col }`;
- `tokens`: `PositionedToken { text, x, y, width, height, page, font,
  font_size, mark }` with PDF user-space coordinates (origin bottom-left;
  `y` is estimated glyph-box bottom, `height` is font size);
- `rulings`: `RulingLine { x1, y1, x2, y2, page }`.

`IrRange` is the byte range in `DocumentIr::plain_text()` (blocks joined by
newlines) plus the 1-based page. Helpers reconstruct plain text
(`plain_text`) and a Markdown debug/export view (`markdown`), list headings
(`headings`), extract legacy-style labeled fields from paragraphs/table cells
(`fields`), reconstruct reading-order lines from tokens (`lines`), classify
AIS token marks from rulings (`classify_token_marks`), derive AIS
baseline/refined/plain text and spans from tokens (`ais_field_from_tokens`),
and extract Verzeichnisse rows (`extract_verzeichnisse_versions`). Typed
`IrError` covers I/O, corrupt/unsafe/oversized ZIP, missing DOCX parts,
malformed XML and invalid/truncated PDF.

The IR keeps the pragmatic layout data the legacy pipeline obtained from
Markdown + PyMuPDF drawings. Markdown is only a debug/export view; the
canonical intermediate is this typed IR.

## DOCX parsing approach

1. **Safe in-memory ZIP handling.** `parse_docx_with_limits` enforces entry
   count, per-member and total uncompressed size, compression ratio and member
   name length. Member names are validated before use: empty/absolute paths,
   parent traversal (`.`, `..`), backslash, NUL, colon and repeated separators
   are rejected; symlinks/special file modes, encrypted members and duplicate
   names are rejected; every regular member is actually read within limits
   (verifying CRC) before parsing. No files are extracted to disk.
2. **XML parsing.** `quick-xml` builds a small namespace-local DOM (local names
   such as `p`, `r`, `t`, `tbl`, `tr`, `tc`, `pStyle`, `b`, `i`, `strike`, `u`),
   resolving text/entities and attributes. Malformed XML returns `IrError::Xml`.
3. **Body extraction.** Paragraphs collect runs with bold/italic/strike/
   underline flags and `pStyle`/`rStyle`; `Heading1`..`Heading6`, `Title`
   and `Subtitle` (plus `outlineLvl`) map to heading levels. `w:br
   w:type="page"` emits `PageBreak` blocks; consecutive runs with identical
   formatting merge. Tables (`w:tbl` -> `w:tr` -> `w:tc`) become table rows and
   cells with row/col indices; cell and paragraph text use the known legacy
   `Label: value` extraction (`Requirement Name`, `Test Name`, `Purpose`,
   `Execution Steps`, etc.). Optional `docProps/core.xml` supplies the title.
4. **Fixtures.** `fixtures/scas/ir/docx_sample.docx` and
   `docx_sample.ir.json` replay headings, styled runs, labels, page break,
   table and metadata exactly; malformed XML, corrupt/truncated ZIP,
   traversal/absolute paths, missing `word/document.xml` and ZIP limits are
   covered by typed-error tests.

## PDF backend comparison and decision

| Backend | Status in spike environment | Pros | Limitations / cost |
| --- | --- | --- | --- |
| PDFium Rust bindings | Not available: no `libpdfium` in the offline environment (`ldconfig` found none), would require bundling/downloading a native PDFium binary and native linking in CI/Nix | Mature layout/text engine, accurate char bboxes and font/CMap handling, drawing extraction similar to PyMuPDF | Native dependency/binary provenance, platform builds, larger closure, network/bundle step; not usable in offline CI without vendoring |
| `lopdf` + small content-stream extractor (spike) | Chosen; pure Rust, builds offline, no system library | Parses PDF objects/page trees/streams, reveals `Tj`/`TJ`/`Tm`/`Td`/`'`/`"` text and path painting (`m`/`l`/`S`, `re`/`f`) ops; exposes font dictionaries and `Encoding`/`ToUnicode` decoding via `lopdf`; easy to bound page content/token counts | Prototype metrics are estimated (0.5 em/char), no full glyph widths, transforms/CTM and Form XObjects are not applied, table reconstruction is line-based, CID/CMap support is only what `lopdf` decodes; complex layout needs Phase 3 hardening |
| `pdf-extract` (`0.12.1`) | Evaluated and not adopted for this path | Convenience text extraction helper | Text-oriented API; does not expose the ruling-line/path geometry needed for AIS and would still need a separate content-stream/ruling extractor. `lopdf` directly provides both text and drawing operators |

**Evidence from the spike:** the synthetic fixtures under `fixtures/scas/ir/`
are parsed end-to-end by the `lopdf` adapter with exact golden JSON replay:
`ais_sample.pdf` produces 13 positioned tokens, 2 rulings (one filled rect,
one stroked line) and exact `strike`/`underline` marks; `etsi_sample.pdf`
drops the Helvetica-Bold 9 running header/footer and reconstructs five
headings plus flattened fields; `verzeichnisse_sample.pdf` yields the four
expected `spec/version` rows and ignores decoy rows outside chapter
`3.1.2.5.5`. The fixture PDFs use standard-14 Type1 fonts (`Helvetica`,
`Helvetica-Bold`, `Times-Roman`) with WinAnsi encoding, matching the common
ETSI/AIS/Verzeichnisse cases; the prototype also handles `TJ`, `Tm`, `Td`,
`TD`, `T*`, `'` and `"` text operators and estimates horizontal widths from
font size.

**Decision:** use the pure-Rust `lopdf` adapter as the Phase 3 default so
ingestion works in the Nix sandbox and offline CI with no native PDF library.
Keep PDF parsing behind the adapter/module boundary: if the real-document
M-doc gate (below) shows that font metrics, CMaps, rotated text or complex
table geometry make parity unattainable, add an optional PDFium backend
configured at deployment time rather than replacing the IR or parser.

### AIS ruling-line / baseline findings

- Thin ruled geometry is recoverable from content streams: filled thin rects
  (`re f` -> height `< 2 pt`) and stroked horizontal segments (`m`/`l`/`S` ->
  line width `< 2 pt`) become `RulingLine`s after the legacy filters
  (width > 3 and <= 480 pt; exclude top 8% / bottom 6% header/footer bands).
- Classification mirrors `ais_extractor._char_mark` using the token glyph box
  (font size height, bottom at baseline - 0.2 em): a ruling covering the
  token's horizontal centre at 35-75% from the top is `strike`, at 75-120% is
  `underline`. Synthetic fixture assertions confirm the struck phrase becomes
  `strike` and the underlined phrase becomes `underline`.
- `ais_field_from_tokens` derives `plain` (all text), `baseline` (underline
  runs removed), `refined` (strike runs removed) and marked spans with token
  and baseline offsets, matching the legacy `_build_field` contract on the
  fixture (`baseline` keeps "old thing" and drops "extra thing"; `refined`
  does the opposite). The fixture keeps phrase-level text tokens, so output is
  deterministic; real PDFs will have per-glyph/per-fragment tokens and need
  Phase 3 checks for word joining/font widths and wrapped field lines.
- Ruling detection depends on exact bbox geometry; estimated 0.5 em widths are
  sufficient for fixture coverage checks but real AIS/BSI pages should be
  replayed against real fixtures before cutover.

### ETSI headings/fields findings

- ETSI NFV-SEC headings are identified by Helvetica font family and size
  thresholds (>=17.5 pt level 1, >=15.5 level 2, >=13.5 level 3, >=11.5 level
  4, >=10.5 level 5), matching `etsi_ingest._line_kind`; running headers and
  footers (all bold runs at <= 9.5 pt) are dropped. Consecutive same-level
  heading lines merge (number + wrapped title), and `Annex` headings map to
  level 5 to preserve the legacy parser's stop marker.
- Body label lines (`Requirement Name:`, `Test Name:`, `Purpose:`,
  `Execution Steps:`, `Expected Results:`, `Expected format of evidence:`,
  etc.) flatten continuation lines until the next heading/label; preamble
  labels (`Test case:`, `Procedure and execution steps:`) are dropped. The
  synthetic ETSI fixture verifies wrapped Requirement Name, label-only Test
  Name, all fields, appendix heading and header/footer exclusion.
- Limitations: font-family/size detection assumes the Helvetica/Times naming
  used by these PDFs; embedded subset fonts without clear `BaseFont` metrics,
  rotated headings, multi-column layouts or headings split across pages need
  Phase 3 validation.

### Verzeichnisse table findings

- Positioned tokens reconstructed into lines with gap-based spacing are
  sufficient for the Verzeichnisse spec/version table: locate the
  `3.1.2.5.5 ... Technische Spezifikationen` chapter line, restrict to the
  segment before `3.1.3`, and capture the first plausible `x.y.z` version after
  each `TS/TR nn.nnn` or `NFV-SEC nnn` key; first occurrence per key wins and
  date-like triples outside 1-31 are rejected. Decoy rows before/after the
  segment are ignored.
- Limitations: the prototype reconstructs rows from text lines rather than a
  geometric cell grid; wrapped spec/version cells, multi-page chapter tables
  and variant chapter wording need Phase 3 table heuristics plus real
  Verzeichnisse fixtures. The IR already retains tokens/rulings for a later
  column-clustering pass.

## `.doc` -> `.docx` `soffice` boundary

`crates/glue-scas/src/doc_convert.rs` provides:

- `DocxConverter` trait and `SofficeDocxConverter` implementation;
- `soffice_docx_args(profile, out_dir, doc_path)` building the fixed argv:
  `--headless`, `--norestore`,
  `-env:UserInstallation=file://<private-profile>`, `--convert-to`, `docx`,
  `--outdir`, `<sibling-temp-out-dir>`, `<doc-path>`;
- `convert_doc_to_docx` wrapper validating that the source is an existing
  regular `.doc` file and that the returned output is the sibling
  `<stem>.docx` regular file (path escape rejected).

The implementation mirrors the P1-08 Specs converter: direct `Command` spawn
(no shell), private temporary profile and sibling output directory, bounded
tail capture of stdout/stderr, hard timeout that kills the Unix process group,
rejection of missing/non-regular output, fsync + atomic rename over existing
`<stem>.docx` only on success, and source preservation. Existing converters
and tests can inject a fake `DocxConverter`; the spike tests assert exact argv
order and injectable path-safe conversion without starting LibreOffice.
**Manual check pending:** real `.doc` conversion with LibreOffice (including
malformed/encrypted inputs, timeout behavior and output fidelity) must be run
on the M-doc archive before cutover.

## Risks and limitations

- **Real-document fidelity (M-doc gate):** synthetic fixtures prove the
  pipeline mechanics, not parity on real SCAS DOCX, AIS N2, ETSI NFV-SEC
  028-031 or Verzeichnisse PDFs. Real documents can use embedded fonts, CMaps
  beyond what `lopdf` decodes, rotated text, Form XObjects, complex tables,
  multi-column pages and scanned images (no OCR in scope). Phase 3 requires
  golden replays from real representative documents plus documented revision
  exceptions before cutover.
- **Font metrics/encoding:** the prototype estimates token widths at 0.5 em
  per character and does not read `/Widths` arrays/font programs; `lopdf`'s
  encoding/ToUnicode support is used where available, with Latin-1 fallback.
  Accurate widths/baselines improve strike/underline alignment and space
  reconstruction; PDFium or Phase 3 metric extraction is the mitigation if
  real fixtures disagree.
- **PDF transforms/structure:** CTM (`cm`) and text matrix scaling/rotation
  are not applied to geometry; Form XObjects, clipping paths, incremental
  updates/page inheritance beyond page MediaBox and encrypted PDFs are not
  fully handled (encrypted PDFs are rejected by `lopdf`). Page content is
  bounded (16 MiB default) and token/page counts are bounded (500k tokens /
  2,000 pages default).
- **DOCX coverage:** WordprocessingML features outside the spike (footnotes,
  headers/footers, comments, track changes, nested tables, `w:altChunk`,
  custom heading styles, field codes, numbering) are ignored or flattened;
  the synthetic fixture covers headings, styled runs, labels, page breaks and
  tables. Lists and complex table spans/merges need Phase 3 additions.
- **ZIP safety:** DOCX parsing is in-memory with entry/size/ratio/name checks;
  production ingestion must still keep archive selection/extraction and
  resource limits around its own inputs (the P1-08 archive layer already does
  this for SCAS ZIPs).
- **Performance/memory:** both adapters process files in memory; Phase 3
  should keep ingestion serialized per resource and enforce the 300 MiB heavy
  operation budget. `lopdf` loads the object graph; page streams are decoded
  with limits, tokens are retained in the IR for layout consumers (bounded),
  and no network or subprocess is used for DOCX/PDF parsing.
- **Nix/build:** new crates are pure Rust and pinned in `Cargo.lock`; no
  `nix/` changes are required for the source tree (fixtures are already
  included by the flake fileset). `lopdf` default features are disabled to
  avoid `chrono-clock`/`rayon` extras. `nix build --extra-experimental-features
  'nix-command flakes' .#glue --no-link` was verified to succeed with the new
  crates and fixtures included.

## Phase 3 integration plan

1. **Ingestion pipeline.** Keep archive selection/extraction and draft rename
   in the SCAS ZIP layer; for each selected `.doc` require `soffice` through
   `DocxConverter` only when no `.docx` is present, then run
   `parse_docx`/`parse_pdf` into `DocumentIr`. Feed the proven field-matching
   parser from the IR (`fields`, headings, table cells) rather than pandoc
   Markdown; retain `markdown()` only as a debug/export view and CLI helper.
2. **Legacy parser parity.** Port `text_extr.SCAS_Parser` semantics onto IR
   paragraph/heading streams (section numbers/titles, per-test case splitting,
   multiline `<br><br>` joining, preamble/annex stops) and keep exact goldens
   for SCAS DOCX and ETSI PDF documents. Add typed SCAS ingestion errors and
   control-log entries; skip-existing/append-only DB behavior stays unchanged.
3. **AIS N2.** Extend `DocumentIr`/PDF adapter with real-document refinement
   section segmentation, version/date extraction, field grouping and link
   matching; use `ais_field_from_tokens` to populate
   `ais_refinement_field`/`ais_refinement_span`. Validate strike/underline
   ratios and offset semantics against real AIS N2 v2.1.1 pages and legacy
   DB rows.
4. **ETSI ingest.** Add `etsi_ingest` metadata/version helpers and latest PDF
   selection on top of this adapter; parse NFV-SEC 028-031 real PDFs to
   headings/fields and compare DB rows with legacy output.
5. **Verzeichnisse/NESAS report.** Wire `extract_verzeichnisse_versions` (plus
   CSV/JSON loaders) into the S2-08 report data path; handle real Verzeichnisse
   PDFs, missing chapter fallbacks and report warnings.
6. **PDFium escape hatch.** Keep `parse_pdf`/`DocumentIr` stable behind a
   backend seam. If the M-doc gate finds unacceptable geometry/font gaps, add
   an optional feature/deployment backend using PDFium bindings that emits the
   same tokens/rulings/blocks; CI stays on pure Rust.
7. **Required real-document M-doc checks before cutover:** representative
   SCAS `.docx` archive editions, real `.doc` via LibreOffice, real AIS N2 PDF
   (including ruling-heavy pages), ETSI NFV-SEC 028-031 PDFs and real
   Verzeichnisse PDFs; compare extracted rows/spans/reports against legacy
   outputs and record timing/peak memory for a batch ingestion run. Tests in
   CI remain offline, synthetic-only and LibreOffice-free.
