<p align="center">
  <img src="assets/logo.png" alt="Quantize Logo" width="128" />
</p>

<h1 align="center">Quantize</h1>

<p align="center">
  <a href="https://github.com/G-Man64/Quantize/releases/latest"><img src="https://img.shields.io/github/v/release/G-Man64/Quantize?label=latest&color=blue" alt="Latest release" /></a>
  <a href="https://github.com/G-Man64/Quantize/releases"><img src="https://img.shields.io/github/downloads/G-Man64/Quantize/total?label=downloads&color=brightgreen" alt="Total downloads" /></a>
  <img src="https://img.shields.io/badge/platform-Linux%20(Wayland%20%2F%20X11)-informational" alt="Linux Wayland and X11" />
  <img src="https://img.shields.io/badge/built%20with-Rust-orange" alt="Built with Rust" />
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-GPL--3.0--or--later-green" alt="GPL 3.0 or later" /></a>
</p>

A lightweight Linux game clipper and instant replay recorder written in Rust. It records in the background on your GPU, saves recent gameplay with one hotkey, and lets you trim, organise and share clips without slowing down your games.

[Features](#features) | [Install](#install) | [Hotkeys](#hotkeys) | [Command line](#command-line) | [Build from source](#build-from-source) | [Releases](https://github.com/G-Man64/Quantize/releases/latest)

**Version:** v0.5.0. Built for Arch Linux and CachyOS with KDE Plasma 6 (Wayland, with X11 fallback), supporting NVIDIA, AMD and Intel GPUs.

## Features

- **Instant replay:** keeps the last 30 seconds ready (5 s to 10 min, RAM or disk) with up to 4 hotkeys for different lengths.
- **Full recordings:** start and stop with `Ctrl+F8`. Recordings are recovered if your PC crashes or loses power.
- **Game-only mode:** optionally run the replay buffer only while a game is open.
- **GPU encoding:** encodes on NVIDIA, AMD or Intel GPUs (H.264, HEVC or AV1, CPU fallback) and frees UI memory when closed.
- **Multi-track audio:** splits game sound, voice chat and microphone via PipeWire so you can mix or mute tracks later.
- **Library and fast editor:** browse, search, favourite, sort and move clips between game subfolders, and trim fast without re-encoding the whole clip.
- **Copy for Discord and Batch Compress:** shrinks clips to `10`, `20`, `50` or `500 MB` (or a custom size) cleanly and copies straight to your clipboard.
- **Archive tab:** browse and watch finished clips in a separate folder (such as an external drive), with optional auto-archiving after you copy a cut.
- **KDE Plasma 6 integration:** tray controls, automatic game detection, optional Discord status, Trash undo and storage-limit cleanup.

## Install

### AppImage (recommended)

Download `Quantize-0.5.0-x86_64.AppImage` from the [latest release](https://github.com/G-Man64/Quantize/releases/latest), make it executable and run it:

```sh
chmod +x Quantize-0.5.0-x86_64.AppImage
./Quantize-0.5.0-x86_64.AppImage         # Start background recorder and tray icon
./Quantize-0.5.0-x86_64.AppImage --ui    # Open the window
```

First launch adds Quantize to your application menu (skipped in portable mode). You can turn on autostart from **Settings** or the tray menu.

### Arch Linux / CachyOS (PKGBUILD)

Clone the repository and install Quantize as a native package:

```sh
cd packaging
makepkg -si
```

### Mouse side-button hotkeys on Wayland

Wayland does not pass middle or side mouse buttons (`Mouse 3`, `4`, `5`) through the global shortcuts portal. To bind them as clip hotkeys, add yourself to the `input` group and log out and back in:

```sh
sudo usermod -aG input "$USER"
```

### Where clips and settings are stored

- **Clips:** `~/Videos/Quantize` by default (you can set separate raw, cut, compressed and archive folders in **Settings**).
- **Settings:** `~/.config/quantize/quantize.ini`. Put a `quantize.ini` next to the binary, or set `QUANTIZE_PORTABLE=1`, for portable mode.

## Hotkeys

| Shortcut | Action |
|---|---|
| `F8` | Save instant replay clip |
| `Ctrl+F8` | Start or stop full recording |
| `Ctrl+1` – `Ctrl+6` | Switch tabs (Library, Editor, Compress, Archive, Stats, Settings) |
| `Ctrl+F` | Search clips |
| `Ctrl+M` | Change clip subfolder |
| `Ctrl+Z` | Undo delete or editor change |
| `Ctrl+B` | Collapse or expand sidebar |

## Command line

| Command | What it does |
|---|---|
| `quantize` | Starts the background recorder and tray icon (`--paused` starts paused). |
| `quantize --ui` | Opens the main window. Closing it frees UI memory while recording continues. |
| `quantize --save` | Saves an instant replay clip on the running recorder. |
| `quantize --tidy` | Moves the oldest clips to Trash if your clips folder is over its storage limit. |

## Build from source

Install the prerequisites on Arch or CachyOS:

```sh
sudo pacman -S --needed rust cargo pkgconf shaderc ffmpeg mpv pipewire libva libdrm vulkan-icd-loader systemd-libs libx11 libxext curl wl-clipboard kdialog
```

Build and run tests:

```sh
cargo build --release
cargo test --release
```

Build an AppImage:

```sh
./packaging/build-appimage.sh          # Full AppImage (bundles FFmpeg and codecs)
./packaging/build-appimage.sh --slim   # Slim AppImage (uses your system FFmpeg)
```

## Credits

- The idea for the name "Quantize" came from [@ProjectBuddle](https://github.com/ProjectBuddle).

## License

Quantize is free software under the [GNU General Public License, version 3 or later](LICENSE). You can use, change and share it, but if you distribute a changed version, you must share its source under the same licence. Versions up to 0.4.5 were released under MIT.

It started as a Linux port of [OpenClip](https://github.com/m0r1s/openclip) by m0r1s, which is under MIT. See [licenses](licenses/README.md) for its notice and those of the icons and font.
