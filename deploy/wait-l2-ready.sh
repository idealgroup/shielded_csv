#!/usr/bin/env bash
set -euo pipefail
unit=glasscoins-node-l2
# Keep this default long enough for historical catch-up; callers do not override it.
deadline=$(( $(date +%s) + 1800 ))
initial_restarts=$(systemctl show -p NRestarts --value "$unit")
while [ "$(date +%s)" -lt "$deadline" ]; do
  if curl --max-time 2 -fs http://127.0.0.2:9290/health && curl --max-time 2 -fs http://127.0.0.2:9320/health; then
    exit 0
  fi
  status=$(systemctl show -p ExecMainStatus --value "$unit")
  restarts=$(systemctl show -p NRestarts --value "$unit")
  # Restart=always may keep a bad configuration in auto-restart indefinitely.
  if [ "$status" != 0 ] || [ "$restarts" -gt "$((initial_restarts + 2))" ] || systemctl is-failed --quiet "$unit"; then
    break
  fi
  sleep 1
done
journalctl -u "$unit" -n 20 --no-pager
exit 1
