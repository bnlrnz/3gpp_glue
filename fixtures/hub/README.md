# Hub fixtures

All files under `fixtures/hub/` are synthetic, fictional test/documentation
fixtures. They contain no real credentials, tokens, personal data, mailboxes,
legacy Hub state or production hostnames. Hostnames use the reserved
`example.test` domain and every secret is a runtime reference only.

## Files

| Path | Provenance | Purpose |
| --- | --- | --- |
| `tls/ca.cert.der`, `tls/server.cert.der`, `tls/server.key.der` | Synthetic localhost test CA/leaf generated with OpenSSL 3.5.9 by HUB-02; generation commands are recorded in `tls/README.md`. | Loopback STARTTLS/implicit-TLS SMTP tests in `crates/glue-web/tests/hub_notify.rs`. The CA root is injected through the test-only `with_extra_root_der` seam; the certs protect no real service and are never installed in a production trust store. The CA key and PEM intermediates were deleted after conversion. |
| `example-hub.toml` | Synthetic, hand-written example Hub-role configuration (HUB-10; extended by GAP-HUB-SPECS). | Demonstrates and validates the complete `[hub]` schema: `meeting_windows`, `peers`, `apps`, `watchlist`, disabled `notify` with runtime `password_file`/`password_env` references only, `jobs` (fixed-argv command, daily/manual SCAS jobs, and a manual Specs fetch job with document selection/flag overrides) and allow-listed `actions` (`job`, fixed `command`, `http` with JSON body and headers). |

## How tests use the fixtures

- `crates/glue-core/tests/hub_example_fixture.rs` loads
  `example-hub.toml` with `include_str!` and runs `Config::from_toml_str`,
  asserting Hub role/listeners/auth, section counts, non-empty fields, action
  kinds/types, disabled notifications, and the absence of any literal
  password value field. It never opens the referenced secret files or contact
  any socket/network endpoint.
- `crates/glue-web/tests/hub_notify.rs` loads the DER files under `tls/` for
  fake loopback SMTP servers and clients only.

No legacy `3gpp_hub` state, real SMTP/FTP/HTTP endpoints, real mailboxes or
real production configuration are committed here. Additional Hub evidence is
in `docs/parity/HUB.md`.
