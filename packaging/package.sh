#!/usr/bin/env bash
# Build release binaries and package Sarphat for the current platform.
#
#   packaging/package.sh <target-name> [version]
#
# target-name: macos-arm64 | windows-x64 | windows-arm64 | linux-x64 | linux-arm64
# Output in dist/:
#   macOS:   Sarphat.app (and the DMG, built by the release workflow after signing)
#   Windows: Sarphat-<version>-<target>.zip  (Sarphat.exe, bin/ qwentts binaries)
#   Linux:   Sarphat-<version>-<target>.AppImage  (runs anywhere, no install)
#            Sarphat-<version>-<target>.deb       (Debian/Ubuntu; installs to /opt/sarphat)
#            Sarphat-<version>-<target>.tar.gz    (plain folder, plus .desktop file and icon)
# The command line tool (crates/sarphat-cli) is for developers and is not packaged.
# The AppImage needs appimagetool (downloaded if missing); the .deb needs dpkg-deb.
# Howard GGUF binaries are taken from ./bin (scripts/build_qwentts.sh) when present
# (Windows, Linux; not Apple silicon, where Howard runs on MLX).
# On Apple silicon the app also carries mlx.metallib (MLX's GPU kernels, for Howard on MLX).
set -euo pipefail

name="${1:?target name}"
here="$(cd "$(dirname "$0")" && pwd)"
repo="$(cd "$here/.." && pwd)"
version="${2:-$(sed -nE 's/^version = "([^"]+)"/\1/p' "$repo/Cargo.toml" | head -1)}"
build="${SARPHAT_BUILD:-1}"
bundle_id="${SARPHAT_BUNDLE_ID:-app.myanmars.sarphat}"
dist="$repo/dist"
exe=""
case "$(uname -s)" in MINGW*|MSYS*|CYGWIN*) exe=".exe" ;; esac

cd "$repo"
cargo build --release --locked -p sarphat
rel="$repo/target/release"
rm -rf "$dist" && mkdir -p "$dist"

copy_qwentts() { # $1 = destination folder
  mkdir -p "$1"
  # Apple silicon runs Howard on MLX inside the app; GGUF is for the other platforms.
  if [ "$(uname -s)" = Darwin ] && [ "$(uname -m)" = arm64 ]; then return 0; fi
  for b in qwen-tts sarphat-tts-server; do
    if [ -f "$repo/bin/$b$exe" ]; then cp "$repo/bin/$b$exe" "$1/"; fi
  done
  # ggml shared libraries, if the build produced any
  find "$repo/bin" -maxdepth 1 \( -name '*.dylib' -o -name '*.so*' -o -name '*.dll' \) -exec cp {} "$1/" \; 2>/dev/null || true
}

case "$name" in
  macos-*)
    app="$dist/Sarphat.app"
    mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources/bin"
    cp "$rel/sarphat" "$app/Contents/MacOS/Sarphat"
    cp "$here/icon.icns" "$app/Contents/Resources/icon.icns"
    # Howard on MLX runs inside the app; MLX loads its GPU kernels from here.
    if [ "$(uname -m)" = arm64 ]; then
      # Newest one: cargo keeps an mlx-sys build per feature set.
      metallib="$(find "$rel/build" -path "*mlx-sys*/out/build/lib/mlx.metallib" -print0 2>/dev/null | xargs -0 ls -t 2>/dev/null | head -1 || true)"
      if [ -z "$metallib" ]; then
        echo "mlx.metallib not found under $rel/build (did cargo build the mlx-sys crate?)" >&2
        exit 1
      fi
      cp "$metallib" "$app/Contents/Resources/mlx.metallib"
    fi
    copy_qwentts "$app/Contents/Resources/bin"
    cat > "$app/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleName</key><string>Sarphat</string>
  <key>CFBundleDisplayName</key><string>Sarphat</string>
  <key>CFBundleIdentifier</key><string>$bundle_id</string>
  <key>CFBundleExecutable</key><string>Sarphat</string>
  <key>CFBundleIconFile</key><string>icon.icns</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>$version</string>
  <key>CFBundleVersion</key><string>$build</string>
  <key>LSMinimumSystemVersion</key><string>13.0</string>
  <key>LSApplicationCategoryType</key><string>public.app-category.books</string>
  <key>NSHighResolutionCapable</key><true/>
  <key>NSMicrophoneUsageDescription</key><string>Sarphat records a short clip when you add your own voice.</string>
  <key>CFBundleDocumentTypes</key>
  <array><dict>
    <key>CFBundleTypeName</key><string>EPUB book</string>
    <key>CFBundleTypeRole</key><string>Viewer</string>
    <key>LSItemContentTypes</key><array><string>org.idpf.epub-container</string></array>
    <key>CFBundleTypeExtensions</key><array><string>epub</string></array>
  </dict></array>
