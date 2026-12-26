#!/usr/bin/env bash
# Install cron-backup on a server. Run as root from this folder:
#   sudo bash install.sh            # cron schedule (default)
#   sudo bash install.sh --systemd  # systemd timers instead of cron
# Safe to run again; it never overwrites an existing config.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
die() { echo "install: $*" >&2; exit 1; }
[[ $EUID -eq 0 ]] || die "run as root (sudo bash install.sh)"

# age: a pinned release, checked against its SHA-256. Distribution packages
# (Ubuntu / Debian ship 1.1) cannot encrypt to the post-quantum keys that
# current age-keygen makes by default.
AGE_VERSION=v1.4.0
declare -A AGE_SHA256=(
  [amd64]=63d2f666efd5456eff86c956449ecb322f2b6eb6c5a5af4714ebb318650867cd
  [arm64]=2d6f8a8c3eb30f365103993601a71fce71e57eeccf6a4c43c42192f899eab436
)
if [[ $(/usr/local/bin/age --version 2>/dev/null) != "$AGE_VERSION" ]]; then
  arch=$(uname -m)
  case $arch in x86_64) arch=amd64 ;; aarch64) arch=arm64 ;; esac
  [[ -n ${AGE_SHA256[$arch]:-} ]] || die "no pinned age build for $arch; install age >= 1.3 yourself"
  tmp=$(mktemp -d)
  trap 'rm -rf "$tmp"' EXIT
  echo "installing age $AGE_VERSION ($arch)"
  curl -fsSL -o "$tmp/age.tgz" \
    "https://github.com/FiloSottile/age/releases/download/$AGE_VERSION/age-$AGE_VERSION-linux-$arch.tar.gz"
  echo "${AGE_SHA256[$arch]}  $tmp/age.tgz" | sha256sum -c --quiet - || die "age download checksum mismatch"
  tar -xzf "$tmp/age.tgz" -C "$tmp"
  install -m 0755 "$tmp/age/age" "$tmp/age/age-keygen" /usr/local/bin/
fi
command -v rclone >/dev/null || { echo "installing rclone"; apt-get install -y rclone; }
command -v pg_dump >/dev/null || grep -qs '^PG_EXEC=' /etc/cron-backup/*.conf ||
  echo "note: no pg_dump here; install postgresql-client, or set PG_EXEC in the config"

install -m 0755 "$here/bin/cron-backup" /usr/local/sbin/cron-backup
install -d -m 0700 /etc/cron-backup
if [[ ! -e /etc/cron-backup/backup.conf ]]; then
  install -m 0600 "$here/config/backup.conf.example" /etc/cron-backup/backup.conf
  echo "wrote /etc/cron-backup/backup.conf — edit it next"
fi

if [[ ${1:-} == --systemd ]]; then
  install -m 0644 "$here"/systemd/* /etc/systemd/system/
  systemctl daemon-reload
  systemctl enable --now cron-backup@backup.timer cron-backup-drill@backup.timer
  systemctl list-timers 'cron-backup*' --no-pager
else
  install -m 0644 "$here/cron/cron-backup" /etc/cron.d/cron-backup
  echo "installed /etc/cron.d/cron-backup (nightly backup 01:30, Sunday drill 03:30, hourly check)"
fi
echo
echo "Next: edit /etc/cron-backup/backup.conf, put your age public key in the AGE_RECIPIENTS file,"
echo "then test:  cron-backup run && cron-backup drill && cron-backup status"
