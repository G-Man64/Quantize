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

A fast, lightweight game clipper and instant replay recorder for Linux, written in Rust. It runs quietly in the background using your GPU, saves recent gameplay with one hotkey, and lets you trim and share clips without slowing down your games.

[Features](#features) | [Install](#install) | [How it works](#how-it-works) | [Command line](#command-line) | [Build from source](#build-from-source) | [Releases](https://github.com/G-Man64/Quantize/releases/latest)

**Status:** v0.4.9. Built for Arch Linux and CachyOS with KDE Plasma 6 (Wayland, with X11 fallback). Supports NVIDIA, AMD, and Intel GPUs.

## Features

- **Instant replay:** keeps the last 30 seconds of gameplay ready (configurable from 5 seconds to 10 minutes), stored in RAM or on disk. Press `F8` to save an MP4 clip, or set up to 4 hotkeys with different clip lengths.
- **Replay only while gaming (optional):** turn on **Settings → Games → Only while a game is open** and the replay starts when a game opens and stops 30 seconds after it closes. Nothing is captured in between, and `Ctrl+F8` still records at any time.
- **Full recordings:** press `Ctrl+F8` to start and stop a continuous recording for a whole match or tutorial. It shares the same encoder as the replay buffer so there is no extra GPU hit, and if your PC crashes or loses power, Quantize recovers the recording next time it starts (losing at most the last second).
- **Light on GPU and RAM:** captures and encodes straight on your GPU with selectable **H.264**, **HEVC (H.265)**, and **AV1** codecs plus **Performance / Balanced / Quality** GPU speed presets (NVIDIA NVENC, AMD and Intel VA-API, with CPU fallback) and drops to near-zero usage when the screen is still. The recorder and the window run in separate processes, so closing the window frees all UI memory while clipping stays active in the system tray.
- **Multi-track audio:** records game sound, voice chat, and your microphone through PipeWire. Every clip includes a full mixed track for normal playback, plus separate tracks — automatic **Game**, **Voice**, and **Microphone** splitting (when Sound device is set to **Same as system**), or up to 6 custom audio tracks — so you can adjust or mute voices later.
- **Built-in library and fast editor:** browse, search (`Ctrl+F`), favourite, and sort clips by game, with a live track volume mixer in the viewer and editor. Trimming copies unchanged video straight through instead of re-encoding the whole file, so edits save almost instantly with no quality loss.
- **Copy for Discord:** shrinks any clip or trim to fit Discord's `10`, `20`, `50`, or `500 MB` upload limit (or any custom size) and copies the file straight to your clipboard, ready to paste. It puts quality before speed: it measures how many bits your clip needs to look clean, then lowers the resolution first and the frame rate last, instead of filling a large picture with blocks.
- **Clean, flexible interface:** left sidebar that collapses to icons (`Ctrl+B` or automatically on narrow windows), with an option to switch to top-bar tabs (**Settings → General → Navigation**). Includes a dedicated **Stats** tab (`Ctrl+4`), crisp scaling for ultrawide and 4K displays (`Auto`, `100%–200%`, or any custom value, plus `Ctrl+` / `Ctrl-` / `Ctrl+0`), and sectioned settings where every preset has a field next to it for your own value.
- **KDE Plasma 6 integration:** native system tray icon with status badges, persistent screen-capture permission so KDE only asks once, automatic or per-monitor screen picking, automatic game detection (Steam, Proton/Wine, Lutris, Heroic, Gamescope, and custom apps), optional Discord Rich Presence, subtle corner popups with a sound cue, Trash deletion with `Ctrl+Z` undo, and optional auto-cleanup when clips pass a storage limit.

## Install

Each [GitHub release](https://github.com/G-Man64/Quantize/releases/latest) includes a ready-to-run `x86_64` AppImage.

### AppImage (recommended)

Download `Quantize-0.4.9-x86_64.AppImage` from the [latest release](https://github.com/G-Man64/Quantize/releases/latest), make it executable, and run it:

```sh
chmod +x Quantize-0.4.9-x86_64.AppImage
./Quantize-0.4.9-x86_64.AppImage         # Start background recorder and tray icon
./Quantize-0.4.9-x86_64.AppImage --ui    # Open Library, Editor, Stats, and Settings
```

- First launch automatically registers the application launcher entry (`~/.local/share/applications/quantize.desktop`) and icons (`~/.local/share/icons/hicolor/`) so Quantize appears in KDE Plasma / desktop app menus and taskbars with its icon (skipped in portable mode).
- Clips save to `~/Videos/Quantize` by default.
- Settings are stored in `~/.config/quantize/quantize.ini` (or next to the binary if you put a `quantize.ini` beside it or set `QUANTIZE_PORTABLE=1`).
- You can turn on autostart with your desktop session from **Settings** or the tray menu.

### Arch Linux / CachyOS (PKGBUILD)

Clone the repository and install Quantize as a native package:

```sh
cd packaging
makepkg -si
```

### Optional: mouse side-button hotkeys on Wayland

Wayland compositors do not pass middle or side mouse buttons (`Mouse 3`, `4`, `5`) through the global shortcuts portal. To bind mouse buttons as global clip hotkeys, add your user to the `input` group and log out and back in:

```sh
sudo usermod -aG input "$USER"
```

## How it works

For readers who want to know what is under the hood:

| Area | Implementation |
|---|---|
| **Screen capture** | XDG `ScreenCast` portal (persistent `restore_token`, embedded GPU cursor) + PipeWire DMA-BUF, with `MemFd` and X11 `XShm` fallback. |
| **NVIDIA GPU** | Zero-copy PipeWire DMA-BUF → Vulkan Compute (`convert.comp`, BT.709 `NV12` + downscale, supports >4096 px) → CUDA external memory (`OPAQUE_FD`) → `h264_nvenc`, `hevc_nvenc`, or `av1_nvenc` (Performance `p1`, Balanced `p4`, Quality `p6`). |
| **AMD / Intel GPU** | Zero-copy PipeWire DMA-BUF → VA-API (`DRM_PRIME` → `scale_vaapi` → `h264_vaapi`, `hevc_vaapi`, or `av1_vaapi`). |
| **CPU fallback** | `libx264`, `libx265`, or `libsvtav1` when no hardware encoder is available. |
| **Idle efficiency** | Event-driven compositor frames plus H.264 P-skip repeat frames keep constant frame rate with near-zero idle GPU/CPU usage. |
| **Audio** | PipeWire 48 kHz stereo → 320 kbps AAC, timestamp-anchored to video with silent-frame skipping so audio never drifts. |
| **Smart-Cut editor** | Byte-for-byte H.264 stream copy, re-encoding only the partial leading GOP, plus multi-track AAC remix and faststart MP4 output. |
| **Copy for Discord** | Samples the clip at constant quality to find the largest clean picture for the size limit (resolution shrinks first, 60 fps is kept down to 360p), then two-pass `libx264` (`slower`) with Lanczos scaling. The sound stays as recorded when it fits, else 48–256 kbps AAC. Runs at low CPU priority. Uses `h264_nvenc` (`p7`, two-pass) if FFmpeg has no `libx264`. |
| **Game detection** | Looks through `/proc` every 2 seconds: games you added, Steam app ids with their local manifest, Lutris, Minecraft, Discord's list of detectable games, then Heroic and non-Steam shortcuts by program name. |
| **Desktop & IPC** | KDE `StatusNotifierItem` + `DBusMenu` tray, `GlobalShortcuts` portal, OS-native `org.freedesktop.Notifications` alerts, and a Unix socket at `$XDG_RUNTIME_DIR/quantize.sock`. |

## Command line

Quantize ships as a single binary that launches small helper processes only when needed:

| Command | What it does |
|---|---|
| `quantize` | Starts the background recorder, tray icon, hotkeys, watchdog, and Discord status (`--paused` starts paused). |
| `quantize --ui` | Opens the Library, Viewer, Editor, Stats, and Settings window. Closing it frees all UI RAM. |
| `quantize --save` | Saves an instant replay clip on the running recorder. |
| `quantize --tidy` | Moves the oldest clips to Trash if your clips folder is over its storage limit. |
| `quantize --toast <kind> [clip]` | Shows a click-through corner notification popup and plays its sound cue. |
| `quantize --cover <game> <out>` | Fetches game cover art from Discord. |
| `quantize --test <sec> [flags]` | Runs a headless benchmark and prints startup and capture stats. |
| `quantize --shots <out> <clips>` | Renders headless PNG screenshots of every UI view and settings section (`QUANTIZE_SHOTS=3440x1440@1.5` sets another window size and scale). |

## Build from source

### Prerequisites (Arch / CachyOS)

```sh
sudo pacman -S --needed rust cargo pkgconf shaderc ffmpeg mpv pipewire libva libdrm vulkan-icd-loader systemd-libs libx11 libxext curl wl-clipboard kdialog
```

### Build and test

```sh
cargo build --release
cargo test --release
```

### Build an AppImage

```sh
./packaging/build-appimage.sh          # Self-contained AppImage (bundles FFmpeg and codecs, uses host GPU and PipeWire)
./packaging/build-appimage.sh --slim   # Slim ~3 MB AppImage (uses your system FFmpeg)
```

### Verification commands

```sh
# Headless 10-second synthetic capture, continuous recording, and disk replay buffer benchmark (supports --codec h264|hevc|av1 --speed perf|balanced|quality)
QUANTIZE_TEST_SYNTHETIC=1 ./dist/Quantize-0.4.9-x86_64.AppImage --test 10 --codec av1 --speed perf --film --disk --height 1080 --fps 60 --folder /tmp/quantize-bench

# Headless UI screenshot render (library, viewer, editor, stats, settings sections, and toast PNGs)
./dist/Quantize-0.4.9-x86_64.AppImage --shots /tmp/quantize-shots /tmp/quantize-bench
```

## License

Quantize is free software under the [GNU General Public License, version 3 or later](LICENSE). You can use, change and share it, but if you distribute a changed version, you must share its source under the same licence. Versions up to 0.4.5 were released under MIT.

It started as a Linux port of [OpenClip](https://github.com/m0r1s/openclip) by m0r1s, which is under MIT. See [licenses](licenses/README.md) for its notice and those of the icons and font.
