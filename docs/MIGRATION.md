# State migration (Phase 8, pre-cutover / parallel run)

This document records the implemented one-off migration tooling for legacy
role state and the operational notes for running the legacy tools and Glue
side by side.

**Scope of this work:** migration into the new Glue role state directories is
implemented and tested offline. **Production cutover and retirement are not
performed by this tooling:** the migration commands never stop or disable old
services, replace systemd units or move/delete legacy state, and are never run
against production state automatically. Old and new variants can run in
parallel while defects are checked.

Legacy state directories remain read-only references. Migration reads legacy
state and writes only the configured Glue target state. Parity was accepted
for the seven non-Mirko tools on 2026-12-29 (`3gpp_spec_butler`,
`scas_browser`, `sa3_document_manager`, `3gpp_spec_downloader`, `3gpp_hub`,
`scas_doc_processor`, `3gpp_stats`); Mirko parity and production cutover remain
open. Remote repository archival is tracked in
`docs/MIGRATION_NEXT_STEPS.md`.

## Commands

Each role is migrated through the `glue` binary against the target role's
Glue configuration (`-c <role-config>`), so target paths honour the role's
`state_dir` and explicit `[specs]` / `[scas]` / `[stats]` / `[sa3]` /
`[meetings]` path overrides without consulting legacy environment variables
(`SPEC_BUTLER_*`, `SCAS_DB`, `GPPSTATS_*`).

```bash
# Inspect a migration without writing target state:
glue migrate <role> -c <role-config> --source <legacy-dir> --dry-run --json

# Apply the migration (repeat per role; recommended order matches cutover):
glue migrate specs    -c <specs-config>    --source <spec-butler-root>   [--archive-dir <dir>] [--catalog <file>]
glue migrate scas     -c <scas-config>     --source <hub-state-dir>      [--database <file>] [--update-log <file>] [--archive-dir <dir>] [--ais-dir <dir>] [--reports-dir <dir>]
glue migrate stats    -c <stats-config>    --source <stats-data-dir>     [--snapshots-dir <dir>] [--database <file>] [--workbooks-dir <dir>] [--registry <file>] [--resolution-dir <dir>] [--artifacts-dir <dir>] [--no-artifacts]
glue migrate sa3      -c <sa3-config>      --source <sa3-workdir>
glue migrate meetings -c <supervisor-config> --source <mirko-meetings-root|portable-folder> [--id <id>] [--slug <slug>] [--display-name <name>] [--tag <tag>]...
glue migrate hub      -c <hub-config>      --source <hub-state-dir>      [--feed <feed.sqlite>] [--daily <daily.json>]

# Common options everywhere:
#   -c <config>        target role config (required; config role must match)
#   --source           legacy root directory (alias: --legacy-dir)
#   --dry-run          validate and report without touching target state
#   --overwrite        atomically replace conflicting existing target files;
#                      without it, differing existing targets fail loudly
#   --json             machine-readable report
```

`migrate meetings` also accepts the alias `mirko`. A leading global config
flag works as with other subcommands: `glue -c <role-config> migrate <role> ...`.

All source paths are read-only. `--dry-run` writes nothing to either legacy or
target state. Existing identical target files are skipped; differing target
files are refused unless `--overwrite` is passed. Each target file is written
to a temporary sibling and atomically renamed; SQLite databases are copied with
SQLite's online backup API from a read-only source connection and verified
with `PRAGMA integrity_check` before replacing the target. Running migration
while an old writer is active therefore yields a consistent point-in-time
database snapshot; run migrations before starting the matching new Glue role
(or stop the new role while re-running a migration), because the replaced
target database file is a new inode.

## Role mappings

### Specs (`glue migrate specs`)

| Legacy source | Glue target | Notes |
| --- | --- | --- |
| `<spec-butler>/static/*.pdf|*.doc|*.docx` (top-level) | `<state_dir>/archive/` | Only archive documents are copied. Legacy static assets (`app.js`, `style.css`, favicons) are excluded because Glue serves embedded assets. Index validation compares the migrated archive entry count with the legacy index. |
| `<spec-butler>/data/spec_titles.json` | `<state_dir>/catalog.json` | Parsed with the tolerant legacy catalog loader before copying and re-validated after migration. Missing catalog is allowed (packaged seed stays in effect). Malformed catalog fails migration. |

