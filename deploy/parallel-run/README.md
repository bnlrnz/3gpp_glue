# Parallel-run deployment helper

Side-by-side Glue deployment assets for the pre-cutover migration phase. The
legacy tools and their state stay read-only and running; Glue uses separate
state directories, internal sockets, loopback public ports, operator tokens and
one OS user/group per role.

## Files

- `nixos-parallel.nix` — example NixOS host fragment with all six roles using
  `/var/lib/glue-parallel`, `/run/glue-parallel`, loopback ports
  `18091..18095`, per-role service users, runtime secret-file references and
  daily/sync/fetch/mail-scan timers disabled during comparison.
- `parallel_run.py` — local rehearsal helper implementing the same checklist
  without sudo/systemd. It creates the configs/secrets/state under a new target
  root, runs migration dry-run/apply, starts the migrated roles, runs offline
  smoke checks and RSS measurements, verifies legacy files are untouched, and
  performs a local stop/move-aside rollback rehearsal.

## Local rehearsal

Build the release binary first, then run the steps against a new target root:

```sh
cargo build --release --locked -p glue-cli

ROOT=/tmp/opencode/glue-parallel-run
python3 deploy/parallel-run/parallel_run.py --root "$ROOT" prepare
python3 deploy/parallel-run/parallel_run.py --root "$ROOT" dry-run
python3 deploy/parallel-run/parallel_run.py --root "$ROOT" migrate
python3 deploy/parallel-run/parallel_run.py --root "$ROOT" start
python3 deploy/parallel-run/parallel_run.py --root "$ROOT" smoke
python3 deploy/parallel-run/parallel_run.py --root "$ROOT" rss
python3 deploy/parallel-run/parallel_run.py --root "$ROOT" verify-legacy
python3 deploy/parallel-run/parallel_run.py --root "$ROOT" rollback
```

Reports are written under `$ROOT/reports/`. Dry-run/applied migration reports
are saved separately; the Mirko one-time password is stripped from reports and
stored only in `$ROOT/secrets/mirko-credentials.json` (mode `0600`). The helper
refuses a target root that overlaps any legacy source and `verify-legacy`
compares SHA-256/size/mtime snapshots of legacy state files before/after.

Before any migration, back up the legacy repositories/state under temp with
`rsync -a` and record their git commits (prefer a durable backup location; the
local rehearsal used `/tmp/opencode/pre-migration-backup-20261226-103147/`).
The 2026-12-26 local migration used `--root /home/ben/glue-parallel-run`; that
temporary target root is no longer present, and the concrete recorded results
and rollback procedure are in `docs/MIGRATION_NEXT_STEPS.md` section 0.

To return to the old setup, stop the migrated roles (`parallel_run.py --root
<target-root> stop`) and check out the specific pre-migration Glue commit
`d18b682b36d94f0595bf644944dab3fc1e037c83` (tag
`old-setup-pre-migration-d18b682`); legacy paths remain untouched and can be
restored from the temp backup if needed.

## Deployment (NixOS)

1. Import `nixos-parallel.nix` (or copy its role layout) into the host config
   and provide the per-role token files under `/run/secrets/` via the host's
   secret mechanism (never the Nix store).
2. Deploy/switch the host so the Glue role users own
   `/var/lib/glue-parallel/<role>` and `/run/glue-parallel/<role>`. Keep all
   legacy services running.
3. Run the `glue migrate <role> --dry-run --json` commands from
   `docs/MIGRATION_NEXT_STEPS.md` against the deployment legacy state and review
   the reports before applying.
4. Apply each role migration into `/var/lib/glue-parallel/<role>` before
   starting its Glue service, save reports and Mirko credentials separately,
   then start the Glue roles and compare as described in
   `docs/MIGRATION_NEXT_STEPS.md`.
