#!/usr/bin/env bash
# Shared readiness check. Call after installing the caller's cleanup trap.
wait_for_services() {
  local process=$1
  local deadline=$((SECONDS + ${STARTUP_TIMEOUT:-30}))
  local port
  for port in 18080 18090 18100 18110 18120 18130; do
    while true; do
      if ! kill -0 "$process" 2>/dev/null; then
        echo "node exited before startup completed; see $RUN_DIR/node.log" >&2
        return 1
      fi
      if [ "$SECONDS" -ge "$deadline" ]; then
        echo "node startup timed out waiting for :$port; see $RUN_DIR/node.log" >&2
        return 1
      fi
      if curl --max-time 1 --connect-timeout 1 -sf -o /dev/null "localhost:$port/health"; then
        break
      fi
      sleep 0.05
    done
  done
}
