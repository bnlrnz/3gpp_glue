# Bundled font provenance

The chart renderer embeds DejaVu Sans so rendering never depends on system font
discovery.

- Family: DejaVu Sans (regular and bold)
- Version: 2.37 (upstream DejaVu Fonts 2.37)
- Source: local Nix store packages available on the build host:
  - `dejavu-fonts-minimal-2.37/share/fonts/truetype/DejaVuSans.ttf`
  - `dejavu-fonts-2.37/share/fonts/truetype/DejaVuSans-Bold.ttf`
- Files are unmodified copies, embedded at compile time with `include_bytes!`
  by `crates/glue-stats/src/render/font.rs`.

| File | Bytes | SHA-256 |
| --- | ---: | --- |
| `DejaVuSans.ttf` | 759676 | `58568c88a01b80dfc056daca3eeafd434a0380df1a48dda53f0de0d716109bbd` |
| `DejaVuSans-Bold.ttf` | 708876 | `7c7aef63328a765586cda41bf9d2c227ff1ad82816326dae4d7fe2fd1b7f613a` |
| `LICENSE_DEJAVU.txt` | 4816 | `d75938dec098f06f0ac3c00853065d94f020be1c3c62ef1dc2975ba15b4d9b0e` |

## License

DejaVu fonts are based on Bitstream Vera Fonts (Bitstream Vera license) with
DejaVu changes in the public domain and Arev glyphs under their own notice.
The full license text is in `LICENSE_DEJAVU.txt` (copied from the DejaVu font
license distributed with matplotlib's bundled DejaVu fonts; it is the same
Bitstream Vera / Arev license that ships with DejaVu 2.37). Redistribution is
permitted provided the copyright/trademark notices and permission notice are
included; see the license text for the full terms. The fonts are embedded in
the `glue` binary, and this directory ships alongside the source.

No trademark use or sale of the fonts by themselves is involved.
