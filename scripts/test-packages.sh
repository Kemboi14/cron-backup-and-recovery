#!/usr/bin/env bash
# In a fresh container, as root: install the packages of a release from /files, sign in, open the
# app, back up and restore a file, and uninstall. Used by .github/workflows/installs.yml.
#   test-packages.sh VERSION
set -euo pipefail
version=$1
arch=$(uname -m)
here=$(cd "$(dirname "$0")" && pwd)
. /etc/os-release
# Not before: that file has a NAME too.
export NAME=ci-admin PASSWORD='only for this test 1'
echo "== $PRETTY_NAME $arch"
cd /files
case $ID in
  debian | ubuntu)
    export DEBIAN_FRONTEND=noninteractive
    deb=$(dpkg --print-architecture)
    apt-get update -q
    apt-get install -y -q curl xvfb xauth "./cbr_${version}_$deb.deb" "./cbr-desktop_${version}_$deb.deb"
    remove=(apt-get remove -y cbr cbr-desktop)
    ;;
  fedora)
    dnf install -y -q xorg-x11-server-Xvfb xorg-x11-xauth "./cbr-$version-1.$arch.rpm" "./cbr-desktop-$version-1.$arch.rpm"
    remove=(dnf remove -y cbr cbr-desktop)
    ;;
  arch)
    pacman -Syu --noconfirm --needed curl xorg-server-xvfb xorg-xauth
    pacman -U --noconfirm "./cbr-$version-1-$arch.pkg.tar.zst" "./cbr-desktop-$version-1-$arch.pkg.tar.zst"
    remove=(pacman -R --noconfirm cbr cbr-desktop)
    ;;
  *) echo "unknown system $ID"; exit 1 ;;
esac
[ "$(cbr --version)" = "cbr $version" ]

echo "== sign in and open the app"
echo "$PASSWORD" | cbr user add "$NAME" --role admin
# A container has no systemd that would start the service.
CBR_STATE_DIR=/var/lib/cbr cbr -c /etc/cbr/cbr.toml daemon &
daemon=$!
"$here/test-installed.sh" xvfb-run -a cbr-desktop
kill $daemon

echo "== back up and restore"
work=$(mktemp -d)
mkdir "$work/data"
head -c 3000000 /dev/urandom >"$work/data/file"
cat >"$work/cbr.toml" <<TOML
[general]
state_dir = "$work/state"
[repositories.r]
backend = "fs"
[repositories.r.options]
root = "$work/repo"
[jobs.j]
repository = "r"
sources = ["$work/data"]
TOML
cbr -c "$work/cbr.toml" init -r r --no-encryption
cbr -c "$work/cbr.toml" run j
cbr -c "$work/cbr.toml" restore -r r latest -t "$work/out"
sum() { sha256sum <"$1"; }
[ "$(sum "$work/data/file")" = "$(sum "$(find "$work/out" -type f -name file)")" ]

echo "== uninstall"
"${remove[@]}"
[ ! -e /usr/bin/cbr ] && [ ! -e /usr/bin/cbr-desktop ]
[ -e /etc/cbr/cbr.toml ]
echo "== all fine on $PRETTY_NAME $arch"
