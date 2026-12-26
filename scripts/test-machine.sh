#!/usr/bin/env bash
# Back up a real virtual machine, running and shut off, with libvirt and QEMU in a session of
# its own. Needs virsh, libvirtd, qemu-system-x86_64 and qemu-img in PATH.
#
#   cargo build --release && scripts/test-machine.sh [path/to/cbr]
set -u
CBR=$(realpath "${1:-target/release/cbr}")
T=$(mktemp -d /tmp/cbr-vm.XXXXXX) # short: socket paths are limited
export HOME=$T/home XDG_RUNTIME_DIR=$T/run XDG_CONFIG_HOME=$T/config XDG_CACHE_HOME=$T/cache XDG_DATA_HOME=$T/data CBR_STATE_DIR=$T/state
mkdir -m 700 "$HOME" "$XDG_RUNTIME_DIR"; mkdir "$T/staging"
URI="qemu:///session?socket=$XDG_RUNTIME_DIR/libvirt/libvirt-sock"
V=(virsh -q -c "$URI"); LIBVIRTD=
trap '"${V[@]}" destroy cbr-test >/dev/null 2>&1; [ -z "$LIBVIRTD" ] || kill $LIBVIRTD; wait; rm -rf "$T"' EXIT
FAILED=0
check() { if [ "$2" = "$3" ]; then echo "ok      $1"; else echo "FAILED  $1: expected '$2', got '$3'"; FAILED=1; fi; }

libvirtd >"$T/libvirtd.log" 2>&1 & LIBVIRTD=$!
for _ in $(seq 100); do "${V[@]}" version >/dev/null 2>&1 && break; sleep 0.1; done
qemu-img create -q -f qcow2 "$T/a.qcow2" 64M; qemu-img create -q -f raw "$T/b.raw" 32M
qemu-io -f qcow2 -c 'write -P 17 1M 3M' "$T/a.qcow2" >/dev/null; qemu-io -f raw -c 'write -P 34 5M 1M' "$T/b.raw" >/dev/null
KIND=qemu; [ -w /dev/kvm ] && KIND=kvm
cat >"$T/vm.xml" <<XML
<domain type='$KIND'><name>cbr-test</name><memory unit='MiB'>64</memory><os><type arch='x86_64'>hvm</type></os>
<devices><emulator>$(command -v qemu-system-x86_64)</emulator>
<disk type='file' device='disk'><driver name='qemu' type='qcow2'/><source file='$T/a.qcow2'/><target dev='vda' bus='virtio'/></disk>
<disk type='file' device='disk'><driver name='qemu' type='raw'/><source file='$T/b.raw'/><target dev='vdb' bus='virtio'/></disk>
<disk type='file' device='cdrom'><target dev='sda' bus='sata'/></disk>
</devices></domain>
XML
"${V[@]}" define "$T/vm.xml" || { tail "$T/libvirtd.log"; exit 1; }
cat >"$T/c.toml" <<TOML
[repositories.r]
backend = "fs"
options = { root = "$T/repo" }
[jobs.vm]
repository = "r"
[[jobs.vm.machines]]
name = "cbr-test"
uri = "$URI"
staging_dir = "$T/staging"
TOML
"$CBR" -c "$T/c.toml" init -r r --no-encryption >/dev/null
run() { "$CBR" -c "$T/c.toml" run vm >"$T/log" 2>&1 || { cat "$T/log"; FAILED=1; }; }
restore() { rm -rf "$T/out"; "$CBR" -c "$T/c.toml" restore -r r latest -t "$T/out" >/dev/null; }
same() { qemu-img compare -f raw -F "$2" "$T/out/machines/cbr-test/$1.img" "$3" 2>&1 | tail -1; }

run; restore
check 'shut off: qcow2 disk' 'Images are identical.' "$(same vda qcow2 "$T/a.qcow2")"
check 'shut off: raw disk' 'Images are identical.' "$(same vdb raw "$T/b.raw")"

"${V[@]}" start cbr-test || { cat "$T"/cache/libvirt/qemu/log/*.log; exit 1; }
# Write through QEMU, as the machine itself would.
"${V[@]}" qemu-monitor-command cbr-test --hmp 'qemu-io -d /machine/peripheral/virtio-disk0/virtio-backend "write -P 51 20M 2M"'
run; restore
check 'still running' running "$("${V[@]}" domstate cbr-test | head -1)"
check 'nothing left in the staging folder' 0 "$(ls "$T/staging" | wc -l)"
"${V[@]}" destroy cbr-test
check 'running: the data was written while it ran' '' "$(qemu-io -f raw -c 'read -P 51 20M 2M' "$T/out/machines/cbr-test/vda.img" | grep -i fail)"
check 'running: disk with new data' 'Images are identical.' "$(same vda qcow2 "$T/a.qcow2")"
check 'running: second disk' 'Images are identical.' "$(same vdb raw "$T/b.raw")"
"${V[@]}" undefine cbr-test
check 'definition can be used again' 0 "$("${V[@]}" define "$T/out/machines/cbr-test/machine.xml" >/dev/null 2>&1; echo $?)"
exit $FAILED
