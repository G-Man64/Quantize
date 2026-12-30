#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
VERSION="$(sed -n 's/^version = "\(.*\)"/\1/p' "$ROOT/Cargo.toml" | head -n1)"
ARCH="$(uname -m)"
OUT_DIR="${OUT_DIR:-$ROOT/dist}"
APPDIR="$ROOT/target/appimage/Quantize.AppDir"
OUT_IMG="$OUT_DIR/Quantize-${VERSION}-${ARCH}.AppImage"
BUNDLE_FFMPEG="${BUNDLE_FFMPEG:-1}"

for arg in "$@"; do
  case "$arg" in
    --slim) BUNDLE_FFMPEG=0 ;;
    --full) BUNDLE_FFMPEG=1 ;;
  esac
done

echo "==> Building release binary (v${VERSION})..."
(cd "$ROOT" && cargo build --release)

echo "==> Preparing AppDir at $APPDIR..."
rm -rf "$APPDIR"
mkdir -p \
  "$APPDIR/usr/bin" \
  "$APPDIR/usr/lib" \
  "$APPDIR/usr/share/applications" \
  "$APPDIR/usr/share/icons/hicolor/scalable/apps" \
  "$APPDIR/usr/share/icons/hicolor/32x32/apps" \
  "$APPDIR/usr/share/icons/hicolor/64x64/apps" \
  "$APPDIR/usr/share/icons/hicolor/256x256/apps" \
  "$APPDIR/usr/share/icons/hicolor/512x512/apps" \
  "$OUT_DIR"

install -Dm755 "$ROOT/target/release/quantize" "$APPDIR/usr/bin/quantize"

# X-AppImage-Integrate=false: Quantize adds its own menu entry, so AppImageLauncher must not ask
# to "Integrate and run". Its dialog also breaks the updater of versions up to 0.4.4.
cat > "$APPDIR/usr/share/applications/quantize.desktop" <<'EOF'
[Desktop Entry]
Type=Application
Name=Quantize
GenericName=Game Clipping & Replay Buffer
Comment=Native Linux game clipper, replay buffer, continuous recorder, and lossless editor
Exec=quantize --ui
Icon=quantize
Terminal=false
Categories=AudioVideo;Video;Recorder;
Keywords=clip;replay;shadowplay;record;screen;nvenc;vaapi;pipewire;quantize;
StartupWMClass=quantize
X-AppImage-Integrate=false
EOF
ln -sf usr/share/applications/quantize.desktop "$APPDIR/quantize.desktop"

if [ -f "$ROOT/assets/icon.svg" ]; then
  install -Dm644 "$ROOT/assets/icon.svg" "$APPDIR/usr/share/icons/hicolor/scalable/apps/quantize.svg"
fi
if [ -f "$ROOT/assets/logo-32.png" ]; then
  install -Dm644 "$ROOT/assets/logo-32.png" "$APPDIR/usr/share/icons/hicolor/32x32/apps/quantize.png"
fi
if [ -f "$ROOT/assets/logo-64.png" ]; then
  install -Dm644 "$ROOT/assets/logo-64.png" "$APPDIR/usr/share/icons/hicolor/64x64/apps/quantize.png"
fi
if [ -f "$ROOT/assets/logo-256.png" ]; then
  install -Dm644 "$ROOT/assets/logo-256.png" "$APPDIR/usr/share/icons/hicolor/256x256/apps/quantize.png"
fi
if [ -f "$ROOT/assets/logo.png" ]; then
  install -Dm644 "$ROOT/assets/logo.png" "$APPDIR/usr/share/icons/hicolor/512x512/apps/quantize.png"
  cp "$ROOT/assets/logo-256.png" "$APPDIR/quantize.png" 2>/dev/null || cp "$ROOT/assets/logo.png" "$APPDIR/quantize.png"
  ln -sf quantize.png "$APPDIR/.DirIcon"
fi

if [ "$BUNDLE_FFMPEG" = "1" ]; then
  echo "==> Bundling FFmpeg & non-system codec shared libraries (excluding GPU/PipeWire/base system libs)..."
  python3 - "$APPDIR/usr/bin/quantize" "$APPDIR/usr/lib" <<'PY'
import os, shutil, subprocess, sys

binary, libdir = sys.argv[1], sys.argv[2]
out = subprocess.check_output(["ldd", binary], text=True)