Not migrated: legacy job JSON files, old fetch scripts/state. The Specs
control database is created fresh by the new role.

### SCAS (`glue migrate scas`)

Default hub-state layout (`--source` points at the legacy Hub state directory):

| Legacy source | Glue target | Notes |
| --- | --- | --- |
| `<hub-state>/scas/scas.db` | `<scas-state>/scas.db` | Online read-only snapshot; core `doc`/`test`/`test_to_doc` tables and `PRAGMA integrity_check` are validated on both source and target; optional AIS tables/counts are detected. |
| `<hub-state>/scas/update.log` | `<scas-state>/update.log` | Copied verbatim. |
| `<hub-state>/scas/*.zip` | `<scas-state>/archive/` | Downloaded legacy ZIP archives; `scas.db*`, logs and `etsi/` are skipped. |
| `<hub-state>/ais/*` | `<scas-state>/ais/` | AIS N2 / Verzeichnisse input PDFs. |
| `<hub-state>/reports/*` | `<scas-state>/reports/` | Generated `latest.md`, `latest.json` and report artifacts. |

`--source` also accepts a legacy hub repository root containing `state/scas/`,
and a SCAS document-processor directory containing `scas.db` and `update.log`
(structured ZIPs from `--archive-dir`; per-part overrides cover split legacy
checkouts). `scas.db.bak` and the legacy `etsi/` download cache are not copied
(the new pipeline refreshes cached ETSI PDFs); a warning is recorded for the
skipped cache. Existing AIS/Verzeichnisse PDFs are copied and can be reused by
the new `ais-report-update` operation offline.

### Stats (`glue migrate stats`)

| Legacy source (default under `--source`) | Glue target | Notes |
| --- | --- | --- |
| `raw/` if present, else `cache/` | `<stats-state>/snapshots/` | Top-level snapshot files (`meetings.json`, `part_*.json`, ...). |
| `db/3gpp.sqlite` | `<stats-state>/3gpp.sqlite` | Online read-only snapshot; validated with the canonical Stats database validator (required tables, integrity check, row counts). |
| `meetings.toml` | `<stats-state>/meetings.toml` | Copied verbatim. Without it, discovered fallback workbooks are migrated instead with a warning. |
| Workbooks referenced by the registry (or discovered `TDoc_List_Meeting_SA3#*.xlsx` when no registry) | `<stats-state>/workbooks/` | Parsed with the Stats meeting-workbook dialect before copy; missing registry entries are warned about and left missing, matching legacy reporting. Unregistered workbooks are not copied when a registry exists. |
| `resolution/`, `resolve/`, `gpp_stats/resolve/` (first present; or `--resolution-dir`) | `<stats-state>/resolution/` | Existing `review.csv` / `overrides.csv` copied; overrides validate with the Stats resolver. |
| Curated legacy chart outputs | `<stats-state>/artifacts/` as one immutable imported run | Root-level `*.png`/`*.gif` plus their matching `.txt` sidecars, and all supported files under `out/`; `requirements.txt` and other unrelated files are excluded. `--artifacts-dir <dir>` imports a specific output directory instead; `--no-artifacts` skips import. Import uses the existing immutable run format (`legacy-stats` label), records provenance/digest, and reuses the existing run on identical content. |

Legacy Hub analytics cache directories are derived caches and are not migrated
directly; their outputs are covered by importing the Stats output directory,
and new Hub Analytics reads the new Stats runs through the Stats internal API.
The intentional Stats clean `delegate`/`coop` revision filtering
(`G-STATS-EXPECTED-CHANGE`) still applies to newly rendered charts; migrated
historical outputs are preserved verbatim as imported legacy artifacts.

### SA3 (`glue migrate sa3`)

