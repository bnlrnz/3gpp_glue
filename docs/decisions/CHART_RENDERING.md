# Decision: chart and GIF rendering stack (S2-12, Phase 2 spike)

Status: accepted for Phase 4 (spike complete, 2026-12-22).

This note records the mandatory Phase 2 spike for `glue-stats` rendering:
selected crates, bundled font and license, deterministic output techniques,
sidecar layout, measurements, parity strategy, and Phase 4 integration.

## Decision

Static charts and animated GIFs are rendered in pure Rust inside the `glue`
binary, with no Python/Node runtime, no subprocess, no system font discovery,
and no system graphics libraries.

| Concern | Selection | Version / features |
| --- | --- | --- |
| 2D chart drawing | `plotters` | `0.3.7`, `default-features = false`, features `bitmap_backend`, `ab_glyph` |
| Font rasterisation | `ab_glyph` (via plotters) | `0.2.33` + `owned_ttf_parser` `0.25.3` / `ttf-parser` `0.25.1` |
| Font | bundled DejaVu Sans regular + bold | DejaVu 2.37, embedded with `include_bytes!` |
| PNG encoding | `png` | `0.17.16`, RGB8, compression `Default`, filter `Sub` |
| GIF encoding | `gif` | `0.13.3`, `default-features = false`, features `std`, `raii_no_panic` (no `color_quant`) |
| Sidecars | `glue-core::sidecar::Sidecar` | existing shared deterministic format |
| Bitmap buffer | `plotters-bitmap` (via plotters) | `0.3.7`, in-memory RGB buffer via `BitMapBackend::with_buffer_and_format` |

All dependencies are pure Rust for the rendering path. `gif`'s default
`color_quant`/NeuQuant feature is disabled; the renderer uses its own
deterministic global palette quantiser. `plotters` default features (`ttf`
with `font-kit`, `svg_backend`, `chrono`, `bitmap_encoder`/`image`,
`bitmap_gif`) are disabled. There are no pkg-config/system dependencies added,
no OpenSSL changes, and no network or filesystem font access at runtime.

Font provenance is recorded in
`crates/glue-stats/assets/fonts/PROVENANCE.md` with SHA-256 hashes. The files
come from the local Nix store DejaVu 2.37 packages
(`dejavu-fonts-minimal-2.37`, `dejavu-fonts-2.37`); `LICENSE_DEJAVU.txt` is
the Bitstream Vera / Arev / DejaVu license text shipped with DejaVu fonts.

## Alternatives rejected

- **matplotlib / Python runtime.** Violates SPEC §1.1 (no Python in default
  runtime) and §9.5 (pure Rust rendering); also adds subprocess isolation,
  interpreter memory and packaging for chart rendering only.
- **cairo / pango / librsvg / Qt or other native drawing stacks.** System
  libraries and fontconfig make the Nix closure heavy, introduce system font
  discovery and metrics differences across hosts, and are not pure Rust.
- **PDF rasterisers (poppler, PDFium, ghostscript, ImageMagick).** These are
  for extracting from source documents (separate SCAS spike), not for
  generating bar charts from numbers; they add heavy external binaries.
- **plotters' default `ttf` feature / `font-kit` / system fonts.** Font
  lookup depends on the machine, can silently fall back to a different font,
  and fails in minimal headless/Nix environments. The `ab_glyph` feature with
  `register_font` plus `include_bytes!` is fully deterministic and bundled.
- **plotters `bitmap_encoder` / `image` crate / `plotters-bitmap` GIF backend.**
  Pulls in broader image codecs and/or opaque palette choices. Writing our RGB
  buffer with `png` and indexed frames with `gif` keeps the dependency set
  small and makes compression, palette and timing explicit.
- **`resvg`/`tiny-skia`/`raqote`/SVG-then-raster.** Good rasterisers, but they
  do not provide chart layout/axes/ticks; plotters' bitmap backend directly
  covers bar charts while staying small. SVG generation is unnecessary for
  the PNG/GIF outputs.
- **`gif` crate `Frame::from_rgb` (NeuQuant, `color_quant`).** Uses
  per-frame palettes and a lossy quantiser we do not control. The spike uses
  one deterministic global palette across all frames, which also avoids
  per-frame palette churn and gives stable colours for repeated runs.

## Font and determinism

`crates/glue-stats/src/render/font.rs` registers `DejaVuSans.ttf` (normal)
and `DejaVuSans-Bold.ttf` (bold) once under the family name
`Glue DejaVu Sans` (`FONT_FAMILY`). Every plotters text style (caption, axis
labels, rotated x labels, axis descriptions, value labels, total) explicitly
uses this family; plotters' default `sans-serif` lookup is never relied on.
`load_bundled_font()` is idempotent and returns a typed `RenderError::Font`
on impossible embedded-font failure.

