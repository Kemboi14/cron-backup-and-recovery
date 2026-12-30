#!/usr/bin/env bash
# Make the installer for Macs with Apple and with Intel processors. On a Mac, from anywhere:
#   deploy/macos/build-pkg.sh OUTPUT-FOLDER
set -euo pipefail
cd "$(dirname "$0")/../.."
out=$1
export MACOSX_DEPLOYMENT_TARGET=11.0
version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
targets=(aarch64-apple-darwin x86_64-apple-darwin)
rustup target add "${targets[@]}"
for t in "${targets[@]}"; do
  cargo build --locked --release --target "$t"
  (cd desktop && cargo build --locked --release --target "$t")
done
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
root=$work/root app="$work/root/Applications/Backup and Recovery.app"
mkdir -p "$root/Library/cbr" "$root/Library/LaunchDaemons" "$app/Contents/MacOS" "$app/Contents/Resources" "$out"
lipo -create -output "$root/Library/cbr/cbr" target/{aarch64,x86_64}-apple-darwin/release/cbr
lipo -create -output "$app/Contents/MacOS/cbr-desktop" desktop/target/{aarch64,x86_64}-apple-darwin/release/cbr-desktop
cp README.md LICENSE docs/EMERGENCY.md examples/cbr.toml "$root/Library/cbr/"
install -m 755 deploy/macos/uninstall.sh "$root/Library/cbr/uninstall.sh"
install -m 644 deploy/macos/io.github.kemboi14.cbr.plist "$root/Library/LaunchDaemons/"
sed "s/VERSION/$version/" deploy/macos/Info.plist >"$app/Contents/Info.plist"
mkdir "$work/cbr.iconset"
for size in 16 32 128 256 512; do
  sips -z $size $size desktop/icons/cbr.png --out "$work/cbr.iconset/icon_${size}x$size.png" >/dev/null
  sips -z $((size * 2)) $((size * 2)) desktop/icons/cbr.png --out "$work/cbr.iconset/icon_${size}x$size@2x.png" >/dev/null
done
iconutil -c icns -o "$app/Contents/Resources/cbr.icns" "$work/cbr.iconset"
plutil -lint "$app/Contents/Info.plist" "$root/Library/LaunchDaemons/"*.plist
# Not a signature of a person: Macs with Apple processors start no program without any.
codesign --force --sign - "$root/Library/cbr/cbr"
codesign --force --sign - "$app"
# Otherwise an update goes to wherever a copy of the app was moved.
pkgbuild --analyze --root "$root" "$work/parts.plist"
plutil -replace 0.BundleIsRelocatable -bool NO "$work/parts.plist"
chmod 755 deploy/macos/scripts/*
pkgbuild --root "$root" --component-plist "$work/parts.plist" --scripts deploy/macos/scripts --identifier io.github.kemboi14.cbr \
  --version "$version" --ownership recommended --min-os-version 11.0 "$out/cbr-v$version-macos.pkg"
