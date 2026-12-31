# Migration next steps (parallel-run defect checking)

Prepared 2026-12-23 after the offline `glue migrate` implementation
(`40b17f1`, `2fbbc2d`). This is the execution checklist for migrating role
state into new Glue state directories while keeping the legacy tools running
side by side. Cutover/retirement is still **not** part of these steps.

## 0. Migration executed locally (2026-12-26)

The local next steps were unlocked and executed on 2026-12-26. The migration
was applied into the parallel-run target root `/home/ben/glue-parallel-run`
against the untouched legacy workspace sources. That target root is no longer
present on this workstation (removed after the recorded run); the results
below are the recorded evidence from that execution.

- **Backup before migration:** full copy of the legacy repositories under
  `/tmp/opencode/pre-migration-backup-20261226-103147/` (963 MB), with the
  legacy commit manifest in `legacy-commits.txt`. The backup contains
  `3gpp_hub`, `3gpp_stats`, `3gpp_spec_butler`, `3gpp_spec_downloader`,
  `scas_browser`, `scas_doc_processor`, `sa3_document_manager` and `mirko`.
  This backup is under `/tmp` and therefore ephemeral; copy it somewhere
  durable before removing local legacy checkouts.
- **Target state:** `/home/ben/glue-parallel-run/state` (551 MB), configs per
  role, reports under `/home/ben/glue-parallel-run/reports`, and Mirko
  credentials only in `/home/ben/glue-parallel-run/secrets/mirko-credentials.json`
  (mode `0600`).
- **Apply result:** all six roles reported `Copied`/`ok`: Specs catalog 3814
  entries; SCAS 196 docs / 1061 tests / 2735 links + 3.0 MB log + 68 ZIPs;
  Stats 1504 meetings / 16839 persons / 1695 orgs / 338279 attendance +
  1505 snapshots + 24 workbooks + 52 artifact run
  `4dc3d673786f69478a70e4dd638948c8b47abf38f8d1f9d38e9e7d8889907999`;
  SA3 6 workbooks + 6 manifests; Mirko `SA3-130` 476 files + DB snapshot +
  mail source; Hub expected warning (no local legacy `state/` feed/daily).
- **Parallel run:** all six Glue roles started on loopback ports
  `18101..18105` (internal sockets under `/home/ben/glue-parallel-run/runtime`),
  all 22 smoke checks passed, all four target SQLite databases returned
  `integrity_check = ok`, and the 2127-file legacy manifest was unchanged.
  The run wrote PIDs/ports and RSS reports under the target root's `reports/`
  directory (not retained with the target root).
- **Still not performed:** production/NixOS deployment, stopping legacy
  services, full production-sized PARITY matrix, staging rollback rehearsal and
  production cutover/retirement. Parity for the seven non-Mirko tools was
  accepted by the user on 2026-12-29; Mirko parity remains open. Legacy state
  directories remain read-only and no legacy service was stopped or disabled.

### Return to the old setup (rollback)

The old setup's Git baseline is the pre-migration Glue commit
`d18b682b36d94f0595bf644944dab3fc1e037c83` (tag
`old-setup-pre-migration-d18b682`). The historical target root
`/home/ben/glue-parallel-run` is no longer present; if you recreate a target
root, stop its roles first. To return explicitly to the old setup:

```bash
# 1. Stop the migrated Glue roles (leaves legacy services untouched).
python3 /home/ben/Workspace/3gpp_glue/deploy/parallel-run/parallel_run.py \
  --root /home/ben/glue-parallel-run stop

# 2. Return the Glue checkout to the specific pre-migration commit.
cd /home/ben/Workspace/3gpp_glue
git switch -c rollback-old-setup d18b682b36d94f0595bf644944dab3fc1e037c83

# 3. Restore legacy data from the temp backup only if it is needed/changed.
rsync -a --delete \
  /tmp/opencode/pre-migration-backup-20261226-103147/<repo>/ \
  /home/ben/Workspace/<repo>/

# 4. Run the old tools from their original paths as before.
```

The legacy repositories and their state were not modified by the migration, so
step 2 plus starting the legacy services is sufficient for normal rollback; the
temp backup is the safety copy if any legacy data must be restored. Keep the
migrated target root aside (or move it back from a backup) only if its state is
needed for analysis. No production cutover/retirement is implied by this local
migration.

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

