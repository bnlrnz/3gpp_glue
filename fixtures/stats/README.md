# Stats synthetic fixture corpus and Phase 4 goldens (P4-20b)

All files under `fixtures/stats/` are synthetic, fictional test data authored
for 3GPP Glue's Phase 4 parity gate (`G-STATS`, `G-STATS-EXPECTED-CHANGE`).
They contain no real portal exports, downloaded workbooks, legacy `cache/`
directories, generated databases, person names, private data or login-gated
material. Organisation names used in a few synthetic TDoc `Source` cells are
public 3GPP participant spellings needed to exercise the legacy source-bridge
tables; every row, meeting, person, country assignment, document number, title
and value is a made-up test placeholder.

## Files

| File | Purpose | Consumers |
| --- | --- | --- |
| `dataset.json` | Synthetic Phase 4 corpus: 3 SA3 meetings and 3 TDoc workbooks (8 required columns, 17 TDoc rows total) plus synthetic attendance facts (5 meetings, 7 persons, 4 orgs, 8 ownership rows, 16 attendance rows) for the attendance/country chart. | `crates/glue-stats/tests/phase4_goldens.rs` (`sa3_plot`, `sa3_animate`, `attendance_country_pie`, contribution charts), `docs/parity/STATS.md` |
| `expected_change.json` | Dedicated `G-STATS-EXPECTED-CHANGE` fixture: 2 synthetic SA3 meetings/workbooks with revised TDocs, explicit expected clean/unclean numeric delegate/coop counts and a documented legacy-Python clean note. | `crates/glue-stats/tests/phase4_goldens.rs::expected_change_clean_revision_filtering_golden` |
| `phase4/sa3_plot.golden.json` | Replay of `sa3.plot` (`meetings`, `delegate`, `coop`; clean + unclean; dpi 40, 5x3in) through the P4-16b recipe executor into the P4-16a immutable run store: full manifest, artifact kinds/sidecar associations, exact `.txt` sidecars, image dimensions/SHA-256 signatures and rerun reuse. | `phase4_goldens::sa3_plot_recipe_golden` |
| `phase4/sa3_animate.golden.json` | Replay of `sa3.animate` for the `delegate` graph in clean and unclean variants with `save_data = true` (GIF + exact timeline sidecar + raw `delegate_frames.csv`), full manifests/signatures/reuse. | `phase4_goldens::sa3_animate_recipe_golden` |
| `phase4/attendance_country_pie.golden.json` | Replay of `attendance.country_pie` over the synthetic attendance database (version 1, owner basis, confirmed F2F, 2024 period, top 5, dpi 40), exact sidecar + manifest + reuse. | `phase4_goldens::attendance_country_pie_recipe_golden` |
| `phase4/contribution_country_contributions.golden.json` | Replay of `contributions.chart` `country_contributions` using contribution data derived from the synthetic SA3 workbooks through the source bridge, exact sidecar + manifest + reuse. | `phase4_goldens::contribution_country_contributions_recipe_golden` |
| `phase4/contribution_company_outcomes.golden.json` | Replay of `contributions.chart` `company_outcomes` on the same synthetic contribution data, exact sidecar + manifest + reuse. | `phase4_goldens::contribution_company_outcomes_recipe_golden` |
| `phase4/expected_change.golden.json` | Replay of `sa3.plot` (`delegate`, `coop`; clean + unclean) on `expected_change.json`, pinning both clean/unclean sidecar texts, the explicit expected numeric maps and the intentional-change/legacy-difference note. | `phase4_goldens::expected_change_clean_revision_filtering_golden` |

## Golden structure and determinism

Each Phase 4 golden is pretty-printed deterministic JSON with sorted object
keys. It contains:

- `schema_version` = `1`, `synthetic` = `true` and a provenance sentence;
- `input_fixture` (relative path under `fixtures/stats/`);
- `run` or `runs` snapshots, each with:
  - `run_id`, `recipe`, canonical `params`;
  - the exact persisted `manifest` (`RunManifest` schema version 1): status,
    origin, timestamps, source, and the sorted `artifacts` records including
    `name`, `kind`, `relative_path`, `media_type`, `size_bytes`, `sha256`,
    `visible` and `sidecar_for` association;
  - `image_signatures` for every PNG/GIF (format, decoded dimensions,
    byte length and SHA-256);
  - `sidecar_texts` with the exact LF `.txt` sidecar contents for every
    sidecar artifact;
  - `text_artifacts` with exact raw text for non-image/non-sidecar artifacts
    (the animation frame CSV);
  - `rerun` facts proving a second execution with the same recipe/params at a
    later timestamp returns the existing immutable run without rewriting the
    manifest or artifacts.

Timestamps are fixed caller-injected execution-context values
(`2026-01-01T00:00:00Z`, rendered as `2026-01-01T00:00:00.000Z`), never a
wall-clock read. No temporary directory paths, hostnames, random values or
volatile timestamps are stored. Sidecars use LF endings with no timestamp
metadata. The renderer stack is pure Rust with bundled fonts and deterministic
PNG/GIF encoding (see `docs/decisions/CHART_RENDERING.md`), so exact image byte
hashes are stable and pinned; changing renderer output or fixture inputs is an
intentional reviewed golden change.

## G-STATS-EXPECTED-CHANGE note

`fixtures/stats/expected_change.json` proves the deliberate Phase 4 semantics
from SPEC §9.5 and `PARITY.md`:

- **New clean behavior:** every clean variant excludes revised TDocs,
  including `delegate` and `coop`. In the fixture, clean `delegate` gives
  Joerg Andreas 1 / Ben Lorenz 1 / Lisanne Gebhardt 0; clean `coop` gives
  Nokia 1 / Vivo 1.
- **New unclean behavior:** unclean still includes revised TDocs everywhere.
  Unclean `delegate` gives Joerg Andreas 2 / Ben Lorenz 1 / Lisanne Gebhardt 1;
  unclean `coop` gives Vivo 2 / Nokia 1.
- **Legacy Python difference (documented, not desired):** legacy clean
  `delegate` counted every row (no revision/source filtering) and legacy clean
  `coop` counted selected-source rows including revised TDocs, so legacy clean
  numeric counts matched the unclean values above. The fixture records those
  legacy values under `expected_numeric.legacy_python_clean_documentation_only`
  with an explicit intentional-change note; the test asserts the new clean
  behavior and that legacy-clean differs from new-clean for delegate and coop.
  Existing legacy/metrics tests were not weakened or altered.

## Regeneration and review

After an intentional, reviewed change to Phase 4 renderer/recipe behavior or
fixture inputs:

```sh
source /tmp/opencode/rust-env.sh
cargo test -p glue-stats --test phase4_goldens regenerate_phase4_goldens -- --ignored
git diff -- fixtures/stats/
cargo test -p glue-stats --test phase4_goldens
```

Normal tests only read the committed goldens; they never regenerate files.
Review the diff for accidental real/private data, absolute/temporary paths,
volatile timestamps, unstable ordering or unreviewed image byte changes before
committing. The benchmark (`cargo run --release -p glue-stats --example
stats_bench`) generates its own in-memory/temporary deterministic dataset and
does not read or rewrite these golden files.
