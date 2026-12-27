#!/bin/sh
# Make the .deb, .rpm and Arch packages. Needs nfpm and the built programs:
#   deploy/packages/build-linux.sh FOLDER-WITH-cbr FOLDER-WITH-cbr-desktop OUTPUT-FOLDER [amd64|arm64]
set -eu
cd "$(dirname "$0")/../.."
export BIN="$1" DESKTOP="$2" ARCH="${4:-amd64}"
out=$3
VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
WORK=$(mktemp -d)
export VERSION WORK
trap 'rm -rf "$WORK"' EXIT
sed 's#/usr/local/bin/cbr#/usr/bin/cbr#; s#/usr/local/share/doc#/usr/share/doc#' deploy/cbr.service >"$WORK/cbr.service"
"$BIN/cbr" completions bash >"$WORK/cbr.bash"
mkdir -p "$out"
for config in cbr desktop; do
  for kind in deb rpm archlinux; do
    nfpm package --config "deploy/packages/$config.yaml" --packager "$kind" --target "$out"
  done
done
