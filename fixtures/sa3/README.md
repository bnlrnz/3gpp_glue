# SA3 synthetic fixture corpus and Phase 5 goldens (S5-17)

Everything under `fixtures/sa3/` is synthetic, fictional data authored for the
Phase 5 SA3 parity gate (`P`, `G-SA3`, `I-SA3`, `I-MCP`, `I-OPENAPI`,
`I-MANIFEST`, `B`). It contains no real meeting-index workbooks, legacy
`meeting_index_TSGS3_*.xlsx` copies, cached state, downloaded documents,
screenshots, mail or private data. Meetings, TDocs, companies, titles, agenda
descriptions and values are made-up placeholders; the example host
`ftp.example.test` and fictional company `Firma Alpha` are used in goldens.

## Files

| File | Purpose | Consumers |
| --- | --- | --- |
| `indexes/meeting_index_TSGS3_901_Synthetic.xlsx` | 10-row synthetic legacy meeting-index workbook with the 11 legacy columns plus an unknown `Extra Notes` column. Exercises numeric and missing `Spec` repair (including the legacy regex leading-space quirk), explicit text `Spec`, multi-source cells, blank/missing optional fields, quoted/comma/pipe/ampersand values and whitespace around an agenda item. | `crates/glue-sa3/tests/phase5_goldens.rs` |
| `indexes/meeting_index_TSGS3_902_Minimal.xlsx` | 2-row synthetic workbook with only `TDoc`, `Title`, `Spec`, `Source` (missing optional columns become empty strings). | `crates/glue-sa3/tests/phase5_goldens.rs` |
| `workbook.golden.json` | Loaded headers/rows for both workbooks plus exact legacy filter options and compact `filter_options` JSON (key order, sorted unique values, raw combined `Source` cells, title hint). | `workbook_fixture_and_filter_options_golden_replay`, `committed_index_fixtures_match_deterministic_builder` |
| `filter.golden.json` | 17 legacy filter cases: identity; boolean `&`/`|`/`~` with left-to-right no-precedence; comma/quote keywords (boolean and simple); simple OR and ignored non-OR fields; simple AND fallback (forced plan and tokenization failure); case-insensitive regex/anchored regex; agenda exact trim/non-prefix; blank-cell negation; multi-source substring; naive quoted-operator spacing quirk; parse-error fallback. Pins path, matching indices and TDocs. | `filter_cases_golden_replay` |
| `table.golden.json` | Contribution table Markdown for all/own/others/company, filtered context, descending sort with blanks last and additive grouping (`Release`, including `(blank)`). Fixed injected timestamp `2026-12-22T23:45:09+02:00`; pins headers, `Comment`/`Status`, links, pipe escaping and blanks. | `table_markdown_golden_replay` |
| `manifests.golden.json` | Legacy status manifest JSON for 0/1/N cached indexes (updated-at `+00:00` formatting including microsecond cases) plus exact remote/manual index-cache manifest serialization. | `status_and_index_manifest_goldens_replay` |
| `downloads.golden.json` | Download plan (extension precedence, fallback candidates, duplicate collapse, missing) and fake-transport summary (downloaded, `.pdf` failure falling back to `.zip`, existing-file skip, failed last candidate, missing). | `download_plan_and_summary_golden_replay` |
| `mcp.golden.json` | JSON-RPC `tools/list` and `tools/call` responses for `meetings`, `table`, `search` and `fetch` over the real `Sa3ToolBackend`/`Sa3Runtime` with a fake transport and the synthetic cached index. | `mcp_tool_response_golden_replay` |
| `openapi.golden.json` | Normalized public SA3 OpenAPI 3.0.3 snapshot: every path/method/operationId/security flag/response code/request content type, schema names, `ErrorResponse` required keys, security schemes, MCP tool bindings, internal-API metadata plus exact response byte length and SHA-256. The full ~44 KB document is not duplicated. | `crates/glue-web/tests/sa3_api.rs::openapi_normalized_golden_is_deterministic` |

## Provenance and pinned legacy behavior

The fixtures were authored for 3GPP Glue and reviewed against the legacy SA3
Document Manager behavior covered by the ported unit tests in
`crates/glue-sa3/tests/{workbook,filter,filter_eval,table,downloads,index_cache,status,runtime,mcp_tools}.rs`:

