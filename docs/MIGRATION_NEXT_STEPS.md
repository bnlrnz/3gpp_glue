# Migration next steps (parallel-run defect checking)

Prepared 2026-12-23 after the offline `glue migrate` implementation
(`40b17f1`, `2fbbc2d`). This is the execution checklist for migrating role
state into new Glue state directories while keeping the legacy tools running
side by side. Cutover/retirement is still **not** part of these steps.

## 1. Rehearsal already performed locally (read-only legacy sources)

A full dry-run + real migration rehearsal was run against the legacy repos on
this workspace (`/home/ben/Workspace/*`), writing only under
`/tmp/opencode/migration-preflight` (temporary; legacy directories were
untouched). Results:

| Role | Legacy source used | Migrated | Result |
| --- | --- | --- | --- |
| Specs | `3gpp_spec_butler` (`static/`, `data/spec_titles.json`) | catalog 3814 entries; 0 archive PDFs present in local checkout | ok |
| SCAS | `scas_doc_processor` DB + `update.log`, `3gpp_spec_downloader` ZIPs | DB 196 docs / 1061 tests / 2735 links (3.7 MB); log 3.0 MB; 68 ZIPs (8.5 MB); no AIS/report files present locally | ok (warnings: skipped `__pycache__`, `tests` directories) |
| Stats | `3gpp_stats` | DB 1504 meetings / 16839 persons / 1695 orgs / 338279 attendance rows (63.4 MB); 1505 snapshots (428.9 MB); 24 workbooks; registry; 52 legacy artifacts (8.5 MB) imported as one immutable run | ok (warning: no review/overrides CSV present) |
| SA3 | `sa3_document_manager` | 6 cached workbooks (1.0 MB) + 6 manifests; downloads none | **defect found and fixed**: default 100k row limit rejected real Excel trailing styled row at row 1,048,550; SA3 loader now uses Excel max rows (1,048,576) |
| Mirko | `mirko` (`meetings/SA3-130`) | 1 session `SA3-130`/`sa3-130`, 476 files (43.9 MB) + DB snapshot (5.1 MB), mail source migrated | ok (fresh one-time password printed once) |
| Hub | `3gpp_hub` (no local `state/` present) | no feed/daily files | expected warning; use real Hub state dir on deployment |

The rehearsal did not start new role processes; starting them side by side and
comparing behavior is the next manual step.

## 2. Prepare side-by-side Glue configs and state dirs

- Keep every legacy service and legacy state directory as-is.
- Create Glue role configs with **new, distinct** `state_dir`s, sockets and
  public ports from the legacy services. Do not point target paths at legacy
  directories.
- Target state dirs should be owned/writable by the Glue service user (the
  NixOS module creates them per role); use a fresh directory first, or take a
  copy/backup before running with `--overwrite`.
- Make sure target state has enough space for copied archives/snapshots (for
  the local workspace rehearsal: ~500 MB mostly Stats snapshots; production
  copies will be larger).
- Run migration commands before starting the matching new Glue role (or stop
  the new role while re-running) because database snapshots atomically replace
  target DB files.

## 3. Preflight with `--dry-run` on the deployment state

Use the legacy deployment paths (defaults from the legacy NixOS modules shown
as placeholders; replace `<...>` with actual configs/paths):

```bash
# 1) Specs
glue migrate specs -c /run/glue/specs.toml \
  --source /var/lib/spec-butler --dry-run --json > specs.dry.json

# 2) SCAS (legacy Hub state layout; override DB/log if stored separately)
glue migrate scas -c /run/glue/scas.toml \
  --source /var/lib/3gpp-hub --dry-run --json > scas.dry.json

# 3) Stats
glue migrate stats -c /run/glue/stats.toml \
  --source /var/lib/3gpp-stats --dry-run --json > stats.dry.json

# 4) SA3 (working directory that holds meeting_index_*.xlsx / downloads/)
glue migrate sa3 -c /run/glue/sa3.toml \
  --source /var/www/sa3_document_manager --dry-run --json > sa3.dry.json

# 5) Mirko sessions
glue migrate meetings -c /run/glue/meetings-supervisor.toml \
  --source /path/to/legacy/mirko/meetings --dry-run --json > meetings.dry.json

# 6) Hub last
glue migrate hub -c /run/glue/hub.toml \
  --source /var/lib/3gpp-hub --dry-run --json > hub.dry.json
```

Check each dry-run report before applying:

- `archive`/`snapshots`/`workbooks`/`manifests` planned counts and bytes match
  what you expect from legacy state;
- database counts (`documents/tests/links`, `meetings/persons/orgs/attendance`)
  look sane and `status` is `WouldCopy`;
- Mirko session ids/slugs/tags/display names match, no unexpected skipped
  entries, and no credential is shown in dry-run;
