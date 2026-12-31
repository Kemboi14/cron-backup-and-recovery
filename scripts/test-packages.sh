#!/usr/bin/env bash
# In a fresh container, as root: install the packages of a release from /files, sign in, open the
# app where the system has what it needs, back up and restore a file, and uninstall. Used by .github/workflows/release.yml and installs.yml.
#   test-packages.sh VERSION
set -euo pipefail
version=$1
arch=$(uname -m)
here=$(cd "$(dirname "$0")" && pwd)
. /etc/os-release
# Not before: that file has a NAME too.
export NAME=admin PASSWORD='only for this test 1'
echo "== $PRETTY_NAME $arch"
cd /files
app=(xvfb-run -a cbr-desktop)
case "$ID ${VERSION_ID:-}" in
  "ubuntu 20."* | "almalinux "*)
    app=() # no WebKitGTK 4.1: a server, without the app
    if [ "$(printf '%s\n' "$version" 0.20 | sort -V | head -n 1)" != 0.20 ]; then
      echo "versions before 0.20 do not run here"
      exit 0
    fi
    ;;
esac
case $ID in
  debian | ubuntu)
    export DEBIAN_FRONTEND=noninteractive
    deb=$(dpkg --print-architecture)
    apt-get update -q
    if [ ${#app[@]} = 0 ]; then
      apt-get install -y -q curl "./cbr_${version}_$deb.deb"
      remove=(apt-get remove -y cbr)
    else
      apt-get install -y -q curl xvfb xauth "./cbr_${version}_$deb.deb" "./cbr-desktop_${version}_$deb.deb"
      remove=(apt-get remove -y cbr cbr-desktop)
    fi
    ;;
  almalinux)
    dnf install -y -q diffutils findutils "./cbr-$version-1.$arch.rpm"
    remove=(dnf remove -y cbr)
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
# Versions before 0.20 need the name.
echo "$PASSWORD" | cbr user password || echo "$PASSWORD" | cbr user add "$NAME" --role admin
# A container has no systemd that would start the service.
start() {
  CBR_STATE_DIR=/var/lib/cbr cbr -c /etc/cbr/cbr.toml daemon &
  daemon=$!
  for _ in $(seq 60); do curl -sf http://127.0.0.1:8484/healthz >/dev/null && break; sleep 1; done
}
start
"$here/test-installed.sh" "${app[@]}"
"$here/test-sign-in.sh"

echo "== stay signed in after a restart"
signed() { curl -s -o /dev/null -w '%{http_code}' http://127.0.0.1:8484/api/account -H "Authorization: Bearer $1"; }
enter() {
  curl -sf http://127.0.0.1:8484/api/login -H 'X-CBR: 1' -H 'Content-Type: application/json' \
    -d "{\"user\":\"$NAME\",\"password\":\"$PASSWORD\",\"stay\":$1}" | sed 's/.*"token":"\([0-9a-f]*\)".*/\1/'
}
stays=$(enter true) ends=$(enter false)
kill $daemon
wait $daemon || true
start
[ "$(signed "$stays")" = 200 ]
[ "$(signed "$ends")" = 401 ]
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

# Versions before 0.16 cannot do this.
if cbr computers --help >/dev/null 2>&1; then
  echo "== report to a central computer"
  cbr -c /etc/cbr/cbr.toml https --on
  start
  link=$(cbr -c /etc/cbr/cbr.toml computers add | sed -n 's/.*cbr join "\(.*\)".*/\1/p')
  cbr -c "$work/cbr.toml" join "$link"
  if cbr -c "$work/cbr.toml" join "$link"; then echo "FAILED: the link worked twice"; exit 1; fi
  cbr -c /etc/cbr/cbr.toml computers | tee "$work/list"
  grep -q "$(uname -n)" "$work/list"
  kill $daemon
  wait $daemon || true
fi

if cbr dotfiles --help >/dev/null 2>&1; then
  echo "== dot files and the list of programs"
  mkdir -p "$work/me/.config/x" "$work/me/.cache" "$work/me/Documents"
  echo setting | tee "$work/me/.bashrc" "$work/me/.config/x/x.conf" "$work/me/.cache/x" "$work/me/Documents/x" >/dev/null
  cbr -c "$work/cbr.toml" dotfiles --home "$work/me"
  cbr -c "$work/cbr.toml" run dotfiles
  cbr -c "$work/cbr.toml" restore -r r latest --job dotfiles -t "$work/new"
  me="$work/new$work/me"
  cmp "$work/me/.bashrc" "$me/.bashrc" && cmp "$work/me/.config/x/x.conf" "$me/.config/x/x.conf"
  [ ! -e "$me/.cache" ] && [ ! -e "$me/Documents" ]
  head -n 5 "$work/new/databases/command/programs.txt"
  [ -s "$work/new/databases/command/programs.txt" ]
fi

echo "== uninstall"
"${remove[@]}"
[ ! -e /usr/bin/cbr ] && [ ! -e /usr/bin/cbr-desktop ]
[ -e /etc/cbr/cbr.toml ]
echo "== all fine on $PRETTY_NAME $arch"