- **Workbook / Spec repair:** required columns are exactly `TDoc`, `Title`,
  `Spec`; optional/missing columns become empty strings. Numeric/missing
  `Spec` values are repaired from `Title` with the legacy regex
  `((TR)?|(TS)?)( )?\d{2}\.\d{3}`. The golden intentionally pins the legacy
  leading-space capture: a title `... 33.501` yields `" 33.501"`, `Runs
  24.501` yields `" 24.501"`, `... TS 33.328 ...` yields `"TS 33.328"`;
  numeric `33.999` without a title marker stays `"33.999"` and a blank
  `Spec` without a marker stays `""`. Explicit text `Spec` is never
  overwritten. Unknown columns are retained in `headers` and ignored for
  typed rows.
- **Filter semantics:** path selection is decided by raw `&`/`|`/`~`
  substring presence (even inside quotes); boolean conditions evaluate
  left-to-right without precedence; `agenda` is exact after trimming both
  sides while other fields use case-insensitive raw-regex contains; comma
  values OR within a condition; `~` inverts the condition; simple OR keeps
  only `agenda`, `agenda_desc`, `source`, `title` and silently ignores
  `spec`/`type`/`status`/`release`/`wi`; simple tokenization failure yields
  an empty AND fallback (all rows); boolean parse/eval errors fall back to
  the simple path. The golden also pins the naive operator-spacing quirk for
  quoted values containing `&`/`|`/`~`.
- **Tables:** default sort is `Agenda item`, `Spec`, `TDoc` ascending with
  blanks last and stable ties; descending sort keeps blanks last; selection
  is case-insensitive literal `Source` substring (blank source stays in
  `others` and never matches positives); Markdown uses the legacy headers,
  `Comment`/`Status` blank columns, `TDoc` `.zip` links and pipe escaping.
  `Generated on:` is rendered from the injected fixed offset timestamp
  (`2026-12-22 23:45:09` for `2026-12-22T23:45:09+02:00`); production runtime
  injects local time, whereas this golden fixes `+02:00` explicitly for
  determinism.
- **Manifests:** `/api/status` keeps the legacy six-key shape; `updated_at`
  is newest cached-index mtime formatted like Python UTC `isoformat()`
  (`+00:00`, six fractional digits only when nonzero). Index-cache manifests
  are pretty JSON with a trailing newline, fixed field order and exact
  SHA-256/size of the committed synthetic workbook bytes.
- **Downloads:** candidates are tried in `.doc`, `.docx`, `.pdf`, `.zip`
  order; execution falls through to the next present candidate when a
  download fails; existing identical destinations are skipped with the
  default conditional request; per-document failures do not abort later
  documents. Goldens normalize only the temporary destination prefix to
  `<downloads>/...`; sizes, hashes, statuses and deterministic fake error
  strings are exact.
- **MCP:** responses are compact JSON text mirrored in `structuredContent`,
  with legacy `meetings`/`table`/`search`/`fetch` shapes and no dummy
  `example.org` data. The table tool formats current UTC time at runtime, so
  the golden normalizes only the `Generated on:` line to
  `Generated on: <current-utc>` in both the text payload and
  `structuredContent`; every other byte is exact.
- **OpenAPI:** the document is generated deterministically by `glue-web`;
  the normalized golden pins paths/operations/security/response codes/schema
  names/MCP bindings and the exact byte SHA-256 and length. Any intentional
  API change updates the snapshot via review.

The `.xlsx` files are deterministic stored-ZIP packages built by the test
helper (fixed 1980 ZIP timestamps, inline strings, numeric cells). A normal
test checks the committed binary bytes still match that deterministic builder.

## Regeneration and review

After an intentional, reviewed change to SA3 behavior, fixtures or tool
schemas:

```sh
source /tmp/opencode/rust-env.sh
cargo test -p glue-sa3 --test phase5_goldens regenerate_phase5_goldens -- --ignored
cargo test -p glue-web --test sa3_api regenerate_openapi_golden -- --ignored
git diff -- fixtures/sa3/
cargo test -p glue-sa3 --test phase5_goldens
cargo test -p glue-web --test sa3_api openapi_normalized_golden_is_deterministic
```

Normal tests only read the committed fixtures/goldens; they never rewrite
them, need Python, network or LibreOffice, or contact external services. The
benchmark (`cargo run --release -p glue-sa3 --example sa3_bench`) generates
its own synthetic 10,000-row workbook and temporary workspace and does not
read or rewrite these files. Review every regenerated diff for accidental
real/private data, temporary/absolute paths, volatile timestamps or unstable
ordering before committing.
