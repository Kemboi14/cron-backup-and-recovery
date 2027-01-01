#!/usr/bin/env bash
# As root on a computer with systemd that may be changed, such as one of GitHub: install the service and
# let it make a backup of the server by itself. A backup from the command line can do more than the
# service, so it does not show what the service misses. Needs bindfs.
#   test-service.sh [path/to/cbr]
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
program=${1:-$here/../target/release/cbr}
work=$(mktemp -d)
loop=
end() {
  status=$?
  # First: nothing that waits for the share could be stopped otherwise.
  pkill -CONT -x bindfs || true
  [ $status = 0 ] || journalctl -u cbr --no-pager -n 100 || true
  systemctl stop cbr || true
  umount /srv/gone || true
  systemctl stop srv-disk.automount srv-disk.mount || true
  sed -i '/ \/srv\/disk /d' /etc/fstab
  systemctl daemon-reload
  [ -z "$loop" ] || losetup -d "$loop" || true
}
trap end EXIT

echo "== a disk that is mounted on demand, and a share whose server is gone"
mkdir -p /srv/disk /srv/gone "$work/share"
truncate -s 64M "$work/disk.img"
mkfs.ext4 -q "$work/disk.img"
loop=$(losetup --find --show "$work/disk.img")
mount "$loop" /srv/disk
echo "on the disk" >/srv/disk/file
umount /srv/disk
echo "$loop /srv/disk ext4 noauto,x-systemd.automount 0 0" >>/etc/fstab
systemctl daemon-reload
systemctl start srv-disk.automount
bindfs -o fsname=server:/share "$work/share" /srv/gone

echo "== install"
"$here/../deploy/install-linux.sh" "$program"
systemctl stop cbr
config=/etc/cbr/cbr.toml
cat >>$config <<'TOML'

[repositories.r]
backend = "fs"
options = { root = "/srv/repo" }
TOML
cbr() { /usr/local/bin/cbr -c $config "$@"; }
cbr init -r r --no-encryption
cbr server -r r --schedule "* * * * *"
# Everything would take too long.
sed -i "s#^sources = .*#sources = [\"/srv\", \"/usr/lib/modules/$(uname -r)\"]#" $config
# This one came later than the job.
mkdir /srv/later
echo chunk >/srv/later/chunk
cat >>$config <<'TOML'

[repositories.later]
backend = "fs"
options = { root = "/srv/later" }
TOML

echo "== the service makes a backup"
pkill -STOP -x bindfs
# Nobody has looked at the disk yet.
if grep -q ' /srv/disk ext4 ' /proc/self/mounts; then echo "FAILED: the disk is mounted already"; exit 1; fi
systemctl start cbr
for _ in $(seq 90); do
  cbr restore -r r latest --job server -t "$work/out" >/dev/null 2>&1 && break
  rm -rf "$work/out"
  sleep 2
done
out=$work/out
ls "$out" "$out/srv"
[ "$(cat "$out/srv/disk/file")" = "on the disk" ]
[ -d "$out/srv/gone" ]
[ -d "$out/srv/repo" ]
[ -z "$(ls -A "$out/srv/repo")" ]
[ -z "$(ls -A "$out/srv/later")" ]
[ -n "$(find "$out/usr/lib/modules" -name '*.ko*' -print -quit)" ]
plan=$out/databases/command/system.txt
sed -n '/^== Disks/,/^== Mounted/p' "$plan"
# The partitions, which only those can read who may open the disks.
grep -q '^label: ' "$plan"
grep -q '^device: ' "$plan"
echo "== all fine"
