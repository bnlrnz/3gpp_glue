# 3GPP Glue

One Rust codebase replacing the separate 3GPP web tools, CLIs and background
jobs with a shared architecture while keeping their standalone subdomains and
local-first data.

**Planning documents**

- [SPEC.md](SPEC.md) — architecture, module ownership, storage, interfaces and
  quality requirements
- [PARITY.md](PARITY.md) — feature inventory from the old repositories,
  intentional changes and acceptance coverage
- [ROADMAP.md](ROADMAP.md) — phased delivery, spikes, cutover gates and risks
- [docs/MIGRATION.md](docs/MIGRATION.md) — Phase 8 offline state migration
  (`glue migrate`), parallel-run notes and rollback (cutover pending)
- [docs/MIGRATION_NEXT_STEPS.md](docs/MIGRATION_NEXT_STEPS.md) — parallel-run
  execution checklist, rehearsal results and defect-comparison next steps
- [deploy/parallel-run](deploy/parallel-run/README.md) — side-by-side NixOS
  example config and local parallel-run rehearsal helper

Status: implementation through Phase 7, Hub parity completion (HUB-01..10),
Specs catalog/sync exposure, offline Phase 8 state migration tooling and local
parallel-run rehearsal/copy parity checks; local migration executed
2026-12-26 into `/home/ben/glue-parallel-run` with pre-migration temp backup
under `/tmp/opencode/pre-migration-backup-20261226-103147/` and old-setup
rollback commit `d18b682b36d94f0595bf644944dab3fc1e037c83` (tag
`old-setup-pre-migration-d18b682`); production cutover/retirement, staging
deployment/rollback rehearsal and remaining manual/staging gates remain pending.
Legacy parity acceptance (2026-12-29): the seven non-Mirko tools
(`3gpp_spec_butler`, `scas_browser`, `sa3_document_manager`,
`3gpp_spec_downloader`, `3gpp_hub`, `scas_doc_processor`, `3gpp_stats`) are
accepted and cleared for archival; GitHub remotes `bnlrnz/3gpp_hub`,
`bnlrnz/3gpp_stats`, `bnlrnz/3gpp_spec_butler`, `bnlrnz/scas_browser`,
`bnlrnz/sa3_document_manager` and `bnlrnz/scas_doc_processor` are archived
(`bnlrnz/3GPP_Spec_Downloader` intentionally not archived), the five GitLab
remotes remain pending a GitLab token, and `mirko` is intentionally left
unarchived until its parity is accepted.

Scope: `3gpp_hub`, `3gpp_stats`, `3gpp_spec_butler`, `scas_browser`,
`scas_doc_processor`, `sa3_document_manager`, `mirko`, plus the downloader
previously in `3gpp_spec_downloader`. `scas_test_framework` stays separate.
