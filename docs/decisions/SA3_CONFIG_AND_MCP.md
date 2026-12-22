# Decision: SA3 archive configuration, web UI and MCP transport (S5-16, Phase 5)

Status: accepted for Phase 5 (2026-12-22).

This note records how SA3 archive/client settings are configured and validated,
how the legacy public routes relate to the typed API and unified web UI, and
how `glue mcp` is exposed. It retires the old Tkinter GUI and dummy MCP
`search`/`fetch` behavior as intentional changes (SPEC §9.6, §12).

## Explicit SA3 archive configuration

`glue-core::config::Sa3Config` (`[sa3]`) holds optional overrides; omitted
fields resolve to the legacy SA3 defaults in `glue-sa3::config::Sa3Settings`.
The NixOS module exposes matching options and writes every field explicitly to
`/etc/glue/sa3.toml`, so deployments do not rely on implicit defaults.

| TOML `[sa3]` field | Nix option (`services.glue.sa3.*`) | Default | Validation (Rust + Nix module assertions) |
| --- | --- | --- | --- |
| `workbooks_dir` | `workbooksDir` | `<stateDir>/sa3/workbooks` (`/var/lib/glue/sa3/workbooks`) | Absolute path without `..` |
| `downloads_dir` | `downloadsDir` | `<stateDir>/sa3/downloads` (`/var/lib/glue/sa3/downloads`) | Absolute path without `..` |
| `ftp_server` | `ftpServer` | `ftp.3gpp.org` | Non-empty host name; no whitespace, control characters, `/` or `\` |
| `ftp_port` | `ftpPort` | `21` | Integer `1..65535` |
| `base_path` | `basePath` | `/tsg_sa/WG3_Security` | Starts with `/`; non-empty; no whitespace, control characters or `..` segments |
| `sync_path` | `syncPath` | `/Meetings_3GPP_SYNC/SA3` | Same as `base_path` |
| `my_company` | `myCompany` | `BSI` | Trimmed value non-empty (spaces inside a company name are allowed) |
| `timeout_secs` | `timeoutSecs` | `30` | Integer greater than zero |

The SA3 archive paths remain explicit SA3 configuration, not a generic Mirko
policy. `workbooksDir` and `downloadsDir` stay owned by the `glue-sa3` OS
user/group, are created with mode `0750` by systemd tmpfiles and are included
in the service's `ReadWritePaths` hardening. The public listener default
remains `unix:/run/glue/sa3/public.sock` with operator auth (token file or
environment reference outside the Nix store), and the internal listener stays
`/run/glue/sa3/internal.sock`; no public TCP listener is added.

## Routes and web UI

- Legacy public SA3 routes stay available for known consumers: `/health`
  (`{"status":"healthy","service":"SA3 Document Manager API","version":...}`),
  `/api/status` (exact legacy six-key manifest `name`, `version`, `health`,
  `data`, `capabilities`, `links`; filesystem-only, no network, no `role` key),
  `/meetings`, `/filter_options`, `/table` (invalid JSON returns HTTP 400 with
  the legacy `{"success":false,"error":"No JSON body provided"}` envelope),
  `/webui` and `/`.
- `/webui` and `/` render the unified Askama web UI using the shared shell
  (`base.html`, skip link, role navigation, static CSS/JS, no inline styles or
  scripts). Read pages stay open for legacy/MCP compatibility; mutating POST
  actions (meeting selection, filter application) require an operator session
  and CSRF token.
- `/healthz` remains the generic role health route. Generic role status is
  served at `/internal/v1/status` on the internal socket. Typed `/api/v1/...`
  routes and the SA3 internal/typed surface (runtime wiring in S5-10, typed
  API/web UI work in S5-11) are the successor surface; legacy public shapes
  above are preserved rather than silently replaced.
- The Tkinter desktop GUI is retired and replaced by the unified web UI (same
  meeting selection, filters, tables, downloads and status workflows). This is
  an intentional parity change; no Tkinter runtime or dependency is shipped.

## `glue mcp`

- `glue mcp -c <sa3.toml>` defaults to newline-delimited JSON-RPC over stdio.
  Stdout carries only compact JSON-RPC responses; diagnostics go to stderr.
  The config must be for role `sa3`.
- The optional HTTP transport is explicit and loopback-only:
  `glue mcp -c <sa3.toml> --http 127.0.0.1:5555` (also `[::1]:<port>`).
  Non-loopback addresses (`0.0.0.0`, `[::]`, LAN addresses) and hostnames such
  as `localhost` are rejected as usage errors. No TCP listener is bound unless
  `--http` is supplied. HTTP mode serves `POST /mcp` (with `POST /` as an
  alias) and `GET /health`, and shuts down cleanly on SIGTERM.
- Tool implementations are real typed SA3 operations through
  `Sa3ToolBackend` (S5-15): `meetings`, `table`, `search` and `fetch`. The old
  dummy `search`/`fetch` tools and the old public `0.0.0.0:5555` HTTP binding
  are retired.

## Offline verification and manual gate

- Automated SA3 tests use synthetic workbooks/fixtures and fake or closed
  loopback transports (for example `127.0.0.1:1` with a short timeout) and
  never contact external hosts. Process tests cover legacy routes and the
  shared web UI; `glue-cli` tests cover stdio/loopback HTTP MCP and real tools.
- Nix module evaluation checks generated SA3 TOML settings, state/tmpfiles/
  hardening paths, listener/auth behavior and invalid-setting assertions
  offline.
- **M-network remains a manual gate before cutover:** live `ftp.3gpp.org`
  meeting listing, index workbook download/mtime checks, document downloads
  and the real archive paths (`TSGS3_`, `/tsg_sa/WG3_Security`, sync path)
  must be exercised against the real network/service environment; CI stays
  offline.
