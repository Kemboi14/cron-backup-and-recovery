#!/usr/bin/env bash
# Build cbr so that it also runs on older servers: with glibc 2.17, as in RHEL 7, which is also older
# than that of SUSE Linux Enterprise 12. A program needs at least the glibc it was built with. Needs docker:
#   deploy/packages/build-for-old-linux.sh OUTPUT-FOLDER
set -euo pipefail
cd "$(dirname "$0")/../.."
mkdir -p "$1"
out=$(cd "$1" && pwd)
# Made for this purpose by the Python project: CentOS 7 with a newer compiler.
docker run --rm -v "$PWD:/src:ro" -v "$out:/out" "quay.io/pypa/manylinux2014_$(uname -m)" bash -euo pipefail -c '
  curl -sSf https://sh.rustup.rs | sh -s -- -y -q --profile minimal
  . "$HOME/.cargo/env"
  cd /src
  cargo build --locked --release --target-dir /build
  install -m 755 /build/release/cbr /out/cbr'
needs=$(grep -aoE 'GLIBC_2\.[0-9]+' "$out/cbr" | sort -Vu | tail -1)
echo "needs $needs"
[ "$(printf '%s\n' "$needs" GLIBC_2.17 | sort -V | tail -1)" = GLIBC_2.17 ]
