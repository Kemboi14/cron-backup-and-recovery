#!/usr/bin/env bash
# Can everyone sign in? Against a running dashboard: every role by invitation, someone who asks for
# an account, and what must be refused. Deletes the people it made. Used in CI.
# NAME and PASSWORD are those of the first administrator; BASE is the address.
set -euo pipefail
base=${BASE:-http://127.0.0.1:8484}
secret='another test 2'

# call METHOD PATH TOKEN [JSON]: sets $code and $body
call() {
  local answer
  answer=$(curl -s -m 30 -w '\n%{http_code}' -X "$1" "$base/api/$2" -H 'X-CBR: 1' -H "Authorization: Bearer $3" ${4:+-H 'Content-Type: application/json' -d "$4"})
  code=${answer##*$'\n'} body=${answer%$'\n'*}
}
want() { [ "$code" = "$1" ] || { echo "FAILED: $2: $code instead of $1: $body"; exit 1; }; }
value() { echo "$body" | sed -n "s/.*\"$1\":\"\([^\"]*\)\".*/\1/p"; }
sign_in() { call POST login "" "{\"user\":\"$1\",\"password\":\"$2\",\"stay\":${3:-false}}"; }
join() { call POST signup "" "{\"user\":\"$1\",\"password\":\"$secret\",\"invite\":\"$2\"}"; }

sign_in "$NAME" "$PASSWORD" && want 200 "the administrator signs in"
admin=$(value token)
sign_in "$NAME" "wrong password" && want 401 "a wrong password"
call GET overview "" && want 401 "nobody signed in"

for role in viewer operator restorer admin; do
  call POST invites "$admin" "{\"role\":\"$role\"}" && want 200 "invite: $role"
  invitation=$(value code)
  join "test-$role" "$invitation" && want 200 "join: $role"
  first=$(value token)
  join "test-again" "$invitation" && want 401 "an invitation used twice"
  call POST logout "$first" && want 200 "sign out: $role"
  call GET account "$first" && want 401 "after signing out: $role"
  sign_in "test-$role" "$secret" && want 200 "sign in: $role"
  own=$(value token)
  call GET account "$own" && want 200 "account: $role"
  [ "$(value role)" = "$role" ] || { echo "FAILED: test-$role has another role: $body"; exit 1; }
  call GET users "$own" && want "$([ $role = admin ] && echo 200 || echo 403)" "people, seen as $role"
  echo "$role: invited, joined, signed out and in again"
done

call POST signup "" "{\"user\":\"test-asks\",\"password\":\"$secret\"}" && want 202 "ask for an account"
sign_in test-asks "$secret" && want 401 "before the approval"
call POST requests/test-asks "$admin" '{"role":"viewer"}' && want 200 "approve"
sign_in test-asks "$secret" && want 200 "after the approval"
echo "asked for an account, approved, signed in"

old=$(value token)
sign_in test-asks "$secret" true && want 200 "stay signed in"
new=$(value token)
call DELETE account/sessions "$new" && want 200 "sign out everywhere else"
call GET account "$old" && want 401 "the other device"
call GET account "$new" && want 200 "this device"
echo "signed out the other device"

for who in viewer operator restorer admin asks; do
  call DELETE "users/test-$who" "$admin" && want 200 "delete test-$who"
done
call GET account "$new" && want 401 "someone deleted"
echo "everyone could sign in"
