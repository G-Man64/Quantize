# Third-party notices

Quantize is licensed under `GPL-3.0-or-later` (see [LICENSE](../LICENSE)). It includes work by others, which stays under its own licence:

| Work | Used for | Licence |
|---|---|---|
| [OpenClip](https://github.com/m0r1s/openclip) by m0r1s | Quantize started as a Linux port of it, and much of `src/` and `assets/` comes from it | [MIT](OpenClip-MIT.txt) |
| [Tabler Icons](https://tabler.io/icons) | Interface icons (`src/icons.rs`) | [MIT](Tabler-Icons-MIT.txt) |
| [Lucide](https://lucide.dev) | Clapperboard in the app icon (`assets/icon.svg`) | [ISC](Lucide-ISC.txt) |
| [Funnel Display](https://github.com/Dicotype/Funnel) | Interface font (`assets/funnel-*.ttf`) | [OFL 1.1](Funnel-Display-OFL-1.1.txt) |

Packages also contain `RUST-CRATES.txt`, with the notices of the Rust crates built into the program. The AppImage adds `BUNDLED-LIBRARIES.md`, which lists FFmpeg, x264, x265 and every other bundled library with its version, licence and source, and their licence texts in `libraries/`. `packaging/collect-licenses.py` makes these files.
