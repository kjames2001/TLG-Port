#!/usr/bin/env bash
# Builds dist/TLG-Port-<version>-x86_64.AppImage on Linux.
#
#   tools/appimage.sh [--no-build]
#
# The AppImage holds tlg and tlg-launcher (the launcher is the entry point;
# `TLG-Port.AppImage tlg [args]` runs the game directly) and the FFmpeg
# libraries the runtime links. The Vulkan loader and GPU drivers, X11,
# PipeWire and glibc come from the host, as for any native game.
#
# Player data lives in $XDG_CONFIG_HOME/tlg and $XDG_DATA_HOME/tlg (game
# folders, saves, logs), outside the image, so updating the AppImage keeps it.
#
# Needs: cargo, curl, file, patchelf is not required (RPATH via AppRun's
# LD_LIBRARY_PATH). appimagetool is downloaded to local/tools on first use.
set -euo pipefail
cd "$(dirname "$0")/.."
ROOT=$PWD
TARGET=x86_64-unknown-linux-gnu
VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
OUT=$ROOT/dist
APPDIR=$OUT/AppDir
TOOLS=$ROOT/local/tools
APPIMAGETOOL=$TOOLS/appimagetool-x86_64.AppImage

if [[ "${1:-}" != "--no-build" ]]; then
  # (TLG_RELEASE_BUILD: an installed layout unless a whole checkout is
  # around the program, as tools/package.ps1 builds the Windows release.)
  TLG_RELEASE_BUILD=1 cargo build --profile dist --target $TARGET -p tlg -p tlg-launcher
fi
BIN=$ROOT/target/$TARGET/dist

rm -rf "$APPDIR"
mkdir -p "$APPDIR/usr/bin" "$APPDIR/usr/lib" "$APPDIR/usr/share/doc/tlg-port"
install -m755 "$BIN/tlg" "$BIN/tlg-launcher" "$APPDIR/usr/bin/"
# The installed-release marker (crates/config/src/paths.rs).
: > "$APPDIR/usr/bin/tlg-release.txt"

# FFmpeg and its codec libraries are bundled. Libraries that must match the
# host are not: glibc, the display and audio servers' client libraries (X11,
# xcb, Wayland, PipeWire, ALSA, PulseAudio), GPU drivers and their loaders
# (Vulkan, GL, DRM, VA-API, VDPAU, OpenCL), and the system services ones
# (D-Bus, systemd/udev, fontconfig/freetype, GLib), as in AppImage's
# excludelist.
host_lib() {
  case "$1" in
    linux-vdso*|ld-linux*|libc.so*|libm.so*|libdl.so*|libpthread.so*|librt.so*|libresolv.so*|libutil.so*|libgcc_s.so*|libstdc++.so*) return 0 ;;
    libX11*|libXau*|libXdmcp*|libXext*|libXfixes*|libXrender*|libXi.so*|libXrandr*|libXcursor*|libxcb*|libxkbcommon*|libwayland-*) return 0 ;;
    libGL*|libEGL*|libGLX*|libOpenGL*|libvulkan*|libdrm*|libgbm*|libva*|libvdpau*|libOpenCL*) return 0 ;;
    libpipewire-*|libspa-*|libasound*|libpulse*|libjack*) return 0 ;;
    libdbus-*|libsystemd*|libudev*|libselinux*|libblkid*|libmount*|libz.so*|libfontconfig*|libfreetype*|libexpat*|libuuid*) return 0 ;;
    libglib-2.0*|libgio-2.0*|libgobject-2.0*|libgmodule-2.0*|libgthread-2.0*|libffi.so*|libpcre2-8*) return 0 ;;
  esac
  return 1
}
for exe in "$APPDIR/usr/bin/tlg" "$APPDIR/usr/bin/tlg-launcher"; do
  ldd "$exe" | awk '/=> \//{print $1" "$3}'
done | sort -u | while read -r name path; do
  if ! host_lib "$name"; then
    cp -L "$path" "$APPDIR/usr/lib/"
  fi
done

cat > "$APPDIR/AppRun" <<'EOF'
#!/bin/sh
# TLG-Port AppImage entry: the launcher, or `tlg` for the game itself.
HERE="$(dirname "$(readlink -f "$0")")"
export LD_LIBRARY_PATH="$HERE/usr/lib${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
if [ "$1" = "tlg" ]; then
  shift
  exec "$HERE/usr/bin/tlg" "$@"
fi
exec "$HERE/usr/bin/tlg-launcher" "$@"
EOF
chmod 755 "$APPDIR/AppRun"

cat > "$APPDIR/tlg-port.desktop" <<EOF
[Desktop Entry]
Type=Application
Name=The Last Guardian (TLG-Port)
Comment=Unofficial PC port of The Last Guardian (bring your own game files)
Exec=tlg-launcher
Icon=tlg-port
Categories=Game;
Terminal=false
X-AppImage-Version=$VERSION
EOF

# Icon: the Windows .ico's largest image, as PNG.
if command -v convert >/dev/null; then
  convert "res/app.ico[0]" -thumbnail 256x256 "$APPDIR/tlg-port.png" 2>/dev/null || true
  if [[ ! -s "$APPDIR/tlg-port.png" ]]; then
    convert "res/app.ico" -delete 1--1 -thumbnail 256x256 "$APPDIR/tlg-port.png"
  fi
else
  echo "warning: ImageMagick 'convert' not found: the AppImage has no icon" >&2
  : > "$APPDIR/tlg-port.png"
fi
ln -sf tlg-port.png "$APPDIR/.DirIcon"

cp LICENSE README.md THIRD_PARTY.md THIRD_PARTY_NOTICES.txt "$APPDIR/usr/share/doc/tlg-port/"
# The PC settings pages' text font: Liberation Sans (Arial's metrics, SIL
# OFL 1.1), from the build host's fonts-liberation, with its licence. The
# runtime looks for it in usr/share/fonts beside usr/bin.
FONT_DIR=${TLG_FONT_SRC:-/usr/share/fonts/truetype/liberation}
if [[ -f "$FONT_DIR/LiberationSans-Regular.ttf" && -f "$FONT_DIR/LiberationSans-Bold.ttf" ]]; then
  mkdir -p "$APPDIR/usr/share/fonts" "$APPDIR/usr/share/doc/fonts-liberation"
  install -m644 "$FONT_DIR/LiberationSans-Regular.ttf" "$FONT_DIR/LiberationSans-Bold.ttf" "$APPDIR/usr/share/fonts/"
  for f in /usr/share/doc/fonts-liberation/copyright "$FONT_DIR/LICENSE"; do
    [[ -f "$f" ]] && install -m644 "$f" "$APPDIR/usr/share/doc/fonts-liberation/"
  done
else
  echo "warning: Liberation Sans not found in $FONT_DIR (fonts-liberation): the AppImage relies on the host's fonts for the PC settings text" >&2
fi

mkdir -p "$TOOLS"
if [[ ! -x "$APPIMAGETOOL" ]]; then
  curl -fsSL -o "$APPIMAGETOOL" https://github.com/AppImage/appimagetool/releases/download/continuous/appimagetool-x86_64.AppImage
  chmod 755 "$APPIMAGETOOL"
fi
# (--appimage-extract-and-run: no FUSE needed on the build host.)
ARCH=x86_64 "$APPIMAGETOOL" --appimage-extract-and-run --no-appstream "$APPDIR" "$OUT/TLG-Port-$VERSION-x86_64.AppImage"
rm -rf "$APPDIR"
echo "built $OUT/TLG-Port-$VERSION-x86_64.AppImage"