Determinism techniques:

- No clock, random number generator, environment, locale, hostname or
  filesystem font lookup is read. The only inputs are `ChartSpec` /
  `AnimationOptions` / `AnimationFrame` values and bundled bytes.
- Category order is caller order (static) or first-seen union order across
  frames (animation). Bars are drawn directly in index order, not through
  plotters' `Histogram` (which uses a `HashMap` iterator).
- Palette defaults are the fixed 20-colour `TAB20` array; `Other` maps to a
  fixed grey `(153,153,153)` matching legacy `0.6`. Caller colours cycle in
  index order.
- PNG: 8-bit RGB, no ancillary time/text chunks, fixed compression/filter
  (`Default`/`Sub`). Identical pixels -> identical PNG bytes.
- GIF: frames rendered to RGB in a first pass into a fixed 32x32x32 (5-bit per
  channel) histogram, then quantised by deterministic median cut with stable
  tie-breaks to at most 256 global colours. A second pass re-renders each frame
  and maps pixels through a precomputed 32768-entry nearest-colour lookup.
  Only one RGB frame and the histogram (about 1 MiB) are retained per pass.
  Global palette bytes, order and lookup are deterministic. Each frame is a
  full-size opaque indexed frame with `DisposalMethod::Keep` and a delay in
  centiseconds; loop is `NETSCAPE2.0` `Repeat::Infinite` when enabled and no
  extension (`Repeat::Finite(0)`) when disabled.
- Delays: effective frame duration is per-frame override or
  `frame_duration_ms`; `hold_first_ms` is added to the first frame and
  `hold_last_ms` to the last (a single frame gets both, matching legacy
  `animation.py`). Milliseconds convert to GIF centiseconds by rounding up
  (`ceil(ms/10)`); values beyond `u16::MAX` centiseconds are rejected.
- Sidecars use the shared `glue-core` `Sidecar`, which preserves metadata
  insertion order, writes LF line endings and performs minimal RFC 4180 CSV
  escaping. No timestamp field is inserted. Output is atomic: the image is
  written with `glue_core::fs::atomic_write_create_parents` and the sidecar
  with `Sidecar::write_to`.
- Input validation is typed through `RenderError`: empty data/frames, empty
  frame, dimensions zero/over limit, non-finite or out-of-range values
  (`|value| > 1e15`), labels containing control characters, duplicate
  animated categories, invalid timing, too many categories/frames, sidecar
  key/value/row errors. No panics on malformed input; all drawing/encoding
  errors are returned.

Bounds (constants in `render`): max dimension 8192 px per side, max canvas
16,000,000 pixels (48 MiB RGB buffer), max 512 categories, max 600 animation
frames, max absolute value `1e15`. The 12x7 in @ 300 dpi static canvas
(3600x2100 = 7.56M pixels) fits inside the limits.

## API foundation (`crates/glue-stats/src/render/`)

- `Dimensions { width_px, height_px }`, `Dimensions::from_figsize(figsize, dpi)`,
  `legacy_default()` (1440x840 = 12x7 in @ 120 dpi), `static_default()`
  (3600x2100 = 12x7 in @ 300 dpi).
- `ChartSpec { title, x_label, y_label, categories: Vec<(String, f64)>, colors }`
  and `render_static_bar_png(&spec, width_px, height_px)` /
  `render_static_bar_png_sized(&spec, dimensions)` -> PNG `Vec<u8>`.
  Supports title, axis descriptions, rotated category labels, value labels
  (integer/decimal formatting), negative values around a zero baseline, zero
  values, total annotation, and per-category colour cycling.
- `AnimationFrame { label, values, duration_ms: Option<u32> }` and
  `AnimationOptions { title, x_label, y_label, dimensions, frame_duration_ms,
  hold_first_ms, hold_last_ms, loop_forever, colors, series_name }`;
  `render_bar_gif(&frames, &options)` -> GIF89a `Vec<u8>`. Y scale is fixed
  across frames (legacy `scale="fixed"` default) and category colours/order
  are fixed from first-seen union order; missing categories render as zero.
- `ChartSidecar` with `static_bar(...)`, `animation_bar(...)`, `new(...)`,
  `push_setting`, `set_columns`, `push_row`, `to_sidecar`, `render_text`,
  `write_image_and_sidecar(image_path, image_bytes) -> sidecar_path`.
  `chart_sidecar_path("foo.png"|"foo.gif") == "foo.txt"`.
- `examples/chart_bench.rs` is the repeatable benchmark
  (`cargo run --release -p glue-stats --example chart_bench`).
- `tests/rendering.rs` covers font rendering/pixel variation, PNG/GIF
  dimensions and determinism, edge values, delays/holds/loop, typed errors,
  exact sidecar bytes/CSV/roundtrip and atomic same-stem writes.

