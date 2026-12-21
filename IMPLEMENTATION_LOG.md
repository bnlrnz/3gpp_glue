# 3GPP Glue — Implementation Log

This file is maintained by the orchestrating agent only. Subagents must never
edit it. It is the resumable task graph and integration record.

## Environment notes

- Rust toolchain available via Nix store (the rustup shim's interpreter is
  missing). Use:
  `PATH=/nix/store/7ab7f0igrr7w2qj5j1kgfcql2xmzkrxg-rustc-wrapper-1.99.1/bin:/nix/store/qcvz2m54clyc8ay5p072yaks19wyq9hw-cargo-1.99.1/bin:/nix/store/v5jxqwd2fx77y1id0blk0bkiwq0jcdyd-rustfmt-1.99.1/bin:/nix/store/2b629451z90vqa2bj3hn3q54v298j7r4-clippy-1.99.1/bin:$PATH`
  (helper: `/tmp/opencode/rust-env.sh`, source it or prepend those dirs).
- Node/npm are on PATH (`node 22`/`npm 10` available via `/home/ben/.local/bin`).
- Nix is available; flake checks may need network for initial nixpkgs fetch.
- Legacy repositories under `/home/ben/Workspace/*` are read-only references.

## Baseline state (2026-12-21)

- Initial commit `fd8c3cc` contains README.md, SPEC.md, PARITY.md, ROADMAP.md.
- No implementation exists yet.
- Untracked `orchestrator-run.md` is the operator prompt; kept as reference,
  not part of product code.

## Phase 0 — Foundation and Hub shell (task graph)

Phase goal (ROADMAP.md §Phase 0): workspace, `glue` multi-role executable,
single config schema, role configs, NixOS module skeleton, state dirs,
SQLite/migration helper, operation/task runner with cross-process locks,
per-role event log, Hub cursor aggregation, public/internal Unix listener
split, operator auth/CSRF, shared Askama shell, static asset pipeline, offline
test harness. Exit gate: fmt/clippy/tests/TS typecheck-build/Nix flake check.

| ID | Title | Phase / deps | Crates / scope | Acceptance | Status |
| --- | --- | --- | --- | --- | --- |
| P0-01 | Workspace scaffold + config model/validation | Phase 0 / none | root Cargo.toml/.gitignore, crates/glue-core/src/{lib,config,error,paths}.rs, crates/glue-cli basic | config parse/validate table tests, workspace builds | done (integrated 63da30f; task commit 8338bca; fmt/test/clippy pass) |
| P0-02 | Core SQLite migration helper + atomic files + sidecar | Phase 0 / P0-01 | glue-core::{db,fs,sidecar,secret,text} | migration runner tests (WAL/FK/busy timeout, idempotent), atomic write, sidecar format, path containment | done (integrated 7b2dfcf; task commit 94e4ba8; fmt/test/clippy pass) |
| P0-03 | Operation/task runner, event log, cross-process locks | Phase 0 / P0-02 | glue-core::{ops,events,lock,task} | operation persistence/transitions, flock contention, interrupted-on-restart, event monotonic ids, failure/rerun tests | done (integrated 76aac4c; task commit 167e3a9; fmt/test/clippy pass; 64 glue-core tests) |
| P0-04 | Multi-role HTTP skeleton, listeners, auth/CSRF, shared shell | Phase 0 / P0-02 | glue-web (server, auth, views, assets), glue-cli composition, glue-core config additions | public/internal Unix listener separation, login/logout/CSRF/constant-time compare, healthz/status manifest, SSR shell tests | done (integrated fc55a74; task commit 7daeb31; fmt/test/clippy/npm checks pass) |
| P0-05 | Hub cursor aggregation + dummy operation + feed/SSE | Phase 0 / P0-03, P0-04 | glue-web hub routes/read model, glue-core event cursor | dummy operation via Hub internal API appears in aggregated feed; cursor durability/restart tests; SSE/poll endpoints | done (integrated 6711059; task commit f182342; fmt/test/clippy/npm checks pass; 10 new hub tests) |
| P0-06 | TypeScript asset pipeline + shared UI checks | Phase 0 / P0-04 (web scaffold can start after P0-01) | web/ (tsconfig, esbuild build, thin TS helper), glue-web embedded assets | `tsc --noEmit` + build pass; assets embedded in binary; tests | done (integrated fc8b257; task commit ff459a2; npm ci/typecheck/test/build pass; Rust embedding to be wired in P0-04) |
| P0-07 | Offline test harness + roles start/smoke tests | Phase 0 / P0-04, P0-05 | glue-cli integration tests, fixtures/temp state helpers | spawn each role with temp config, health/status; temp state cleanup; no external network | assigned (worktree /tmp/opencode/glue-p0-07, branch p0-07) |
| P0-08 | NixOS module skeleton + flake checks | Phase 0 / P0-04, P0-06 | flake.nix, nix/, Cargo build | `nix flake check` (or documented environment limitation), generated role configs unit checks | done (integrated 183b181; task commit bed7454; nix build/flake check/module-eval pass; orchestrator follow-up added hub.peers option + check assertion; daily timer remains disabled placeholder) |
| P0-GATE | Phase 0 exit gate | Phase 0 / all above | verification only | fmt, clippy -D warnings, cargo test --workspace, TS typecheck/build, nix flake check | pending |

### Phase 0 assumptions / notes

- Workspace crate names follow SPEC.md §3: `glue-core`, `glue-3gpp`,
  `glue-specs`, `glue-scas`, `glue-stats`, `glue-sa3`, `glue-meetings`,
  `glue-web`, `glue-cli`. Empty domain crates are created as needed when their
  phase starts; Phase 0 creates core, web, cli plus placeholder crates only if
  needed for the workspace layout.
- HTTP stack: axum + tokio + tower; templates via askama; SQLite via rusqlite
  bundled. Keep dependencies minimal.
- Public and internal listeners are separate: TCP/Unix configurable; internal
  exposes `/internal/v1/...` only; public never mounts internal routes.
- Auth: single operator token/password from config/env; session cookie
  HttpOnly; CSRF on all mutations; constant-time compare; secure cookie option.
- Static assets built under `web/` with esbuild + tsc; embedded in binary via
  generated/checked-in build output so runtime has no Node dependency.
- Tests must not access external network or require LibreOffice.

## Integration log

(Entries appended after each integrated task.)