| Legacy source | Glue target | Notes |
| --- | --- | --- |
| `<sa3-workdir>/meeting_index_<meeting>.xlsx` | `<sa3-state>/workbooks/meeting_index_<meeting>.xlsx` + deterministic `.manifest.json` | Each workbook is validated with the SA3 dialect before and after copy. Manifests use schema version 1, source `fallback` (documented legacy-cache import origin), SHA-256/size of the workbook, and the legacy file mtime as both `remote_mtime` and `updated_at` so conditional loads avoid unnecessary re-downloads. |
| `<sa3-workdir>/downloads/*` | `<sa3-state>/downloads/` | Regular top-level files are copied; other file kinds are skipped with warnings. |

Previously generated Markdown table files, control DB/operations and locks are
not migrated (tables are regenerated; control state is fresh). The legacy
workbook names must remain canonical `meeting_index_<meeting>.xlsx` names;
invalid meeting identifiers fail validation.

### Mirko (Meetings supervisor: `glue migrate meetings` / alias `mirko`)

`--source` can be a legacy Mirko meetings root (or a Mirko checkout containing
`meetings/`), or a single portable meeting folder. Each legacy portable folder
becomes a supervisor-managed session:

- Folder contents are copied into `<meetings-state>/sessions/<session-id>`
  atomically (mode-preserving) except `mirko.sqlite` sidecars; `mirko.sqlite`
  is snapshotted with SQLite's online backup API and opened through the target
  `MeetingFolder` (applying the embedded Mirko migrations to the copy only).
- Session id is derived from the folder basename (`SA3-130`) or `--id` for a
  single folder; slug defaults to the lowercase id (`sa3-130`) or `--slug`.
  Display name defaults to `meeting.title`; tags default to the folder's
  effective legacy tags (`[meeting.id]`, e.g. `SA3#130`) and can be overridden
  with repeated `--tag`.
- Legacy per-session `mail` settings (`mbox`/`eml`) are migrated into named
  global central-mail source rows (deterministic `legacy-...` names, reusing an
  existing identical kind/path). The migrated folder's root `mail_sources`
  selection is persisted atomically; the legacy `mail` block is preserved
  verbatim and the legacy folder is never changed.
- A fresh supervisor session credential (one-time password, 24 chars) is
  generated and only its PBKDF2 hash is stored in the supervisor registry. The
  plaintext is printed once in the migration report/output and never stored or
  logged elsewhere. The report also shows the share path (`/<slug>/`). Registry
  rows start `stopped` with desired state `running`; the normal supervisor
  lifecycle/Hub admin or `glue meeting` controls start, stop, share and delete.
  Existing registry conflicts are rejected before copying; `--overwrite`
  replaces only an unregistered existing target folder. Re-importing a folder
  whose session is already registered requires deleting/purging that session
  first (or migrating into a fresh state directory).
- Symlinks/non-regular entries inside legacy folders are skipped with warnings;
  missing legacy mailbox paths are recorded as source warnings by the existing
  legacy-mail migration and surface later in central-mail health. Shared
  mailboxes are read-only for both variants while they run in parallel.

### Hub (`glue migrate hub`)

| Legacy source | Glue target | Notes |
| --- | --- | --- |
| `<hub-state>/feed.sqlite` `events` table | `<hub-state>/operations.db` `hub_events` aggregate | Legacy rows are imported under source `legacy-<original-source>` (original source retained in payload as `legacy_source`) so they never collide with live peer cursors. Legacy `title`/`detail`/`subject`/`url` columns are folded into payload fields used by the new feed read model. Severity `warn` normalizes to Glue `warning`. Rows with invalid `created_at` are skipped and counted. Re-runs are idempotent (`INSERT OR IGNORE` on source/id). |
| `<hub-state>/daily.json` | `<hub-state>/operations.db` `hub_meta` `daily_report` | Last daily report is converted to the new report shape (results, notified, computed failed flag, normalized event severities). An existing target daily report is preserved unless `--overwrite`. |
| — | `hub_meta` `daily_event_cursor` | Initialized (when absent, or on `--overwrite`) to the current maximum `hub_events` id so historical imported events are not re-notified by the first new daily digest. |

Old `jobs/*.json`, `actions/*.json`, analytics cache and other derived legacy
Hub files are deliberately not resumed. Legacy `reports/`, `ais/` and
`scas/` are migrated by `glue migrate scas`; the Hub reads them through the
SCAS internal API. Old Hub direct filesystem writes are not reintroduced.

