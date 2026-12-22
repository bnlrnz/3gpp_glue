# SCAS synthetic fixture corpus

All data under `fixtures/scas/` is synthetic and was authored for 3GPP Glue
tests. It contains no real, private, login-gated or copied legacy 3GPP
databases or documents. Document numbers, NF names, test cases, AIS versions,
source filenames and hashes are fictional placeholders.

## Files

| File | Purpose | Consumers |
| --- | --- | --- |
| `dataset.json` | Complete synthetic SCAS dataset: 10 `doc` rows, 18 `test` rows, 19 `test_to_doc` links, 2 `ais_doc` rows, 3 `ais_refinement` rows, 4 `ais_refinement_field` rows, 5 `ais_refinement_span` rows, 3 `ais_refinement_link` rows. | `crates/glue-scas/tests/support/fixture.rs`, `crates/glue-scas/tests/goldens_scas.rs` |
| `expected_read_model.json` | Golden snapshot generated from the synthetic dataset through the S2-01 `ScasDb`/`status_snapshot` queries: capabilities, documents, families, per-number documents, per-edition tests, counts, status, latest AIS version and AIS detail queries for the full, no-AIS and partial-AIS variants. | `crates/glue-scas/tests/goldens_scas.rs` |
| `ir/` | Synthetic DOCX/PDF structured document IR fixtures and exact IR JSON goldens (see `ir/README.md`). | `ir_goldens.rs`, `ir_adapters.rs`, `parser.rs`, `etsi.rs`, `nesas.rs`, `operations.rs` |
| `operations/33129-1-020.zip` | Synthetic one-member SCAS ZIP (`s3i260772.docx`) for ZIP/draft-rename/ingest/CLI/update tests; wraps the synthetic `ir/docx_sample.docx` payload. | `zip_ingest.rs`, `operations.rs`, `glue-cli/tests/scas_cli.rs`, `phase3_goldens.rs` |
| `phase3/*.golden.json`, `phase3/*.latest.{md,json}` | Synthetic Phase 3 end-to-end goldens for ZIP/DOCX ingest, ETSI ingest, AIS extraction/linking and `ais_report_update` Markdown/JSON output (see `phase3/README.md`). | `crates/glue-scas/tests/phase3_goldens.rs` |

## Synthetic dataset shape

The dataset follows the legacy SCAS schema (`doc`, `test`, `test_to_doc`) plus
the optional AIS tables. Raw SQLite column names are preserved; `test` uses
`evidence_form` while future browser/export layers may alias it to
`evidence_for`.

### Documents (`doc`)

Families and releases deliberately cover matrix, family and search needs:

- `10000` / `TestNF`: editions `10000-h00` (17.0.0), `10000-h10` (17.1.0),
  `10000-j00` (19.0.0), `10000-j10` (19.1.0).
- `10001` / `AlphaNF`: editions `10001-f00` (Rel 15), `10001-g10` (Rel 16,
  both collapse to the `Other` matrix column, with `g10` latest
  lexicographically) and `10001-h00` (Rel 17).
- `10001-1` / `PartNF`: multipart-like family with `10001-1-h00` (Rel 17).
- `20000` / `ZetaNF`: single edition `20000-k00` (Rel 20), no tests.
- `30000` / `EmptyNF`: single edition `30000-i00` (Rel 18), no tests.

### Tests and links (`test`, `test_to_doc`)

Most tests populate all 13 raw fields; `test-10000-j00-min` intentionally mixes
`NULL`, empty-string and populated optional fields. Fields contain Markdown and
`TS 33.117`/`TS 33.501` references for render tests, and `evidence_form` values
include `Log`, `Capture`, `Screenshot`, `Log + screenshot`, empty string and
`NULL`.

The main comparison pair is `10000-h00` vs `10000-h10`:

- `TC_A` changed (`section_title` and `purpose`);
- `TC_B` unchanged (one shared `test-10000-tc-b` row linked to both editions);
- `TC_C` added in `h10`;
- `TC_REMOVED` present only in `h00`.

Later editions `10000-j00` and `10000-j10` exercise further changes, a
duplicate section occurrence (`4.2` plus `4.2(2)` via `TC_OCC_A`/`TC_OCC_B`),
minimal/empty optional fields, and added/updated tests for another comparison
pair. `10001-f00`, `10001-g10` and `10001-h00` provide a second family with
cross-edition test-name matches; `10001-1-h00` covers a multipart-like number.

### AIS tables

- `ais_doc`: older version `9.8` (`sha-ais-9-8`, ingested 2026-01-01) and latest
  `9.9` (`sha-ais-9-9`, ingested 2026-09-01).
- `ais_refinement`: latest `R_1` (matched by test name `TC_A`, section `4.1`)
  and `R_2` (name intentionally differs as `TC_OTHER`, section `4.3`, for
  section fallback), both for doc number `10000`. Older version carries
  `R_OLD`, which latest-version queries must exclude.
- `ais_refinement_field`: `baseline_text`, `refined_text` and `plain_text` rows
  for `test_name` and `purpose`, including text with both struck and underlined
  tokens.
