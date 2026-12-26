#!/usr/bin/env bash
# A practice setup on your own computer: a throwaway PostgreSQL with a small
# "shop" database, a folder of files, an encryption key and a fake off-server
# store (a local folder). Nothing outside ./sandbox is touched.
#
#   bash tests/sandbox.sh          start it, then try the commands it prints
#   bash tests/sandbox.sh stop     stop PostgreSQL and delete ./sandbox
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd)
S="$ROOT/sandbox"
PORT=55498

if [[ ${1:-} == stop ]]; then
  pg_ctl -D "$S/pgdata" stop -m fast >/dev/null 2>&1 || true
  rm -rf "$S"
  echo "sandbox removed"
  exit 0
fi
[[ ! -e $S ]] || { echo "sandbox already exists: bash tests/sandbox.sh stop  first"; exit 1; }

mkdir -p "$S/offsite" "$S/files/invoices"
initdb -D "$S/pgdata" -U postgres --auth=trust >/dev/null
pg_ctl -D "$S/pgdata" -o "-p $PORT -k $S -c listen_addresses=localhost" -l "$S/pg.log" start >/dev/null
U="postgres://postgres@localhost:$PORT"
psql -q "$U/postgres" <<'SQL'
CREATE DATABASE shop;
\c shop
CREATE TABLE customers (id serial PRIMARY KEY, name text);
CREATE TABLE orders (id serial PRIMARY KEY, customer_id int REFERENCES customers, total numeric);
INSERT INTO customers (name) SELECT 'Customer ' || g FROM generate_series(1, 100) g;
INSERT INTO orders (customer_id, total) SELECT 1 + g % 100, g * 10 FROM generate_series(1, 500) g;
SQL
echo "Invoice 001" >"$S/files/invoices/001.txt"
age-keygen -o "$S/backup.key" 2>/dev/null
age-keygen -y "$S/backup.key" >"$S/recipients"
cat >"$S/backup.conf" <<EOF
NAME=shop
DATABASE_URL=$U/shop
FOLDERS="$S/files"
BACKUP_ROOT=$S/backups
STATE_DIR=$S/state
OFFSITE_REMOTE=$S/offsite
AGE_RECIPIENTS=$S/recipients
CORE_TABLES="customers orders"
export RCLONE_CONFIG=/dev/null
EOF

cat <<EOF

Sandbox ready: database "shop" (100 customers, 500 orders) on port $PORT,
files in sandbox/files, off-server store = sandbox/offsite.

Try, in order:

  alias cb='bin/cron-backup -c sandbox/backup.conf'

  cb run                         # 1. back up
  cb list                        # 2. see the backup set
  ls sandbox/offsite/*/          # 3. the off-server copy: only encrypted .age files
  cb drill                       # 4. test-restore it into a scratch database
  cb status                      # 5. history and health

  # 6. disaster: delete the orders, then recover into a fresh database
  psql $U/shop -c 'DELETE FROM orders'
  createdb -h localhost -p $PORT -U postgres shop_recovered
  cb restore \$(cb list | tail -1) --db $U/shop_recovered --files sandbox/recovered
  psql $U/shop_recovered -c 'SELECT count(*) FROM orders'     # 500 again
  cat sandbox/recovered/files/invoices/001.txt

  # 7. open the off-server copy with the private key
  age -d -i sandbox/backup.key sandbox/offsite/*/manifest.age

When done:  bash tests/sandbox.sh stop
EOF
