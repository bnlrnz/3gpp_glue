# Packaged spec title catalog

`spec_titles.json` is the packaged seed title catalog for Specs. It is
embedded into `glue-3gpp` (`Catalog::packaged_seed`) and is used to fill in
titles for an existing on-disk catalog without overriding titles already
present there.

## Provenance

- Source repository: `3gpp_spec_butler` (legacy reference repository)
- Source path: `data/spec_titles.json`
- Upstream source recorded in the file:
  `https://www.3gpp.org/dynareport?code={series}-series.htm`
- Generated at: `2026-12-11T15:22:28+00:00`
- Entries: 3814 specifications across series 21 through 38
- SHA-256 of the copied file:
  `f1648fcf72de9cc3000d0cf70928656449ac14f0143088caad2b6824a280928c`

The titles are public 3GPP specification/technical-report titles derived from
the official 3GPP per-series index pages. The file contains no private,
login-gated or user-specific data. It is copied verbatim from the legacy
repository; no legacy files are modified by `glue-3gpp`.

Steady-state tests parse the packaged file offline; no network or Python is
required.
