# 3GPP Glue

Glue is one Rust service stack that replaces the separate 3GPP web tools, CLIs
and background jobs with a shared architecture while keeping their standalone
subdomains and local-first data. One executable (`glue`) runs every role; each
role reads one TOML configuration file and owns its own state directory.

## Roles

| Role | Replaces | Surface |
| --- | --- | --- |
| `hub` | `3gpp_hub` | Integrated overview, activity feed, jobs/actions, analytics gallery, AIS report view, central mail and Hub daily digest |
| `specs` | `3gpp_spec_butler` + `3gpp_spec_downloader` | Specification archive index, title catalog, search, fetch and sync |
| `scas` | `scas_browser` + `scas_doc_processor` | SCAS test-case browser, edition comparison, ZIP/ETSI ingest, AIS/NESAS reports |
| `stats` | `3gpp_stats` | Stats portal ingest, attendance/country/contribution analysis and chart/GIF recipes (internal API only) |
| `sa3` | `sa3_document_manager` | SA3 meeting indexes, filter language/builder, contribution tables, document downloads and MCP |
| `meetings-supervisor` | `mirko` | Portable Mirko meeting sessions, supervisor/gateway, sharing and central mail scanning |

## Requirements

- Rust toolchain and Cargo to build from source (stable toolchain; see
  `Cargo.toml`).
- Nix (optional) for `nix build .#glue` and the `services.glue` NixOS module.
- Node.js/npm only if you change `web/src/` and rebuild `web/dist/`; the
  compiled assets are committed and embedded in the binary.
- LibreOffice (`soffice`) only for converting legacy `.doc` files. It is not
  needed for PDF/DOCX handling.
- Specs fetch/sync operations use an external downloader script configured via
  `SPEC_DOWNLOADER`. Other roles and Specs search/indexing do not need Python.

## Build and test

```sh
# Binary build
cargo build --release --locked -p glue-cli
./target/release/glue --help

# Or build with Nix
nix build .#glue

# Rust checks
cargo fmt --all -- --check
cargo test --workspace --locked
cargo clippy --workspace --all-targets --locked -- -D warnings

# Web assets (only after changing web/src)
cd web
npm ci
npm run typecheck
npm test
npm run build
```

The Nix build and tests are offline-friendly; live network and production
deployments are separate manual checks.

## Configuration

Every role needs a TOML file with `role`, `state_dir`, its listeners and (for
public roles) an `[auth]` operator credential reference. Secrets are always
runtime file or environment references — never inline values. Unknown TOML
fields are rejected, and the `serve --role` value must match `role`.

Minimal public role (repeat for `specs`, `scas`, `sa3`, and `hub`, changing
the paths and role name):

```toml
role = "specs"
state_dir = "/var/lib/glue/specs"
public_listener = "unix:/run/glue/specs/public.sock"
internal_listener = "/run/glue/specs/internal.sock"

[auth]
operator_credential = { file = "/run/secrets/glue-specs-token" }
```

`stats` is internal-only and has no public listener or operator auth. The
meetings supervisor uses `role = "meetings-supervisor"` and its public gateway
listener. Role-specific sections (`[hub]`, `[specs]`, `[scas]`, `[stats]`,
`[sa3]`, `[meetings]`) are optional and default to paths under `state_dir`.
See:

- `fixtures/hub/example-hub.toml` for a complete Hub configuration example
  (peers, apps, jobs/actions, mail and watchlists)
- `nix/module.nix` for every supported option, default and generated config
- `docs/decisions/SA3_CONFIG_AND_MCP.md` for SA3 archive/MCP fields

Run one role in the foreground:

```sh
glue -c /etc/glue/hub.toml serve --role hub
# equivalent:
glue serve --role hub -c /etc/glue/hub.toml
```

The `glue` binary also exposes role CLI operations (`glue specs ...`,
`glue scas ...`, `glue stats ...`, `glue meeting ...`, `glue daily`,
`glue mcp`, and `glue migrate ...`). Run `glue --help` for the full command
list.

## NixOS deployment

The flake exposes `nixosModules.default`, which creates per-role system users,
state/runtime directories, `/etc/glue/<role>.toml` configs, systemd units and
optional daily/sync/fetch/mail-scan timers. Secrets stay outside the Nix store
as runtime file/environment references.