</dict>
</plist>
PLIST
    ;;
  windows-*)
    out="$dist/Sarphat"
    mkdir -p "$out"
    cp "$rel/sarphat.exe" "$out/Sarphat.exe"
    copy_qwentts "$out/bin"
    (cd "$dist" && 7z a -tzip "Sarphat-$version-$name.zip" Sarphat > /dev/null)
    ;;
  linux-*)
    case "$name" in
      linux-x64) deb_arch=amd64; ai_arch=x86_64 ;;
      linux-arm64) deb_arch=arm64; ai_arch=aarch64 ;;
      *) echo "unknown Linux target $name" >&2; exit 2 ;;
    esac
    out="$dist/Sarphat"
    mkdir -p "$out"
    cp "$rel/sarphat" "$out/Sarphat"
    cp "$here/sarphat.desktop" "$out/$bundle_id.desktop"
    cp "$here/icon.png" "$out/sarphat.png"
    copy_qwentts "$out/bin"
    (cd "$dist" && tar czf "Sarphat-$version-$name.tar.gz" Sarphat)

    # .deb: the app folder in /opt/sarphat, a menu entry and an icon.
    # (current_exe() follows the /usr/bin link, so bin/ is still found next to the app.)
    pkg="$dist/deb"
    mkdir -p "$pkg/DEBIAN" "$pkg/opt" "$pkg/usr/bin" \
      "$pkg/usr/share/applications" "$pkg/usr/share/icons/hicolor/512x512/apps"
    cp -a "$out" "$pkg/opt/sarphat"
    rm -f "$pkg/opt/sarphat/$bundle_id.desktop" "$pkg/opt/sarphat/sarphat.png"
    ln -s /opt/sarphat/Sarphat "$pkg/usr/bin/sarphat"
    sed 's|^Exec=.*|Exec=/opt/sarphat/Sarphat %F|' "$here/sarphat.desktop" > "$pkg/usr/share/applications/$bundle_id.desktop"
    cp "$here/icon.png" "$pkg/usr/share/icons/hicolor/512x512/apps/sarphat.png"
    # Shared libraries the binaries link to, plus the ones GPUI and audio open at run time.
    shlibs=""
    if command -v dpkg-shlibdeps > /dev/null; then
      tmp="$(mktemp -d)"
      mkdir -p "$tmp/debian" && printf 'Source: sarphat\n' > "$tmp/debian/control"
      bins=$(find "$pkg/opt/sarphat" -type f \( -name Sarphat -o -path '*/bin/*' \) -exec sh -c 'file -b "$1" | grep -q ELF' _ {} \; -print)
      shlibs="$(cd "$tmp" && dpkg-shlibdeps -O --ignore-missing-info -l"$pkg/opt/sarphat/bin" $bins 2>/dev/null | sed -n 's/^shlibs:Depends=//p' || true)"
      rm -rf "$tmp"
    fi
    depends="libvulkan1, libxkbcommon-x11-0, libwayland-client0, libwayland-cursor0, libegl1${shlibs:+, $shlibs}"
    size="$(du -sk "$pkg" | cut -f1)"
    cat > "$pkg/DEBIAN/control" <<CONTROL
Package: sarphat
Version: $version
Architecture: $deb_arch
Maintainer: Sarphat <https://github.com/saturngod/Sarphat>
Installed-Size: $size
Depends: $depends
Section: sound
Priority: optional
Homepage: https://github.com/saturngod/Sarphat
Description: Read Burmese EPUB books aloud
 Sarphat reads Burmese EPUB books aloud and exports MP3 audiobooks.
CONTROL
    dpkg-deb --root-owner-group --build "$pkg" "$dist/Sarphat-$version-$name.deb"
    rm -rf "$pkg"

    # AppImage: one file that runs on most distributions without installing.
    appdir="$dist/Sarphat.AppDir"
    cp -a "$out" "$appdir"
    cat > "$appdir/AppRun" <<'APPRUN'
#!/bin/sh
here="$(dirname "$(readlink -f "$0")")"
exec "$here/Sarphat" "$@"
APPRUN
    chmod +x "$appdir/AppRun"
    ln -s sarphat.png "$appdir/.DirIcon"
    tool="${APPIMAGETOOL:-$(command -v appimagetool || true)}"
    if [ -z "$tool" ]; then
      tool="$dist/.appimagetool"
      curl -fsSL -o "$tool" "https://github.com/AppImage/appimagetool/releases/download/continuous/appimagetool-$(uname -m).AppImage"
      chmod +x "$tool"
    fi
    # No FUSE on CI runners: let appimagetool unpack itself.
    APPIMAGE_EXTRACT_AND_RUN=1 ARCH="$ai_arch" "$tool" --no-appstream "$appdir" "$dist/Sarphat-$version-$name.AppImage"
    rm -rf "$appdir" "$dist/.appimagetool"
    ;;
  *) echo "unknown target $name" >&2; exit 2 ;;
esac
echo "Packaged Sarphat $version for $name in $dist"
ls -la "$dist"