The 2026-12-23 preflight rehearsal did not start new role processes; the
2026-12-26 executed migration started all six roles side by side (section 0).

### Local parallel-run rehearsal (2026-12-23, MIG-NEXT-01..05 local scope)

The next-step rehearsal was executed locally with
`deploy/parallel-run/parallel_run.py` (release `glue` binary) against a fresh
`/tmp/opencode/glue-parallel-run` target and the same read-only legacy sources:

- **Configs/permissions (MIG-NEXT-01):** six role configs, distinct state
  dirs/internal sockets, loopback public ports `18091..18095`, root mode `0700`,
  state dirs `0750`, configs `0640`, per-role operator token files `0600`;
  legacy paths are separate and untouched. The NixOS example
  `deploy/parallel-run/nixos-parallel.nix` evaluates with assertions passing,
  state `/var/lib/glue-parallel`, runtime `/run/glue-parallel`, per-role
  `glue-parallel-*` users, and daily/sync/fetch/mail-scan timers disabled.
- **Dry-run (MIG-NEXT-02):** reports reviewed for all six roles: Specs catalog
  3814 / archive 0; SCAS 196 docs / 1061 tests / 2735 links + 3.0 MB log + 68
  ZIPs (warnings skipped `__pycache__`, `tests`); Stats 1504 meetings / 16839
  persons / 1695 orgs / 338279 attendance + 1505 snapshots (428.9 MB) + 24
  workbooks + 52 planned artifacts (warning: no review/overrides CSV); SA3 6
  workbooks + 6 manifests; Mirko `SA3-130` 476 files (43.9 MB) + 5.1 MB DB
  snapshot; Hub expected warning (no local legacy `state/` feed/daily). Dry-run
  wrote zero target state files.
- **Apply (MIG-NEXT-03):** all six roles reported `Copied`; target reports are
  under `reports/migrate/`; the Mirko one-time password is stored separately in
  `secrets/mirko-credentials.json` (mode `0600`) and stripped from reports.
  Target SCAS/Stats/Mirko/registry SQLite `PRAGMA integrity_check` returned
  `ok`; target DB counts match legacy.
- **Side-by-side smoke (MIG-NEXT-04):** all six migrated Glue roles started on
  their local listeners (legacy local services are not running in this
  workspace; legacy sources were used read-only as comparison oracles). All
  smoke checks passed: role health/manifests; Specs catalog count/status/search;
  SCAS counts/search/updates; Stats counts/imported run (52 artifacts); SA3
  cached index count/manifests/cached search; Mirko `SA3-130` running +
  healthy with 1109 tdocs / 622 artifacts / 208 emails / 13 notes, gateway
  route redirect; Hub landing/health/activity/events/analytics/AIS pages and
  peer health probes (operator pages `/meetings` and `/mail` redirect to login
  as expected).
- **Real-copy parity/RSS/rollback (MIG-NEXT-05 local scope):** the local
  checks above cover the migrated read/operation paths on the real legacy
  copies. Release idle/peak RSS (`/proc/<pid>/status`): Specs 20.98 MiB, SCAS
  20.82/21.91 MiB, Stats 17.48/18.45 MiB, SA3 21.73 MiB, Meetings supervisor
  18.95 MiB + session child 17.24 MiB (36.19 MiB combined), Hub 17.34 MiB.
  Local rollback rehearsal stopped all 7 processes, moved target `state/` and
  `runtime/` to `rolled-back/`, and verified the 2127-file legacy manifest was
  byte-for-byte unchanged (legacy sources remain the rollback source).

Defects found by this real-data parallel run and fixed in `3ab999e`:

