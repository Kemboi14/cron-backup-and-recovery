#!/bin/sh
# Install cbr as a systemd service. Run as root from the unpacked release or the source tree:
#
#   sudo deploy/install-linux.sh [path/to/cbr]
#   sudo deploy/install-linux.sh --uninstall     (keeps settings, history and backups)
#
# DESTDIR=/some/folder installs there without touching systemd.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
root=${DESTDIR:-}
unit=$root/etc/systemd/system/cbr.service
if [ -z "$root" ] && [ "$(id -u)" != 0 ]; then echo "run this as root" >&2; exit 1; fi

if [ "${1:-}" = --uninstall ]; then
  [ -n "$root" ] || systemctl disable --now cbr.service || true
  rm -f "$unit" "$root/usr/local/bin/cbr"
  [ -n "$root" ] || systemctl daemon-reload
  echo "removed; settings are still in $root/etc/cbr and history in $root/var/lib/cbr"
  exit 0
fi

program=${1:-}
for candidate in "$here/cbr" "$here/../cbr" "$here/../target/release/cbr"; do
  [ -n "$program" ] || { [ -f "$candidate" ] && program=$candidate; } || true
done
[ -f "$program" ] || { echo "no cbr program found; give its path" >&2; exit 1; }
"$program" --version >/dev/null || { echo "$program does not run on this system" >&2; exit 1; }

install -d "$root/usr/local/bin" "$root/etc/systemd/system"
install -d -m 700 "$root/etc/cbr"
# Replaced in one step, also while it is running.
install -m 755 "$program" "$root/usr/local/bin/cbr.new"
mv -f "$root/usr/local/bin/cbr.new" "$root/usr/local/bin/cbr"
install -m 644 "$here/cbr.service" "$unit"
new=0
if [ ! -e "$root/etc/cbr/cbr.toml" ]; then
  new=1
  umask 077
  cat >"$root/etc/cbr/cbr.toml" <<'TOML'
[web]
listen = "127.0.0.1:8484"

# [repositories.backup]
# backend = "fs"
# password_file = "/etc/cbr/password"
# options = { root = "/mnt/backup/cbr" }

# [jobs.system]
# repository = "backup"
# sources = ["/etc", "/home", "/root", "/var/lib"]
# exclude = ["**/.cache/**"]
# one_file_system = true
# schedule = "0 2 * * *"
# drill_schedule = "@monthly"
# catch_up = true
# retention = { keep_daily = 14, keep_weekly = 8, keep_monthly = 12 }
# prune = true
TOML
fi
if [ -z "$root" ]; then
  cbr="$root/usr/local/bin/cbr"
  # The first time: an access token, so that storage and jobs can be added in the dashboard.
  if [ "$new" = 1 ]; then CBR_STATE_DIR=/var/lib/cbr "$cbr" -c /etc/cbr/cbr.toml setup >/dev/null; fi
  systemctl daemon-reload
  systemctl enable cbr.service
  systemctl restart cbr.service
  if [ "$new" = 1 ] && [ -t 0 ]; then
    echo "Choose a password for the dashboard, at least 10 characters."
    "$cbr" -c /etc/cbr/cbr.toml user password || echo "Try again with: sudo cbr user password"
  elif [ "$new" = 1 ]; then
    echo "Set a password for the dashboard: sudo cbr user password"
  fi
fi
echo "installed. Settings: $root/etc/cbr/cbr.toml"
echo "dashboard: http://127.0.0.1:8484"
