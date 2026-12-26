#!/usr/bin/env bash
# Run a complete backup lifecycle against real storage servers, started on this machine.
# Uses whichever of these it finds in PATH: rclone (S3, WebDAV, FTP), weed (SeaweedFS S3),
# sshd + ssh-keygen (SFTP). Everything lives in a temporary directory.
#
#   cargo build --release && scripts/test-backends.sh [path/to/cbr]
set -u
CBR=$(realpath "${1:-target/release/cbr}")
T=$(mktemp -d)
PIDS=()
cleanup() {
  [ ${#PIDS[@]} -eq 0 ] || kill -9 "${PIDS[@]}" 2>/dev/null # test data only: no need to wait for them
  wait 2>/dev/null
  pkill -f -- "UserKnownHostsFile=$T/known_hosts" 2>/dev/null
  rm -rf "$T"
}
trap cleanup EXIT
export CBR_PASSWORD=test CBR_STATE_DIR="$T/state"

serve() { # name, command...
  local name=$1; shift
  "$@" >"$T/$name.server.log" 2>&1 &
  PIDS+=($!)
}
wait_port() {
  for _ in $(seq 100); do
    (exec 3<>"/dev/tcp/127.0.0.1/$1") 2>/dev/null && return 0
    sleep 0.2
  done
  echo "server on port $1 did not start" >&2
  return 1
}
repo() { # name, backend, options...
  local name=$1 backend=$2; shift 2
  { printf '[repositories.%s]\nbackend = "%s"\n[repositories.%s.options]\n' "$name" "$backend" "$name"
    printf '%s\n' "$@"; } >"$T/$name.toml"
  NAMES+=("$name")
}
NAMES=()

if command -v rclone >/dev/null; then
  mkdir -p "$T"/{rs3/bucket,dav,ftp}
  R=(rclone --config /dev/null)
  if rclone serve s3 --help >/dev/null 2>&1; then
    serve rs3 "${R[@]}" serve s3 "$T/rs3" --addr 127.0.0.1:19001 --auth-key key,secretsecret
    wait_port 19001 && repo rclone-s3 s3 'bucket = "bucket"' 'endpoint = "http://127.0.0.1:19001"' \
      'root = "/cbr"' 'access_key_id = "key"' 'secret_access_key = "secretsecret"'
  fi
  serve dav "${R[@]}" serve webdav "$T/dav" --addr 127.0.0.1:19002 --user u --pass p
  wait_port 19002 && repo webdav webdav 'endpoint = "http://127.0.0.1:19002"' 'root = "/cbr"' \
    'username = "u"' 'password = "p"'
  serve ftp "${R[@]}" serve ftp "$T/ftp" --addr 127.0.0.1:19003 --passive-port 19100-19199 --user u --pass p
  wait_port 19003 && repo ftp ftp 'endpoint = "ftp://127.0.0.1:19003"' 'root = "/cbr"' 'user = "u"' 'password = "p"'
fi

if command -v weed >/dev/null; then
  mkdir "$T/weed"
  echo '{"identities":[{"name":"t","credentials":[{"accessKey":"key","secretKey":"secretsecret"}],"actions":["Admin","Read","Write","List"]}]}' >"$T/weed.json"
  serve weed weed server -dir="$T/weed" -ip=127.0.0.1 -s3 -s3.port=19004 -s3.config="$T/weed.json" \
    -master.port=19005 -volume.port=19006 -filer.port=19007 -volume.max=20
  if wait_port 19004; then
    for _ in $(seq 60); do
      echo 's3.bucket.create -name bucket' | weed shell -master=127.0.0.1:19005 -filer=127.0.0.1:19007 >"$T/weed.shell.log" 2>&1
      echo 's3.bucket.list' | weed shell -master=127.0.0.1:19005 -filer=127.0.0.1:19007 2>/dev/null | grep -q bucket && break
      sleep 0.5
    done
    repo seaweedfs-s3 s3 'bucket = "bucket"' 'endpoint = "http://127.0.0.1:19004"' \
      'root = "/cbr"' 'access_key_id = "key"' 'secret_access_key = "secretsecret"'
  fi
fi

SSHD=$(command -v sshd)
if [ -n "$SSHD" ] && command -v ssh-keygen >/dev/null; then
  ssh-keygen -q -t ed25519 -N '' -f "$T/host"
  ssh-keygen -q -t ed25519 -N '' -f "$T/id"
  cp "$T/id.pub" "$T/authorized"
  printf '%s\n' 'Port 19008' 'ListenAddress 127.0.0.1' "HostKey $T/host" "AuthorizedKeysFile $T/authorized" \
    'StrictModes no' 'UsePAM no' "PidFile $T/sshd.pid" 'PasswordAuthentication no' \
    'Subsystem sftp internal-sftp' >"$T/sshd_config"
  serve sshd "$SSHD" -D -e -f "$T/sshd_config"
  # Keep the user's own ssh settings and known_hosts out of this.
  mkdir "$T/bin"
  printf '#!/bin/sh\nexec "%s" -F /dev/null -o UserKnownHostsFile="%s" "$@"\n' "$(command -v ssh)" "$T/known_hosts" >"$T/bin/ssh"
  chmod +x "$T/bin/ssh"
  export PATH="$T/bin:$PATH"
  wait_port 19008 && repo sftp sftp "endpoint = \"ssh://$(id -un)@127.0.0.1:19008\"" "root = \"$T/sftp\"" \
    "key = \"$T/id\"" 'known_hosts_strategy = "accept"'
fi

[ ${#NAMES[@]} -gt 0 ] || { echo "no test servers found in PATH" >&2; exit 2; }

mkdir -p "$T/src/docs"
head -c 9000000 /dev/urandom >"$T/src/big.bin"
echo hello >"$T/src/docs/näme with space.txt"
: >"$T/src/empty"

lifecycle() ( # runs in a subshell, stops at the first failure
  set -e
  name=$1
  c() { "$CBR" -c "$T/$name.toml" "$@"; }
  c init -r "$name"
  c backup -r "$name" "$T/src"
  cp -r "$T/src" "$T/$name.src"
  echo "only in $name" >"$T/$name.src/docs/extra"
  c backup -r "$name" --job second "$T/$name.src"
  c check -r "$name" --read-data
  c restore -r "$name" latest --job manual -t "$T/$name.out"
  diff -r "$T/src" "$T/$name.out$T/src"
  c forget -r "$name" --job second --snapshot latest --prune
  c check -r "$name" --read-data
  [ "$(c snapshots -r "$name" --json | grep -c '"hostname"')" = 1 ]
  c backup -r "$name" "$T/src"
  c stats -r "$name"
  c unlock -r "$name" --all | grep -q 'removed 0 lock' # nothing left locked
)

echo "servers ready after ${SECONDS}s"
for name in "${NAMES[@]}"; do
  ( SECONDS=0
    if lifecycle "$name" >"$T/$name.log" 2>&1; then echo "ok      $name (${SECONDS}s)"
    else echo "FAILED  $name"; tail -15 "$T/$name.log" | sed 's/^/        /'; touch "$T/failed"; fi ) &
  TESTS+=($!)
done
wait "${TESTS[@]}"
if [ -e "$T/known_hosts" ] && pgrep -f -- "UserKnownHostsFile=$T/known_hosts" >/dev/null; then
  echo "FAILED  ssh connections were left open"
  touch "$T/failed"
fi
[ ! -e "$T/failed" ]