| ID | Role/area | Legacy result/command | Glue result/command | Severity | Status/fix commit |
| --- | --- | --- | --- | --- | --- |
| DEF-1 | Mirko session health | Legacy `SA3-130` folder runs despite historical degraded sync state from malformed draft filenames | Migrated session `/internal/v1/health` returned `healthy=false`, so supervisor killed/restarted it as failed (`startup health check timed out: health probe reported unhealthy`) | major | fixed in `3ab999e`: added `process_healthy` liveness flag preferred by supervisor probe; domain `healthy=false` remains visible |
| DEF-2 | SQLite migration cleanup | — | `snapshot_sqlite` left `.glue-migrate-sqlite-*.tmp-wal/-shm` sidecars next to migrated `SA3-130/mirko.sqlite` | minor | fixed in `3ab999e`: remove temp WAL/SHM/journal sidecars on success/failure + regression assertion |
| DEF-3 | Runbook route | Legacy Hub nav uses `/meetings` for session admin | Runbook referenced Hub `/mirko` (HTTP 404) | minor | fixed in this doc: route is `/meetings` |

Remaining MIG-NEXT-05/06 work is deployment/staging-specific and was not
executed here: NixOS staging deployment + systemd rollback rehearsal, live
legacy-service side-by-side comparison on the deployment host, full PARITY
matrix on production-sized copies, M-network/M-doc/M-nix/M-web gates,
`GAP-STATS-DEVIATIONS` acceptance, and the approval-required production
cutover/retirement.

## 2. Prepare side-by-side Glue configs and state dirs

- Keep every legacy service and legacy state directory as-is.
- Create Glue role configs with **new, distinct** `state_dir`s, sockets and
  public ports from the legacy services. Do not point target paths at legacy
  directories. A ready NixOS example is `deploy/parallel-run/nixos-parallel.nix`
  and a local rehearsal helper is `deploy/parallel-run/parallel_run.py`.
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
  `/ais-report`, `/analytics`, `/meetings` session admin, `/mail` sources; compare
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

### Cutover execution status (2026-12-26, archival updated 2026-12-31)

The local migration run is recorded as complete, but production
cutover/retirement is **not completed** on this workstation:

| Gate/action | Status |
| --- | --- |
| Local migration + 22 smoke checks + DB integrity + 2127-file legacy manifest unchanged | done 2026-12-26 (historical target `/home/ben/glue-parallel-run`, no longer present) |
| Local rollback rehearsal (stop, move target state/runtime aside, legacy unchanged) | done 2026-12-23 |
| Automated verification (`fmt`, 2087 tests, `clippy -D warnings`, 43 web TS tests/build, offline Nix flake/module-eval) | done 2026-12-26 |
| Legacy local services present to stop/disable | none running; NFS legacy mounts `/mnt/svc-specbutler` and `/mnt/svc-scasbrowser` unavailable (`No such device`) |
| Production-sized copies / full PARITY matrix / `M-network`, `M-doc`, `M-web`, `M-nix` manual gates / `GAP-STATS-DEVIATIONS` acceptance | user accepted parity for the seven non-Mirko tools on 2026-12-29; Mirko parity still open |
| NixOS staging deployment, systemd cutover in role order, Caddy/TLS, service users/secrets | not run in this repo's recorded evidence; `nix-vps` cutover is tracked in the `nixos-config` repository (`GLUE_MIGRATION.md`) |
| Archive legacy repositories | partial (2026-12-29, GitHub mirrors updated 2026-12-31): user accepted parity for `3gpp_spec_butler`, `scas_browser`, `sa3_document_manager`, `3gpp_spec_downloader`, `3gpp_hub`, `scas_doc_processor` and `3gpp_stats`. GitHub remotes `bnlrnz/3gpp_hub`, `bnlrnz/3gpp_stats`, `bnlrnz/3gpp_spec_butler`, `bnlrnz/scas_browser`, `bnlrnz/sa3_document_manager` and `bnlrnz/scas_doc_processor` archived via `gh repo archive`; `bnlrnz/3GPP_Spec_Downloader` intentionally left unarchived per instruction. GitLab remotes under `gitlab.temislab.de:sz31/` remain unarchived pending a GitLab token/`glab` login. Local checkouts were left untouched. `mirko` is intentionally not archived yet. |

The old-setup rollback commit `d18b682b36d94f0595bf644944dab3fc1e037c83`
(tag `old-setup-pre-migration-d18b682`) and the temp backup remain intact.
The seven accepted legacy repositories are read-only references and local
checkouts remain in place; do not archive `mirko` until its parity is accepted.
Phase 8 production cutover/retirement on the deployment host therefore remains
pending, including the remaining GitLab remote archival step.
