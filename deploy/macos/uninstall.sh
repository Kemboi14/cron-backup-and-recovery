#!/bin/sh
# Remove cbr from this Mac: sudo /Library/cbr/uninstall.sh
# Settings, history and backups stay.
set -eu
[ "$(id -u)" = 0 ] || { echo "run this with sudo" >&2; exit 1; }
launchctl bootout system/io.github.kemboi14.cbr 2>/dev/null || true
if [ -L /usr/local/bin/cbr ]; then rm -f /usr/local/bin/cbr; fi
rm -rf "/Applications/Backup and Recovery.app" /Library/LaunchDaemons/io.github.kemboi14.cbr.plist /Library/cbr
pkgutil --forget io.github.kemboi14.cbr >/dev/null 2>&1 || true
echo "removed; settings are still in /etc/cbr and history in /var/lib/cbr"
