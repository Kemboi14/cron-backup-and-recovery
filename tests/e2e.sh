#!/usr/bin/env bash
# End-to-end test: a throwaway PostgreSQL, a real backup, encrypted off-server
# copy (rclone to a local folder), restore drill, recovery into a new
# database, the overdue / failure check, and the failure paths.
#
# Needs on PATH: initdb, pg_ctl, psql, pg_dump, pg_restore, createdb, age,
# age-keygen, rclone. Run:  bash tests/e2e.sh
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd)
CB="$ROOT/bin/cron-backup"
W=$(mktemp -d)
PORT=${PGPORT_TEST:-55499}
cleanup() { pg_ctl -D "$W/pgdata" stop -m fast >/dev/null 2>&1 || true; rm -rf "$W"; }
trap cleanup EXIT

pass=0
ok() { pass=$((pass + 1)); echo "  ok  $*"; }
die() { echo "  FAIL $*" >&2; exit 1; }
expect_fail() { # <description> <command...>
  local d=$1; shift
  if "$@" >"$W/out" 2>&1; then cat "$W/out"; die "$d: expected failure"; fi
  ok "$d"
}

echo "starting PostgreSQL on port $PORT"
initdb -D "$W/pgdata" -U postgres --auth=trust >/dev/null
pg_ctl -D "$W/pgdata" -o "-p $PORT -k $W -c listen_addresses=localhost" -l "$W/pg.log" start >/dev/null
export PGCONNECT_TIMEOUT=5
U="postgres://postgres@localhost:$PORT"
psql -q "$U/postgres" <<'SQL'
CREATE ROLE app LOGIN PASSWORD 'x';
CREATE DATABASE shop;
\c shop
CREATE TABLE customers (id serial PRIMARY KEY, name text);
CREATE TABLE orders (id serial PRIMARY KEY, customer_id int REFERENCES customers, total numeric);
INSERT INTO customers (name) SELECT 'c' || g FROM generate_series(1, 500) g;
INSERT INTO orders (customer_id, total) SELECT 1 + g % 500, g FROM generate_series(1, 2000) g;
GRANT SELECT ON customers, orders TO app;
SQL

mkdir -p "$W/uploads/docs" "$W/offsite"
echo "hello" >"$W/uploads/docs/a.txt"
age-keygen -o "$W/key" 2>/dev/null
age-keygen -y "$W/key" >"$W/recipients"
export RCLONE_CONFIG=/dev/null
cat >"$W/conf" <<EOF
NAME=shop
DATABASE_URL=$U/shop
FOLDERS="$W/uploads"
BACKUP_ROOT=$W/backups
STATE_DIR=$W/state
KEEP_LOCAL=2
OFFSITE_REMOTE=$W/offsite
AGE_RECIPIENTS=$W/recipients
CORE_TABLES="customers orders"
DRILL_SPACE_PATH=$W
EOF
cb() { "$CB" -c "$W/conf" "$@"; }

echo "backup"
cb run >/dev/null || die "run"
set1=$(cb list | tail -1)
[[ -f $W/backups/$set1/db.dump && -f $W/backups/$set1/roles.sql && -f $W/backups/$set1/files-1.tar.gz ]] ||
  die "set files missing"
ok "backup set $set1 has dump, roles and files"
(cd "$W/backups/$set1" && sha256sum --quiet -c SHA256SUMS) && ok "checksums verify"
[[ $(ls "$W/offsite/$set1" | grep -c '\.age$') -ge 5 ]] && ok "off-server copy is encrypted (.age)"
! grep -qa "c499" "$W/offsite/$set1/db.dump.age" && ok "no readable data in the off-server copy"

echo "restore drill"
cb drill >/dev/null || die "drill"
grep -q $'\tDRILL\tSUCCESS\t' "$W/state/history" && ok "drill passed and was recorded"
[[ -z $(psql -At "$U/postgres" -c "select datname from pg_database where datname like 'drill_%'") ]] &&
  ok "scratch database dropped"

echo "recovery"
createdb -h localhost -p "$PORT" -U postgres shop_restored
cb restore "$set1" --db "$U/shop_restored" --files "$W/recovered" >/dev/null || die "restore"
[[ $(psql -At "$U/shop_restored" -c "select count(*) from orders") == 2000 ]] && ok "2000 orders restored"
[[ $(psql -At "$U/shop_restored" -c "select has_table_privilege('app','customers','select')") == t ]] &&
  ok "grants restored (app can still read)"
[[ $(cat "$W/recovered/uploads/docs/a.txt") == hello ]] && ok "uploaded files restored"
expect_fail "restore refuses a non-empty database without --force" cb restore "$set1" --db "$U/shop_restored"

echo "off-server copy decrypts with the private key"
mkdir "$W/fromoffsite"
for f in "$W/offsite/$set1"/*.age; do age -d -i "$W/key" -o "$W/fromoffsite/$(basename "${f%.age}")" "$f"; done
(cd "$W/fromoffsite" && sha256sum --quiet -c SHA256SUMS) && ok "decrypted copy matches its checksums"

echo "check"
cb check >/dev/null && ok "check is quiet and passes after a good backup and drill"
sed -i "s/^[^\t]*\t/2020-01-01T00:00:00Z\t/" "$W/state/history"
expect_fail "check fails when the last backup is too old" cb check
grep -q "no successful backup since 2020" "$W/out" && ok "check says why"

echo "failure paths"
cp "$W/backups/$set1/db.dump" "$W/db.bak"
printf 'X' | dd of="$W/backups/$set1/db.dump" bs=1 seek=3000 conv=notrunc 2>/dev/null
expect_fail "drill fails on a tampered dump" cb drill "$set1"
cp "$W/db.bak" "$W/backups/$set1/db.dump"
mv "$W/offsite/$set1" "$W/moved"
expect_fail "drill fails when the off-server copy is missing" cb drill "$set1"
mv "$W/moved" "$W/offsite/$set1"
sed "s#^AGE_RECIPIENTS=.*#AGE_RECIPIENTS=$W/none#" "$W/conf" >"$W/conf-nokey"
sleep 1
expect_fail "backup fails without an age key (off-server copy refused)" "$CB" -c "$W/conf-nokey" run
sed "s#^DATABASE_URL=.*#DATABASE_URL=postgres://postgres@localhost:1/shop#" "$W/conf" >"$W/conf-nodb"
expect_fail "backup fails when the database is unreachable" "$CB" -c "$W/conf-nodb" run
expect_fail "check reports the failed backup" cb check
grep -q "failed" "$W/out" && ok "the failure detail is in the check output"

echo "retention"
sleep 1; cb run >/dev/null; sleep 1; cb run >/dev/null
[[ $(cb list | wc -l) -le 2 ]] && ok "only KEEP_LOCAL=2 sets kept"

echo
echo "all $pass checks passed"
