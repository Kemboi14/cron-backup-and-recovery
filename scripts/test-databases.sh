#!/usr/bin/env bash
# Back up real database servers, started on this machine, and restore them into empty ones.
# Uses whichever it finds in PATH: PostgreSQL, MySQL, MariaDB, MongoDB, Redis/Valkey, SQLite.
#
#   cargo build --release && scripts/test-databases.sh [path/to/cbr]
set -u
CBR=$(realpath "${1:-target/release/cbr}")
T=$(mktemp -d)
PIDS=()
trap 'kill "${PIDS[@]}" 2>/dev/null; wait 2>/dev/null; rm -rf "$T"' EXIT
export CBR_STATE_DIR="$T/state" DB_PASSWORD='p"w $1' 
FAILED=0
have() { command -v "$1" >/dev/null; }
retry() { for _ in $(seq 150); do "$@" >/dev/null 2>&1 && return 0; sleep 0.2; done; echo "no answer: $*" >&2; return 1; }
result() { if [ "$2" = "$3" ]; then echo "ok      $1"; else echo "FAILED  $1: expected '$2', got '$3'"; FAILED=1; fi; }
backup() { # name, databases entry
  printf '[repositories.r]\nbackend = "fs"\noptions = { root = "%s" }\n[jobs.%s]\nrepository = "r"\n[[jobs.%s.databases]]\n%s\n' \
    "$T/repo-$1" "$1" "$1" "$2" >"$T/$1.toml"
  "$CBR" -c "$T/$1.toml" init -r r --no-encryption >/dev/null && "$CBR" -c "$T/$1.toml" run "$1" >"$T/$1.log" 2>&1 || { cat "$T/$1.log"; return 1; }
  # A drill must be able to tell that this dump can be used.
  # The result is returned: FAILED would be lost where this runs in a subshell.
  local good=1
  "$CBR" -c "$T/$1.toml" drill "$1" >"$T/$1.drill" 2>/dev/null && ! grep -q 'install ' "$T/$1.drill" || good=0
  sed -n 's/^  \([A-Z][^:]*: .*\)/drill   \1/p' "$T/$1.drill"
  [ $good = 1 ] || { echo "FAILED  drill of $1"; cat "$T/$1.drill"; return 1; }
}
dump() { "$CBR" -c "$T/$1.toml" cat -r r latest "$2"; }

