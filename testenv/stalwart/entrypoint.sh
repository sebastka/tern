#!/bin/sh
# Stalwart keeps its settings and accounts in its data store, not in a file.
# So: start it in recovery mode on a private port, load setup.json and the
# users over JMAP, then start it normally on the same (tmpfs) store.
set -eu

dir=/etc/stalwart
url=http://127.0.0.1:8081
admin=setup:setup

# Sends the JMAP request on stdin; stops on any error in the answer.
post() {
  answer=$(curl -sS --fail-with-body -u "$admin" -H "Content-Type: application/json" --data-binary @- "$url/jmap/")
  case $answer in
    *\"notCreated\"* | *\"notUpdated\"* | *\"notDestroyed\"* | *\"error\"*)
      echo "Stalwart setup failed: $answer" >&2
      exit 1
      ;;
  esac
}

STALWART_RECOVERY_MODE=1 STALWART_RECOVERY_ADMIN=$admin \
  STALWART_RECOVERY_MODE_BIND=127.0.0.1 STALWART_RECOVERY_MODE_PORT=8081 \
  STALWART_RECOVERY_MODE_LOG_LEVEL=warn \
  stalwart --config "$dir/config.json" &
pid=$!
until curl -sf -o /dev/null "$url/healthz/live"; do
  kill -0 "$pid"
  sleep 0.1
done

# Allow the password "pass". A request keeps the settings it started with, so
# this one has to come before the one that creates the users.
post <<"JSON"
{"using": ["urn:ietf:params:jmap:core", "urn:stalwart:jmap"], "methodCalls": [
  ["x:Authentication/set", {"update": {"singleton": {"minPasswordLength": 1, "minPasswordStrength": "zero"}}}, "0"],
  ["x:Action/set", {"create": {"reload": {"@type": "ReloadSettings"}}}, "1"]
]}
JSON

# jmap1@example.org, jmap2@example.org...: "#dom" is the domain setup.json creates.
users=
i=1
while [ "$i" -le "${JMAP_USERS:-32}" ]; do
  users="$users${users:+,}\"u$i\":{\"@type\":\"User\",\"name\":\"jmap$i\",\"domainId\":\"#dom\",\"credentials\":{\"0\":{\"@type\":\"Password\",\"secret\":\"pass\"}}}"
  i=$((i + 1))
done
sed "s/\"@USERS@\": {}/$users/" "$dir/setup.json" > /var/lib/stalwart/setup.json
post < /var/lib/stalwart/setup.json

kill "$pid"
wait "$pid" || true
exec stalwart --config "$dir/config.json"
