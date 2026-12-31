#!/usr/bin/env bash
# After installing the packages or running the setup program: can people sign in, and does the app
# open? Used in CI. NAME and PASSWORD are those of the first administrator. The arguments start the
# app; without any, only the sign-in is tried.
set -euo pipefail
base=http://127.0.0.1:8484
for _ in $(seq 60); do curl -sf "$base/healthz" >/dev/null && break; sleep 1; done
[ "$(curl -s -o /dev/null -w '%{http_code}' "$base/api/overview")" = 401 ] || { echo "open without a sign-in"; exit 1; }
answer=$(curl -sf "$base/api/login" -H 'X-CBR: 1' -H 'Content-Type: application/json' -d "{\"user\":\"$NAME\",\"password\":\"$PASSWORD\"}")
token=$(echo "$answer" | sed 's/.*"token":"\([0-9a-f]*\)".*/\1/')
overview=$(curl -sf "$base/api/overview" -H "Authorization: Bearer $token")
echo "$overview" | grep -q '"manage":true' || { echo "cannot manage: $overview"; exit 1; }
echo "signed in as $NAME"
if curl -sf "$base/api/login" | grep -q '"alone":true'; then
  curl -sf "$base/api/login" -H 'X-CBR: 1' -H 'Content-Type: application/json' -d "{\"password\":\"$PASSWORD\"}" | grep -q '"token"' || { echo "the password alone is not enough"; exit 1; }
  echo "signed in with the password alone"
fi
[ $# -gt 0 ] || exit 0
"$@" &
app=$!
sleep 10
kill -0 $app || { echo "the app did not stay open"; exit 1; }
echo "the app is open"
kill $app