postgres() {
  export LC_ALL=C
  echo "$DB_PASSWORD" >"$T/pw"
  initdb -D "$T/pg" -U admin --pwfile="$T/pw" -A scram-sha-256 >/dev/null || return 1
  command postgres -D "$T/pg" -p 15432 -h 127.0.0.1 -k "$T" >"$T/pg.log" 2>&1 & PIDS+=($!)
  export PGHOST=127.0.0.1 PGPORT=15432 PGUSER=admin PGPASSWORD=$DB_PASSWORD
  retry psql -d postgres -c 'select 1' || return 1
  psql -q -d postgres -c 'create database shop' -c 'create role seller'
  psql -q -d shop -c "create table t as select i, md5(i::text) m from generate_series(1,50000) i"
  local sum="select count(*)||md5(string_agg(m,'' order by i)) from t" want
  want=$(psql -At -d shop -c "$sum")
  local login='type = "postgresql"
host = "127.0.0.1"
port = 15432
user = "admin"
password = "${DB_PASSWORD}"'
  (unset PGPASSWORD; backup pgone "$login
database = \"shop\"" && backup pgall "$login") || return 1
  psql -q -d postgres -c 'create database copy'
  dump pgone databases/postgresql/shop.dump | pg_restore -d copy
  result "PostgreSQL, one database" "$want" "$(psql -At -d copy -c "$sum")"
  psql -q -d postgres -c 'drop database shop' -c 'drop role seller'
  dump pgall databases/postgresql/all.sql | psql -q -d postgres >/dev/null 2>&1
  result "PostgreSQL, all databases and roles" "$want seller" "$(psql -At -d shop -c "$sum") $(psql -At -d shop -c "select rolname from pg_roles where rolname='seller'")"
}
mariadb_() {
  local sock="$T/my.sock"
  mariadb-install-db --no-defaults --datadir="$T/my" --auth-root-authentication-method=normal >"$T/my.log" 2>&1 || { tail "$T/my.log"; return 1; }
  mariadbd --no-defaults --datadir="$T/my" --socket="$sock" --port=13306 --bind-address=127.0.0.1 >>"$T/my.log" 2>&1 & PIDS+=($!)
  local sql=(mariadb --no-defaults -uroot -S "$sock" -N)
  retry "${sql[@]}" -e 'select 1' || return 1
  "${sql[@]}" -e "create user cbr@'127.0.0.1' identified by '$DB_PASSWORD'; grant all on *.* to cbr@'127.0.0.1'; create database shop; use shop;
    create table t (i int primary key, b blob); insert into t select seq, unhex(md5(seq)) from seq_1_to_50000; create procedure p() select 1;"
  local sum="select count(*), sum(crc32(b)) from shop.t; select count(*) from information_schema.routines where routine_schema='shop'" want
  want=$("${sql[@]}" -e "$sum")
  backup maria 'type = "mariadb"
host = "127.0.0.1"
port = 13306
user = "cbr"
password = "${DB_PASSWORD}"
database = "shop"' || return 1
  "${sql[@]}" -e 'drop database shop'
  dump maria databases/mariadb/shop.sql | "${sql[@]}"
  result MariaDB "$want" "$("${sql[@]}" -e "$sum")"
}
mysql_() {
  local sock="$T/mysql.sock"
  mysqld --no-defaults --initialize-insecure --datadir="$T/mysql" >"$T/mysql.log" 2>&1 || { tail "$T/mysql.log"; return 1; }
  mysqld --no-defaults --datadir="$T/mysql" --socket="$sock" --port=13307 --bind-address=127.0.0.1 --mysqlx=OFF >>"$T/mysql.log" 2>&1 & PIDS+=($!)
  local sql=(mysql --no-defaults -uroot -S "$sock" -N)
  retry "${sql[@]}" -e 'select 1' || { tail -5 "$T/mysql.log"; return 1; }
  "${sql[@]}" -e "create user cbr@'127.0.0.1' identified by '$DB_PASSWORD'; grant all on *.* to cbr@'127.0.0.1'; create database shop; use shop;
    create table t (i int primary key, b blob); set cte_max_recursion_depth=60000;
    insert into t with recursive n(i) as (select 1 union all select i+1 from n where i<50000) select i, unhex(md5(i)) from n; create procedure p() select 1;"
  local sum="select count(*), sum(crc32(b)) from shop.t; select count(*) from information_schema.routines where routine_schema='shop'" want
  want=$("${sql[@]}" -e "$sum")
  backup mysql 'type = "mysql"
host = "127.0.0.1"
port = 13307
user = "cbr"
password = "${DB_PASSWORD}"
database = "shop"' || return 1
  "${sql[@]}" -e 'drop database shop'
  dump mysql databases/mysql/shop.sql | "${sql[@]}"
  result MySQL "$want" "$("${sql[@]}" -e "$sum")"
}
mongo() {
  mkdir "$T/mongo" "$T/mongo2" "$T/import"
  mongod --dbpath "$T/mongo" --port 17017 --bind_ip 127.0.0.1 >"$T/mongo.log" 2>&1 & PIDS+=($!)
  retry mongoexport --quiet --port 17017 -d x -c x || { tail -3 "$T/mongo.log"; return 1; }
  seq 1 5000 | sed 's/.*/{"_id":&,"v":"value &"}/' >"$T/import/in.json"
  mongoimport --quiet --port 17017 -d shop -c t "$T/import/in.json"
  backup mongo 'type = "mongodb"
host = "127.0.0.1"
port = 17017' || return 1
  mongod --dbpath "$T/mongo2" --port 17018 --bind_ip 127.0.0.1 >"$T/mongo2.log" 2>&1 & PIDS+=($!)
  retry mongoexport --quiet --port 17018 -d x -c x || return 1
  dump mongo databases/mongodb/all.archive | mongorestore --quiet --port 17018 --archive
  result MongoDB "$(mongoexport --quiet --port 17017 -d shop -c t --sort '{_id:1}' | md5sum)" \
    "$(mongoexport --quiet --port 17018 -d shop -c t --sort '{_id:1}' | md5sum)"
}
redis() {
  local server cli; server=$(command -v redis-server valkey-server | head -1); cli=$(command -v redis-cli valkey-cli | head -1)
  mkdir "$T/redis" "$T/redis2"
  printf 'port 16379\nbind 127.0.0.1\ndir "%s"\nrequirepass "secret-1"\nsave ""\n' "$T/redis" >"$T/redis.conf"
  "$server" "$T/redis.conf" >"$T/redis.log" 2>&1 & PIDS+=($!)
  export REDISCLI_AUTH=secret-1
  retry "$cli" -p 16379 ping || return 1
  "$cli" -p 16379 eval 'for i=1,20000 do redis.call("set","k"..i,"value"..i) end' 0 >/dev/null
  (unset REDISCLI_AUTH; REDIS_PW=secret-1 backup redis "type = \"redis\"
port = 16379
password = \"\${REDIS_PW}\"
program = \"$cli\"") || return 1
  dump redis databases/redis/all.rdb >"$T/redis2/dump.rdb"
  "$server" --port 16380 --bind 127.0.0.1 --dir "$T/redis2" --save '' >"$T/redis2.log" 2>&1 & PIDS+=($!)
  retry "$cli" -p 16380 get k1 || { tail -5 "$T/redis2.log"; return 1; }
  result Redis "20000 value777" "$("$cli" -p 16380 dbsize) $("$cli" -p 16380 get k777)"
}
sqlite() {
  sqlite3 "$T/app.db" "pragma journal_mode=wal; create table t(i,v); with recursive n(i) as (select 1 union all select i+1 from n where i<50000) insert into t select i, hex(i*7) from n;" >/dev/null
  # Keep a connection with uncommitted data open: a plain file copy would not be safe now.
  (echo "begin; insert into t values(0,'uncommitted');"; sleep 5) | sqlite3 "$T/app.db" & PIDS+=($!)
  sleep 0.5
  backup lite "type = \"sqlite\"
path = \"$T/app.db\"" || return 1
  dump lite databases/sqlite/app.db >"$T/app2.db"
  result SQLite "ok 50000" "$(sqlite3 "$T/app2.db" 'pragma integrity_check') $(sqlite3 "$T/app2.db" 'select count(*) from t')"
}
have postgres && have initdb && { postgres || FAILED=1; }
have mariadbd && { mariadb_ || FAILED=1; }
# MariaDB may install tools with the same names.
have mysqld && mysqld --version 2>/dev/null | grep -qv MariaDB && { mysql_ || FAILED=1; }
have mongod && have mongodump && { mongo || FAILED=1; }
{ have redis-server || have valkey-server; } && { redis || FAILED=1; }
have sqlite3 && { sqlite || FAILED=1; }
exit $FAILED