# Standard AppImage excludelist + host hardware/compositor/audio-server libs
# (must come from the host OS so NVIDIA CUDA/NVENC, Vulkan, VA-API, PipeWire, and KDE portals work natively)
exclude_prefixes = (
    "linux-vdso", "ld-linux", "libc.so", "libm.so", "libpthread", "libdl.so", "librt.so",
    "libgcc_s", "libstdc++", "libresolv", "libnss_", "libnsl", "libutil.so", "libanl.so",
    "libX11", "libXext", "libXau", "libXdmcp", "libxcb", "libwayland", "libxkbcommon",
    "libXfixes", "libXrandr", "libXinerama", "libXScrnSaver", "libXi", "libXcursor", "libXrender", "libXpresent",
    "libGL", "libEGL", "libGLX", "libGLdispatch", "libOpenGL", "libdrm", "libgbm", "libvulkan", "libva",
    "libvdpau", "libOpenCL", "libcuda", "libnvidia",
    "libpipewire", "libspa-", "libasound", "libpulse", "libjack", "libopenal", "libsndio",
    "libsystemd", "libdbus", "libudev", "libcap", "libgcrypt", "libgpg-error",
    "libz.so", "liblzma", "libzstd", "libbz2", "libexpat", "libffi", "libgmp", "libhogweed", "libnettle", "libgnutls",
    "libglib", "libgobject", "libgio", "libgmodule", "libmount", "libblkid", "libpcre", "libseccomp",
    "libfontconfig", "libfreetype", "libharfbuzz", "libfribidi", "libpango", "libcairo", "libpixman", "libpng",
    "libcurl", "libssl", "libcrypto", "libkrb5", "libk5crypto", "libcom_err", "libkeyutils", "libnghttp", "libbrotli",
    "libicu", "libxml2", "liblz4", "libpsl", "libidn2", "libunistring", "libssh", "libtasn1", "libp11-kit", "libgomp",
    "libunwind", "libelf", "libdw", "libaudit", "libpam", "libselinux",
)

copied = 0
for line in out.splitlines():
    if "=>" not in line:
        continue
    name, rest = line.strip().split("=>", 1)
    name = name.strip()
    path = rest.strip().split(" ")[0]
    if not path or not os.path.exists(path):
        continue
    if any(name.startswith(p) for p in exclude_prefixes):
        continue
    dst = os.path.join(libdir, name)
    if not os.path.exists(dst):
        shutil.copy2(os.path.realpath(path), dst)
        copied += 1

print(f"    Bundled {copied} shared libraries into {libdir}")
PY
fi

echo "==> Collecting licences..."
LICENSE_DIR="$APPDIR/usr/share/licenses/quantize"
if [ "$BUNDLE_FFMPEG" = "1" ]; then
  python3 "$ROOT/packaging/collect-licenses.py" "$LICENSE_DIR" "$APPDIR/usr/lib"
else
  python3 "$ROOT/packaging/collect-licenses.py" "$LICENSE_DIR"
fi

cat > "$APPDIR/AppRun" <<'EOF'
#!/bin/sh
set -e
HERE="$(dirname "$(readlink -f "$0")")"
if [ -d "${HERE}/usr/lib" ]; then
  export LD_LIBRARY_PATH="${HERE}/usr/lib${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
fi
export PATH="${HERE}/usr/bin:$PATH"
exec "${HERE}/usr/bin/quantize" "$@"
EOF
chmod +x "$APPDIR/AppRun"

APPIMAGETOOL="${APPIMAGETOOL:-}"
if [ -z "$APPIMAGETOOL" ]; then
  if command -v appimagetool >/dev/null 2>&1; then
    APPIMAGETOOL="$(command -v appimagetool)"
  elif [ -x "/tmp/appimagetool" ]; then
    APPIMAGETOOL="/tmp/appimagetool"
  else
    echo "==> Downloading official static appimagetool..."
    curl -fSL -o /tmp/appimagetool \
      "https://github.com/AppImage/appimagetool/releases/download/continuous/appimagetool-${ARCH}.AppImage"
    chmod +x /tmp/appimagetool
    APPIMAGETOOL="/tmp/appimagetool"
  fi
fi

echo "==> Packaging $OUT_IMG..."
rm -f "${OUT_IMG}.tmp"
ARCH="$ARCH" "$APPIMAGETOOL" --appimage-extract-and-run --no-appstream "$APPDIR" "${OUT_IMG}.tmp"
chmod +x "${OUT_IMG}.tmp"
mv -f "${OUT_IMG}.tmp" "$OUT_IMG"
echo "==> Done: $OUT_IMG ($(du -h "$OUT_IMG" | cut -f1))"