## Sidecar mapping

Header order is fixed by `ChartSidecar::to_sidecar`:

1. `chart_class` (e.g. `spec`, `coop`, `spec_timeline`)
2. `kind` (`static_chart` or `animation_timeline`)
3. `description` (single-line prose; Phase 4 ports the legacy `DESCRIPTIONS`)
4. `image_file` (image file name only, e.g. `contributions_per_spec.png`)
5. `chart_type: bar`
6. `title`
7. caller settings in insertion order (e.g. `variant`, `source`, `dpi`,
   `figsize`, `source_filter`)
8. animation-derived settings: `frame_duration_s`, `hold_first_s`,
   `hold_last_s`, `loop`, `frames_count`, `meetings_count`,
   `meetings_first`, `meetings_last`, `meetings` (`"; "` joined), `series_name`,
   `data_format`
9. `# ---` separator, then CSV body

Body tables:

- Static bar: header columns supplied by the caller (legacy e.g.
  `Meeting,Contributions`); rows follow the spec category order and format
  integer-valued numbers without a decimal suffix.
- Animation: `frame,meeting,series,category,value`, 1-based frame numbers,
  `meeting` = frame label, `series` = `options.series_name` (default `value`),
  one row per union category per frame with absent values zero-filled.
  `data_format` documents this in the header.

The image and sidecar always share one stem in the same directory; only the
final extension is replaced by `.txt`, matching legacy `sidecar_path` for both
PNG and GIF.

## Measurements (S2-12 spike)

Environment: Linux x86_64 build host, Rust 1.99.1, release build, single run of
`cargo run --release -p glue-stats --example chart_bench` (6-frame GIF at
720x420, 8-category static chart). Numbers vary slightly run to run; two runs
gave static 120 dpi 13-19 ms and 300 dpi 65-101 ms, GIF 18-29 ms.

| Artifact | Dimensions | Frames | Bytes | Render time (release) | Deterministic |
| --- | --- | ---: | ---: | ---: | --- |
| Static PNG, 12x7 in @ 120 dpi | 1440x840 | 1 | 29,882 | 12.9-18.7 ms (repeat 11.6-14.4 ms) | yes (same bytes) |
| Static PNG, 12x7 in @ 300 dpi | 3600x2100 | 1 | 93,535 | 65.3-100.5 ms | yes (same bytes) |
| Animated GIF, 6 frames, 6x3.5 in @ 120 dpi | 720x420 | 6 | 41,159 | 17.8-27.5 ms (repeat 17.7-29.1 ms) | yes (same bytes) |

GIF benchmark delays decoded from the file: `[75, 50, 50, 50, 50, 200]`
centiseconds (500 ms frames, 250 ms first hold, 1500 ms last hold), repeat
`Infinite`. RSS from `/proc/self/status` around the benchmark: ~3 MB baseline,
peak (`VmHWM`) ~30-31 MB, ~8-9 MB after static/GIF work. A debug test render
of the 1440x840 fixture took ~124 ms (about 25 KB PNG with 5 categories),
well under the test's loose 15 s guard.

Memory model: one RGB frame is `width * height * 3` (2.9 MiB at 1440x840,
10.4 MiB at 3600x2100, capped at 48 MiB by `MAX_PIXELS`). GIF adds a ~1 MiB
histogram/lookup and one indexed frame (`width * height` bytes, 2.4 MiB max
under the cap per pass). This fits the SPEC §10 heavy-operation target
(≤ 300 MiB) with ample headroom.

Build/Nix impact: the workspace gains only the pure-Rust crates listed in the
decision table (`plotters`, `plotters-backend`, `plotters-bitmap`, `ab_glyph`,
`ab_glyph_rasterizer`, `owned_ttf_parser`, `ttf-parser`, `once_cell`,
`num-traits`, `png` + its existing `flate2`/`fdeflate`/`crc32fast` tree, `gif`
+ `weezl`; `color_quant` is not built). No new native build inputs. Font assets
live under `crates/glue-stats/assets/fonts/` and are included by the flake's
`./crates` fileset and by `include_bytes!`; `Cargo.lock` pins the exact
versions. `nix build --extra-experimental-features 'nix-command flakes'
.#glue --no-link` was verified to succeed with the font assets and new crates
included (no `nix/` changes required).

## Image parity strategy

Per SPEC §1.1 and §9.5, parity is data/semantic, not pixel-identical HTML or
charts:

- **Exact:** numeric tables, sidecar metadata/header order and CSV bytes,
  `chart_class`/`description`/`image_file`/settings, PNG/GIF format magic,
  pixel dimensions from figsize/dpi, frame count, loop flag, and per-frame
  delays (subject to GIF 10 ms resolution).
