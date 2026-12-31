#!/usr/bin/env bash
# On a Mac: install the package, sign in, open the app, back up and restore, report to a central
# computer, and uninstall. Used in CI.
#   test-mac.sh PACKAGE VERSION
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
version=$2
export NAME=admin PASSWORD='only for this test 1'
echo "== macOS $(sw_vers -productVersion) $(uname -m)"
trap 'code=$?; if [ $code != 0 ]; then echo "--- log"; sudo tail -40 /var/log/cbr.log /var/log/install.log; fi; exit $code' EXIT
sudo installer -pkg "$1" -target /
[ "$(/usr/local/bin/cbr --version)" = "cbr $version" ]
# Versions before 0.20 need the name.
echo "$PASSWORD" | sudo /usr/local/bin/cbr user password || echo "$PASSWORD" | sudo /usr/local/bin/cbr user add "$NAME" --role admin
"$here/test-installed.sh" "/Applications/Backup and Recovery.app/Contents/MacOS/cbr-desktop"
"$here/test-sign-in.sh"

echo "== private"
if cat /etc/cbr/cbr.toml 2>/dev/null; then echo "FAILED: everyone can read the settings"; exit 1; fi
[ "$(stat -f '%Su %Sp' /Library/cbr/cbr)" = "root -rwxr-xr-x" ]

echo "== back up and restore"
work=$(cd "$(mktemp -d)" && pwd -P)
mkdir "$work/data"
head -c 3000000 /dev/urandom >"$work/data/file"
xattr -w com.apple.metadata:kMDItemComment 'a note' "$work/data/file"
echo x >"$work/data/café"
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
cbr() { /usr/local/bin/cbr -c "$work/cbr.toml" "$@"; }
cbr init -r r --no-encryption
cbr run j
cbr restore -r r latest -t "$work/out"
back=$(find "$work/out" -type f -name file)
cmp "$work/data/file" "$back"
[ "$(xattr -p com.apple.metadata:kMDItemComment "$back")" = 'a note' ]
cmp "$work/data/café" "$(dirname "$back")/café"

echo "== dot files and the list of programs"
mkdir -p "$work/me/.config" "$work/me/Documents"
echo setting | tee "$work/me/.zshrc" "$work/me/.config/x" "$work/me/Documents/x" >/dev/null
cbr dotfiles --home "$work/me"
cbr run dotfiles
cbr restore -r r latest --job dotfiles -t "$work/new"
cmp "$work/me/.zshrc" "$work/new$work/me/.zshrc" && cmp "$work/me/.config/x" "$work/new$work/me/.config/x"
[ ! -e "$work/new$work/me/Documents" ]
grep '^# brew' "$work/new/databases/command/programs.txt"

echo "== report to a central computer, over an update of the package"
sudo /usr/local/bin/cbr https --on 127.0.0.1:8485
sudo installer -pkg "$1" -target /
for _ in $(seq 60); do curl -sf http://127.0.0.1:8484/healthz >/dev/null && break; sleep 1; done
link=$(sudo /usr/local/bin/cbr computers add | sed -n 's/.*cbr join "\(.*\)".*/\1/p' | sed 's#//[^:/]*:#//localhost:#')
cbr join "$link"
sudo /usr/local/bin/cbr computers | tee "$work/list"
grep -q macOS "$work/list"

echo "== uninstall"
sudo /Library/cbr/uninstall.sh
[ ! -e /usr/local/bin/cbr ] && [ ! -e /Library/cbr ] && [ ! -e "/Applications/Backup and Recovery.app" ]
if curl -sf http://127.0.0.1:8484/healthz; then echo "FAILED: still running"; exit 1; fi
sudo test -e /etc/cbr/cbr.toml
echo "== all fine"
