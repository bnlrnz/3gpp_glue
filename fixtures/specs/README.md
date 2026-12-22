# Specs synthetic golden fixtures

All data under `fixtures/specs/` is synthetic and was generated/curated for
3GPP Glue tests. It contains no real, private, login-gated or copied legacy
3GPP data, binaries, or seed-catalog copies. The packaged public seed catalog
stays in `crates/glue-3gpp/data/spec_titles.json` with its own provenance note.

## Files

| File | Purpose | Consumers |
| --- | --- | --- |
| `archive_manifest.json` | 23 raw synthetic archive files (`filename`, `size`, `mtime`): PDFs, `.doc`/`.docx` fallback files, two same-stem `.docx` files suppressed by an existing PDF, duplicate `(1)` names, multipart `33129-1-010.pdf`, anchor/rest `28541-gh0_AnnexesE_G.pdf`, uppercase suffix `.PDF`/`.DOCX`, an unparsed `misc.pdf`, releases h/j/k, and multiple latest candidates. | `crates/glue-specs/tests/goldens.rs` |
| `catalog.json` | Six synthetic title entries (including one non-ASCII title and one blank title) matching some manifest doc keys; some manifest keys are intentionally absent to exercise filename/doc-number fallback. | `crates/glue-specs/tests/goldens.rs` |
| `expected_entries.json` | Exact golden serialized `SpecEntry` array for the manifest after real discovery (same-stem suppression) plus `build_entries` with `catalog.json`. | `crates/glue-specs/tests/goldens.rs` |
| `search_cases.json` | Deterministic search cases (`query`, `latest_only`, `release`, `expected_filenames`) covering numeric exact/contains, compact filename query, title substring, doc-number substring, filename substring, release/latest filters, empty-query legacy order, query trim, and unparsed filename match. No arbitrary fuzzy-score expectations are asserted. | `crates/glue-specs/tests/goldens.rs` |
| `downloader_cases.json` | Golden cases for `select_versions`, `select_downloads` and `output_exists`: suffix/major filters and latest ordering, PDF preference/replacement, newer-archive preservation, `prefer_pdf` fallback, multipart slots, and artifact-existence rules. | `crates/glue-3gpp/tests/goldens.rs` |
| `catalog_update_cases.json` | Golden cases for `merge_series_update` and `merge_packaged_seed` (collision replacement, retained entries, sorted series union, generated_at/source precedence). | `crates/glue-3gpp/tests/goldens.rs` |

The 50,000-entry benchmark corpus is generated in code, not stored as a large
fixture, by `crates/glue-specs/examples/specs_bench.rs` and
`crates/glue-specs/tests/benchmark_50k.rs`.

## Provenance and cross-check

The fixtures are synthetic inputs reviewed against legacy semantics and the
existing ported unit/integration tests:

- Filename/release/version quirks match the legacy Spec Butler/downloader
  tables in `crates/glue-3gpp/src/filename.rs`, `release.rs`, and `spec_ref.rs`
  (including malformed known-release codes such as `gh0`, multipart doc keys,
  duplicate `(N)` ranking, and `.doc`/`.docx` `"docx"` format compatibility).
- Index marking/order/fallback expectations match the legacy Spec Butler
  behavior covered by `crates/glue-specs/tests/index.rs` and
  `crates/glue-specs/tests/search.rs`.
- Downloader selection and artifact rules match the legacy `spec_downloader`
  behavior covered by `crates/glue-3gpp/tests/downloader.rs`.
- Catalog merge expectations match the legacy merge semantics covered by
  `crates/glue-3gpp/src/catalog.rs` tests.

`expected_entries.json` was generated from the synthetic inputs through the
Rust implementation (`discover_archive_files` then `build_entries`) and
manually spot-checked for duplicate/latest flags, suppressed same-stem
fallbacks, releases h/j/k, URLs, non-ASCII title preservation, and
missing/blank title fallback.

## Regeneration

After an intentional, reviewed behavior change:

```sh
source /tmp/opencode/rust-env.sh
cargo test -p glue-specs --test goldens regenerate_expected_entries -- --ignored
git diff -- fixtures/specs/expected_entries.json
```

Search/downloader/catalog expectations are plain reviewed JSON cases; update
them by hand with the corresponding behavior change and run:

```sh
cargo test -p glue-specs --test goldens
cargo test -p glue-3gpp --test goldens
cargo test -p glue-specs --test benchmark_50k
```