- **Required properties:** non-empty, non-uniform images containing rendered
  text (dark pixels in title/axis bands), distinct animation frames for
  distinct data, byte-identical output on repeated renders.
- **Visual spot checks:** inspect representative generated PNGs/GIFs (title,
  axes, labels, negative/zero bars, stable colours, `Other` grey) during Phase
  4 and on reference data.
- **Not required:** pixel-perfect equivalence with matplotlib/PIL images.
  Font rendering uses the same DejaVu family but FreeType/matplotlib layout,
  padding, rotation and GIF palette/optimisation differ; goldens must not
  assert matplotlib pixels.

## Phase 4 integration plan

1. **Analytics -> specs/frames.** Keep chart-specific sorting, `top`/min-value
   folding into `Other`, cumulative/single frame building, and settings
   collection in the Stats analytics layer; pass ordered categories and frames
   to `ChartSpec` / `AnimationFrame`. No rendering logic needs SA3/BSI rules.
2. **Legacy chart classes.** Port `STATIC_CHART_KEYS`, `ANIMATION_CHART_KEYS`,
   filenames/`unclean_` prefixes and the `DESCRIPTIONS` table into Rust; build
   `ChartSidecar` with the exact legacy settings keys/order (`variant`,
   `source`, `meetings_count`, `meetings` list, `source_filter`, etc.).
3. **Rendering extensions before parity tests.** `meetings-positive` needs a
   secondary/overlay bar mode (total background + positive foreground + yellow
   overlay style, labels `positive/total`) and `AnimationOptions` per-frame
   scale mode / sort-by-frame if required; extend `BarRender` with an optional
   overlay series rather than duplicating chart code. The current `ChartSpec`
   covers all single-series legacy bar charts (`meetings`, `spec`, `wi`,
   `scas`, `delegate`, `coop`, `single-wi`, `single-agenda`).
4. **Artifacts and runs.** Use `ChartSidecar::write_image_and_sidecar` (or
   `to_sidecar` + `Sidecar::write_to` on the run path) inside the Stats
   artifact writer; keep manifests/run keys in Stats state. Sidecars are
   generated from displayed values, including folded `Other`.
5. **Tests/goldens.** Extend `tests/rendering.rs` style tests with committed
   golden sidecars/CSV from legacy tools (numeric exactness), dimension/format/
   non-empty checks for every chart class, determinism checks, visual spot
   checks, and a reference-data render/memory benchmark. No Python needed in
   steady-state CI.

## Risks and limitations

- **Text metrics/layout are not matplotlib-identical.** DejaVu Sans is the same
  family matplotlib defaults to, but plotters/ab_glyph layout, kerning,
  rotation origin and caption spacing differ. Long category labels can overlap
  or clip more than matplotlib's `bbox_inches="tight"`; Phase 4 should validate
  label-heavy charts visually and may need dynamic margins/wrapping (e.g.
  shortening tick density or increasing bottom area).
- **GIF caption simplification.** Static charts use a single-line title.
  Animations currently append the frame label/progress to the title
  (`Title · Label (n/N)`) rather than the legacy two-line title; this is easy
  to refine in `render_animation_frame` if visual parity expects two lines.
- **GIF palette quantisation.** One global 5-bit median-cut palette (≤256
  colours) keeps bytes deterministic and avoids per-frame palettes, but
  antialiased gradients and many-coloured charts may band slightly, and solid
  palette colours can shift by a channel step when nearby bins dominate.
  Visual checks on the full legacy chart set are a Phase 4 gate; palette size
  or sampling can be tuned later without changing the API.
- **Full-frame GIFs.** Frames are opaque full-canvas with disposal Keep (no
  transparency/delta optimisation). Files are larger than PIL's optimized
  GIFs for long animations; bounded frames/size keep this acceptable, and a
  later deterministic delta optimisation can be added if needed.
- **Timing resolution.** GIF stores centiseconds; millisecond inputs round up
  to 10 ms. The sidecar records original millisecond-derived seconds, so a
  non-multiple-of-10 duration differs by <10 ms from the encoded delay.
  Very long total frame delays (>655.35 s) are rejected as typed errors.
- **Cross-platform determinism.** Bytes are deterministic for a fixed
  toolchain/architecture (verified repeat renders). Floating-point chart
  mapping/antialiasing could theoretically differ across CPU targets or
  crate versions; `Cargo.lock` pins versions and parity tests compare
  dimensions/sidecar data exactly and images by properties/spot checks rather
  than assuming cross-platform byte identity.
- **Scope.** This spike intentionally implements single-series static bars,
  animation bars and sidecars; recipe semantics, all contribution/company/
  country charts, descriptions, manifests/pruning/import and web gallery are
  Phase 4 scope. `meetings-positive` secondary overlays, legends and per-frame
  scale are identified extension points above.
