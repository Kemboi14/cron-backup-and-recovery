#!/bin/sh
set -e
umask 077
mkdir -p /etc/cbr
chmod 700 /etc/cbr
# The first time: settings with an access token, so that the app can manage cbr.
if [ ! -e /etc/cbr/cbr.toml ]; then
  CBR_STATE_DIR=/var/lib/cbr /usr/bin/cbr -c /etc/cbr/cbr.toml setup >/dev/null
fi
if grep -qs /usr/local/bin/cbr /etc/systemd/system/cbr.service; then
  echo "An older cbr from install-linux.sh is still used. To switch to this one:"
  echo "  sudo rm /etc/systemd/system/cbr.service /usr/local/bin/cbr && sudo systemctl daemon-reload && sudo systemctl restart cbr"
fi
if [ -d /run/systemd/system ]; then
  systemctl daemon-reload
  systemctl enable cbr.service
  systemctl restart --no-block cbr.service
fi
echo "cbr runs as a service. Open the app 'Backup and Recovery' (package cbr-desktop) and set a password."
echo "Without the app: sudo cbr user password, then http://127.0.0.1:8484"
