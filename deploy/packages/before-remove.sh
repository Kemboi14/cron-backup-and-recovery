#!/bin/sh
# deb says "remove", rpm 0; both also call this for upgrades, with other words. Arch gives a version.
case "${1:-}" in
  upgrade | 1) exit 0 ;;
esac
if [ -d /run/systemd/system ]; then systemctl disable --now cbr.service || true; fi