```nix
{
  inputs.glue.url = "github:bnlrnz/3gpp_glue";

  # In a host module:
  imports = [ inputs.glue.nixosModules.default ];

  services.glue = {
    enable = true;
    stateDir = "/var/lib/glue";
    runtimeDir = "/run/glue";

    hub = {
      enable = true;
      auth.operatorTokenFile = "/run/secrets/glue-hub-token";
      publicListener = "unix:/run/glue/hub/public.sock";
    };
    specs = {
      enable = true;
      auth.operatorTokenFile = "/run/secrets/glue-specs-token";
      publicListener = "unix:/run/glue/specs/public.sock";
    };
    scas = {
      enable = true;
      auth.operatorTokenFile = "/run/secrets/glue-scas-token";
      publicListener = "unix:/run/glue/scas/public.sock";
    };
    stats = {
      enable = true;
      fetch.enable = true; # needs GPPSTATS_USER / GPPSTATS_PASSWORD via extraEnvironmentFile
    };
    sa3 = {
      enable = true;
      auth.operatorTokenFile = "/run/secrets/glue-sa3-token";
      publicListener = "unix:/run/glue/sa3/public.sock";
    };
  };
}
```

Terminate public TLS and route vhosts to each role's listener in the host's
Caddy configuration (the module does not own Caddy vhosts). The meeting
supervisor role is optional and uses `services.glue.meetingsSupervisor`. The
example fragment in `deploy/parallel-run/` is only for side-by-side comparison
with legacy services; it is not a production deployment template.

## Authentication and routes

Public roles (`hub`, `specs`, `scas`, `sa3`) serve a login page at `/login`
and require the operator token from the configured credential reference. The
session cookie is HttpOnly and `Secure` by default behind TLS; mutating
requests require CSRF protection. `/healthz` is the generic health endpoint;
role status is available at `/api/status` and the typed internal API lives on
the role's internal Unix socket (`/internal/v1/...`).

## State and migration

Role state defaults to `/var/lib/glue/<role>` (meetings uses
`/var/lib/glue/meetings`). Legacy tools can be migrated into new Glue state
with the offline `glue migrate` commands:

```sh
# Inspect first; --dry-run writes nothing
glue migrate specs -c /etc/glue/specs.toml --source /var/lib/spec-butler --dry-run --json

# Apply after reviewing the report (add --overwrite only for intended replacements)
glue migrate specs -c /etc/glue/specs.toml --source /var/lib/spec-butler --json
```

Migration supports `specs`, `scas`, `stats`, `sa3`, `meetings` (alias
`mirko`) and `hub`. Source directories are read-only; target databases use
SQLite online snapshots and integrity checks. See
[docs/MIGRATION.md](docs/MIGRATION.md) for role mappings, options and
rollback, and [docs/MIGRATION_NEXT_STEPS.md](docs/MIGRATION_NEXT_STEPS.md) for
the parallel-run/cutover checklist and recorded results.

## Documentation

- [SPEC.md](SPEC.md) — architecture, module ownership, storage and interfaces
- [PARITY.md](PARITY.md) — old-tool feature inventory and intentional changes
- [ROADMAP.md](ROADMAP.md) — phased delivery, gates and risks
- [docs/MIGRATION.md](docs/MIGRATION.md) — Phase 8 state migration mappings,
  parallel-run and rollback
- [docs/MIGRATION_NEXT_STEPS.md](docs/MIGRATION_NEXT_STEPS.md) — execution
  checklist, rehearsal evidence and cutover status
- [docs/decisions/](docs/decisions/) — design decisions (charts, document IR,
  SA3 config/MCP)
- [docs/parity/](docs/parity/) — per-role parity matrices and manual gates
- [deploy/parallel-run/](deploy/parallel-run/README.md) — side-by-side
  deployment helper and NixOS fragment
- [IMPLEMENTATION_LOG.md](IMPLEMENTATION_LOG.md) — implementation history and
  verification log

## Current status

Implementation covers Phases 0–7, Hub parity completion, Specs catalog/sync
exposure and offline Phase 8 state migration tooling. Parity was accepted for
the seven non-Mirko legacy tools on 2026-12-29; Mirko parity remains open.
Production cutover/retirement, staging deployment/rollback rehearsal and
remaining manual/network gates are tracked in
[docs/MIGRATION_NEXT_STEPS.md](docs/MIGRATION_NEXT_STEPS.md).
