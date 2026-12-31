#!/usr/bin/env bash
# Build cbr so that it also runs on older systems: with glibc 2.28, as in RHEL 8, Debian 10 and
# Ubuntu 20.04. A program needs at least the glibc it was built with. Needs docker:
#   deploy/packages/build-for-old-linux.sh OUTPUT-FOLDER
set -euo pipefail
cd "$(dirname "$0")/../.."
mkdir -p "$1"
out=$(cd "$1" && pwd)
docker run --rm -v "$PWD:/src:ro" -v "$out:/out" almalinux:8 bash -euo pipefail -c '
  dnf install -y -q gcc
  curl -sSf https://sh.rustup.rs | sh -s -- -y -q --profile minimal
  . "$HOME/.cargo/env"
  cd /src
  cargo build --locked --release --target-dir /build
  install -m 755 /build/release/cbr /out/cbr'
needs=$(grep -aoE 'GLIBC_2\.[0-9]+' "$out/cbr" | sort -Vu | tail -1)
echo "needs $needs"
[ "$(printf '%s\n' "$needs" GLIBC_2.28 | sort -V | tail -1)" = GLIBC_2.28 ]