## Parallel-run and rollback procedure

A ready side-by-side NixOS example and local rehearsal helper are under
`deploy/parallel-run/`; local rehearsal results and the defect log are recorded
in `docs/MIGRATION_NEXT_STEPS.md`.

1. Keep all legacy services running and legacy directories untouched.
2. For each role in recommended cutover order (Specs, SCAS, Stats, SA3,
   Mirko, Hub), run `--dry-run --json` first, review counts/warnings, then run
   the same command without `--dry-run` against the new role's config.
   Migrate before starting the new role (or stop it while migrating) because
   target database files are atomically replaced.
3. Start the new Glue role(s) on their configured sockets while legacy tools
   remain up; compare reads, generated outputs and reports. New Glue state uses
   its own control DBs, locks, artifacts and mail store.
4. Rollback / return to the old setup at any point before cutover:
   - Stop the new Glue roles (e.g. `python3 deploy/parallel-run/parallel_run.py
     --root <target-root> stop`).
   - Restore the old Glue code/config baseline by checking out the specific
     pre-migration commit: `git switch -c rollback-old-setup
     d18b682b36d94f0595bf644944dab3fc1e037c83` (tag
     `old-setup-pre-migration-d18b682`), then restart the legacy services from
     their original directories.
   - Legacy directories are the rollback source and were never modified by
     migration; the required pre-migration temp backup is
     `/tmp/opencode/pre-migration-backup-20261226-103147/` for the local run
     (take an equivalent temp copy before any deployment migration). Restore
     from it with `rsync -a --delete
     /tmp/opencode/pre-migration-backup-20261226-103147/<repo>/
     <legacy-root>/<repo>/` only if legacy data must be recovered.
   - Discard/move aside the new target state directories (or restore a
     pre-migration target snapshot taken before `--overwrite`). If the new
     variant already wrote state that must be kept for analysis, copy it aside
     before discarding; legacy and new state are not synchronized after
     migration.
   - The local migration executed on 2026-12-26 into the temporary
     `/home/ben/glue-parallel-run` target is recorded in
     `docs/MIGRATION_NEXT_STEPS.md` section 0; that target root is no longer
     present on this workstation. The `/tmp` pre-migration backup is ephemeral:
     copy it somewhere durable before relying on it or removing local legacy
     checkouts.
5. After defects are resolved, an explicit Phase 8 cutover (stopping old
   writers, accepting parity on migrated real copies, per-role RSS benchmarks,
   rollback rehearsal on staging, disabling old services and archiving legacy
   remotes) remains a separate approval-required step. Parity for the seven
   non-Mirko tools was accepted on 2026-12-29 and their GitHub mirrors were
   archived; Mirko parity and production cutover remain pending.

## Verification notes

Implemented automated coverage (offline, synthetic fixtures):

- `glue-core` migration helpers: atomic copy, conflict/overwrite, symlink
  rejection, online SQLite snapshot of a live WAL database, integrity failure
  cleanup.
- Per-role integration tests (`crates/glue-specs|glue-scas|glue-stats|glue-sa3|glue-meetings|glue-web/tests/migrate.rs` /
  `hub_migrate.rs`) and `crates/glue-cli/tests/migrate_cli.rs` covering
  dry-run non-mutation, role mismatch errors, source validation, count checks,
  conflict/`--overwrite` behavior, idempotent file/feed import, mail settings
  and credential registration for Mirko, and CLI JSON/human output.

Parity for the seven non-Mirko tools was accepted on 2026-12-29 (see
`docs/MIGRATION_NEXT_STEPS.md` section 6); no production cutover/retirement is
implied by that acceptance.

Not run / deferred manual or live gates (unchanged from the parity docs):
Mirko parity acceptance, migration against real production/staging state (the
local Hub legacy state had no `feed.sqlite`/`daily.json`, so Hub import was
only exercised against missing data), live 3GPP/ETSI/BSI/portal/SMTP/archive
network checks, real LibreOffice/document checks, browser/accessibility
walkthroughs, NixOS staging deployment/systemd rollback rehearsal, per-role
RSS benchmarks on production-sized copies, and production cutover/retirement.