- Hub `daily.ran_at`/feed counts and invalid-row warnings (if any) are
  understood;
- all warnings are expected (e.g. skipped legacy cache directories, missing
  optional snapshot/catalog, missing legacy mailbox paths, missing review
  CSVs).

If a dry-run reports a conflict or unexpected warning, fix the path/config or
inspect the source; do not use `--overwrite` until the conflicting target is
understood.

## 4. Apply migration into the parallel target state

Run the same commands without `--dry-run` (save JSON reports; treat Mirko
passwords as secrets and never commit them):

```bash
glue migrate specs    -c <specs-config>    --source <legacy-spec-butler>   --json > specs.migrate.json
glue migrate scas     -c <scas-config>     --source <legacy-hub-state>     --json > scas.migrate.json
glue migrate stats    -c <stats-config>    --source <legacy-stats-dir>     --json > stats.migrate.json
glue migrate sa3      -c <sa3-config>      --source <legacy-sa3-workdir>   --json > sa3.migrate.json
glue migrate meetings -c <supervisor-config> --source <legacy-mirko-dir>   --json > meetings.migrate.json
glue migrate hub      -c <hub-config>      --source <legacy-hub-state>     --json > hub.migrate.json
```

Record from the reports:

- target paths and counts;
- Stats imported artifact run id (`artifacts.run_id`, `created`/`artifact_count`);
- SCAS archive/AIS/report file counts;
- SA3 validated workbook count and manifest count;
- Mirko session id/slug/share path and one-time password (deliver to the
  session user once; also store only the hash in the registry);
- Hub imported feed/daily/cursor values.

## 5. Start the new Glue roles side by side and compare

Keep legacy services and Glue roles both running (separate ports/sockets/state).
Suggested smoke and spot checks per role:

- **Specs**: `/healthz`, `/api/status`; catalog count/search queries for known
  documents; filtered release search; static PDF serving from the migrated
  archive; fetch/sync dry-run.
- **SCAS**: `/healthz`, `/api/status` counts; release matrix and a document
  edition; search; compare two editions + exports (CSV/JSON/Markdown);
  `/updates` log lines; AIS report page/downloads via Hub when reports exist.
- **Stats**: `/internal/v1/stats/status` through the internal socket; legacy
  chart outputs visible in Hub `/analytics` as the imported run; regenerate one
  small recipe and compare numeric sidecars; confirm the intentional clean
  `delegate`/`coop` revision-filter change is documented, not an accidental
  difference.
- **SA3**: `/api/status` cached index count; select meetings and load cached
  indexes (no network) via UI/API/MCP; filters/tables/download-selection
  parity with legacy; check manifest count/size/hash matches.
- **Mirko**: start/reconcile the imported session via supervisor admin/Hub or
  `glue meeting start SA3-130`; log in with the one-time password/share path;
  compare lineage/filters/notes/exports with the legacy folder; verify central
  mail source health/backfill and session mail settings.
- **Hub**: `/`, `/health`, `/activity` (filters, pagination, CSV/JSON export),
  `/ais-report`, `/analytics`, `/mirko` session admin, `/mail` sources; compare
  imported historical feed counts/sources and last daily report with legacy
  Hub state; check warnings/inventory/freshness.

Useful defect log columns:

| ID | Role/area | Legacy result/command | Glue result/command | Severity | Status/fix commit |
| --- | --- | --- | --- | --- | --- |
| ... | ... | ... | ... | blocker/major/minor | open/fixed |

If a defect is found: keep legacy running; for a Glue defect, fix and add a
test, then either migrate into a fresh target state directory or stop the new
role and re-run with `--overwrite` only after confirming the target can be
replaced. For a migration-tool defect, add a focused test under the affected
role/CLI test suite and re-run the rehearsal.

## 6. Before any real cutover (still separate and approval-required)

Only after parallel comparison is clean:

1. Record all PARITY.md rows passing on **copies of real migrated state**.
2. Record per-role baseline/peak RSS benchmarks on production-sized migrated
   state.
3. Rehearse rollback at least once on staging: stop new roles, keep/restart
   legacy services from untouched legacy directories, restore/replace target
   state as needed.
4. Run NixOS staging deployment (service users, sockets, timers, Caddy/TLS,
   secrets outside store) and remaining manual gates (`M-network`, `M-doc`,
   `M-nix`, `M-web`, browser/accessibility, `GAP-STATS-DEVIATIONS` acceptance).
5. Cut over in the documented role order (Specs, SCAS, Stats/Analytics, SA3,
   Mirko, Hub last), keeping old services disabled/rollback-ready until final
   acceptance, then archive legacy repositories.

None of step 6 has been performed; Phase 8 production cutover/retirement
remains blocked on explicit approval.
