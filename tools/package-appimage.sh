#!/bin/sh
# Build dist/Desktop-Migu-<arch>.AppImage. Needs appimagetool in PATH, or its
# path in APPIMAGETOOL. APPIMAGE_RUNTIME may name a downloaded type2 runtime.
set -eu
cd "$(dirname "$0")/.."
tool=${APPIMAGETOOL:-appimagetool}
if ! command -v "$tool" >/dev/null 2>&1; then
  echo "appimagetool not found. Get it from https://github.com/AppImage/appimagetool" >&2
  exit 1
fi
. ./tools/release-env.sh
MIGU_VERSION=$(migu_version)
export MIGU_VERSION
cargo rustc --locked --release --bin migu -- -C strip=symbols

target_dir=${CARGO_TARGET_DIR:-target}
arch=$(uname -m)
if [ -n "${CARGO_BUILD_TARGET:-}" ]; then
  target_dir="$target_dir/$CARGO_BUILD_TARGET"
  arch=${CARGO_BUILD_TARGET%%-*}
fi
mkdir -p dist
work=$(mktemp -d dist/.appimage.XXXXXX)
trap 'rm -rf "$work"' EXIT
app="$work/AppDir"
share="$app/usr/share"
install -Dm 755 "$target_dir/release/migu" "$app/usr/bin/migu"
install -Dm 644 packaging/linux/net.mercen.migu.desktop "$share/applications/net.mercen.migu.desktop"
for size in 256 512; do
  install -Dm 644 "assets/icons/icon-$size.png" \
    "$share/icons/hicolor/${size}x$size/apps/net.mercen.migu.png"
done
install -Dm 644 -t "$share/licenses/migu" LICENSE CREDITS.md assets/fonts/MiguRound-LICENSE.txt
# The runtime reuses its extraction directory without FUSE. Regular files
# avoid symlink creation errors on a second launch. SquashFS deduplicates them.
cat > "$app/AppRun" <<'EOF'
#!/bin/sh
exec "${APPDIR:-${0%/*}}/usr/bin/migu" "$@"
EOF
chmod 755 "$app/AppRun"
cp "$share/applications/net.mercen.migu.desktop" "$app/net.mercen.migu.desktop"
cp "$share/icons/hicolor/256x256/apps/net.mercen.migu.png" "$app/net.mercen.migu.png"
cp "$app/net.mercen.migu.png" "$app/.DirIcon"

out="dist/Desktop-Migu-$arch.AppImage"
ARCH=$arch VERSION=$MIGU_VERSION "$tool" --no-appstream \
  ${APPIMAGE_RUNTIME:+--runtime-file "$APPIMAGE_RUNTIME"} "$app" "$work/migu.AppImage"
mv -f "$work/migu.AppImage" "$out"
echo "$out"