- `ais_refinement_span`: `strike` and `underline` spans with baseline offsets,
  `seq_no` and `token_start`.
- `ais_refinement_link`: links to `test-10000-j10-a` / `10000-j10` (R_1) and
  `test-10000-j10-c` / `10000-j10` (R_2), plus the older R_OLD link, with
  `match_method`, `match_ratio` and `field_ratios` JSON strings.

### Partial-AIS old-database variant

`build_partial_ais_db` creates the same core tables and AIS rows using an
older schema that omits `ais_doc.ingested_at`,
`ais_refinement_span.token_start` and
`ais_refinement_link.field_ratios`. Without `ingested_at`, latest AIS selection
falls back to `ais_version DESC`, still selecting `9.9`; the omitted values
surface as `None`/`null`. `build_no_ais_db` (aliased by
`build_core_only_without_ais`) omits every AIS table to cover pre-AIS
databases. `build_full_db` creates the complete schema above.

## Reusable test builder

`crates/glue-scas/tests/support/fixture.rs` embeds `dataset.json` at compile
time via `include_str!` and is loaded by tests with:

```rust
#[path = "support/fixture.rs"]
mod fixture;
```

Public helpers:

- `fixture::load_dataset() -> serde_json::Value` — raw dataset for validation.
- `fixture::build_full_db(dir) -> PathBuf` — writes `dir/scas.db` with core and
  full AIS tables/rows.
- `fixture::build_no_ais_db(dir) -> PathBuf` — core tables only.
- `fixture::build_core_only_without_ais(dir) -> PathBuf` — alias of the above.
- `fixture::build_partial_ais_db(dir) -> PathBuf` — AIS tables without
  `ingested_at`, `token_start` and `field_ratios`.
- `fixture::write_update_log(dir) -> PathBuf` — writes a synthetic `update.log`
  with fixed mtime `2026-12-22T00:00:00Z` so status snapshots are deterministic
  (the log body includes an HTML-looking line for future escaping tests).

All builders remove an existing `dir/scas.db` first and insert rows in dataset
order for deterministic queries. Tests must keep the containing temp directory
alive while using the returned path.

## Intended reuse in Phase 2

Later SCAS read-path tasks can load the builder and dataset without modifying
production code:

- **S2-03 matrix/families**: `10000` multi-release editions, `10001` with two
  `Other`-column editions, multipart family, no-test families, and families
  with AIS refinements.
- **S2-04 tests/version chain/render**: shared `TC_B` test row, changed
  `TC_A`, added/removed candidates, `4.2(2)` occurrence, minimal/NULL fields,
  Markdown and `33.117` references.
- **S2-05 search**: test names `TC_A`/`TC_B`/`TC_C`/`TC_D`, section titles,
  requirement/purpose text, doc numbers `10000`/`10001`/`10001-1`/`20000` and
  release filters across Rel 15–20.
- **S2-06/S2-07 compare/exports**: `10000-h00` vs `10000-h10` and
  `10000-j00` vs `10000-j10` edition pairs; update log for updates/escaping.
- **S2-08 AIS**: latest-version selection (`9.9` over `9.8`), R_1 name match vs
  R_2 section fallback, strike/underline spans, field ratios, links, no-AIS
  and partial-AIS degradation.
- **S2-09 status**: counts (10 docs / 18 tests / 19 links / 3 AIS refinements
  including the older version) and deterministic `updated_at`.
- **S2-10 routes/views**: one fixture database can be built into a temp state
  directory and passed to role wiring tests.

## Validation and regeneration

Normal tests (`crates/glue-scas/tests/goldens_scas.rs`) validate the dataset
(no absolute paths, fictional/provenance markers, counts, referential integrity,
required scenario coverage) and assert exact JSON equality of the S2-01 query
snapshots against `expected_read_model.json` for the full, no-AIS and partial
variants. Core-query results (documents, families, per-number documents,
per-edition tests and per-document test counts) in the no-AIS and partial
variants must equal the full variant's core snapshot; counts and status are
compared per variant.

After an intentional reviewed change to the fixture or S2-01 query shape:

```sh
source /tmp/opencode/rust-env.sh
cargo test -p glue-scas --test goldens_scas regenerate_expected_read_model -- --ignored
git diff -- fixtures/scas/expected_read_model.json
cargo test -p glue-scas --test goldens_scas
```

When extending `dataset.json`, update the validation counts/expectations in
`goldens_scas.rs` and the table above, regenerate the golden, and review the
diff for accidental real data, absolute paths or unstable ordering. Keep the
corpus small and deterministic so CI remains offline and fast.

Phase 3 goldens are regenerated independently (see `phase3/README.md`):

```sh
source /tmp/opencode/rust-env.sh
cargo test -p glue-scas --test phase3_goldens regenerate_phase3_goldens -- --ignored
git diff -- fixtures/scas/phase3/
cargo test -p glue-scas --test phase3_goldens
```

`operations/33129-1-020.zip` and all `phase3/` outputs are synthetic and
contain no real/private 3GPP, ETSI or BSI data; the Phase 3 goldens normalize
temporary paths to `<TMP>` and exclude volatile timestamps.
