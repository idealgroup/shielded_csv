#!/usr/bin/env bash
# Kills the node (SIGKILL) while the courier is under load, restarts it, and
# checks that every file the courier held before the kill is still there,
# unchanged, that no half-written file is left, and that it serves again.
#
#   load/restart.sh          needs k6 on PATH: nix-shell -p k6
#
# Environment as load/profile.sh: GLASS, RUN_DIR, DATA.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
GLASS=${GLASS:-${CARGO_TARGET_DIR:-$(dirname "$here")/target}/release/glass}
RUN_DIR=${RUN_DIR:-$here/runs/restart-$(date +%Y%m%d-%H%M%S)}
export DATA=${DATA:-$here/runs/data}
mkdir -p "$RUN_DIR" && cd "$RUN_DIR"
cp "$here/node.toml" .
k6=(k6 run -q --no-usage-report -e MODE=steady)

start() {
  (ulimit -n 1024; exec "$GLASS" node --config node.toml) >>node.log 2>&1 &
  pid=$!
  begin=$(date +%s.%N)
  for port in 18080 18090 18100 18110 18120 18130; do
    until curl -sf -o /dev/null "localhost:$port/health"; do sleep 0.05; done
  done
  awk -v a="$begin" -v b="$(date +%s.%N)" 'BEGIN{printf "all services answering %.2f s after start\n", b-a}'
}
snapshot() { (cd courier && find . -type f ! -name '.tmp-*' -exec sha256sum {} + | sort) >"$1"; }

start
trap 'kill $pid 2>/dev/null || true' EXIT
"${k6[@]}" -e RATE=100 -e DURATION=15 "$here/courier.js" | grep -E "http_reqs|✗" || true
"${k6[@]}" -e RATE=50 -e DURATION=5 "$here/backup.js" | grep -E "http_reqs|✗" || true
snapshot before.txt
echo "held before the kill: $(wc -l <before.txt) files, $(du -sk courier | cut -f1) KiB"

"${k6[@]}" -e RATE=200 -e DURATION=20 "$here/courier.js" >kill-load.log 2>&1 &
load=$!
sleep 6
kill -9 "$pid"
echo "node killed under load ($(find courier -name '.tmp-*' | wc -l) half-written files on disk)"
wait "$load" || true
sleep 1
start
snapshot after.txt
lost=$(comm -23 before.txt after.txt | wc -l)
echo "files lost or changed: $lost; half-written files left: $(find courier -name '.tmp-*' | wc -l); files now: $(wc -l <after.txt)"
"${k6[@]}" -e RATE=50 -e DURATION=5 "$here/courier.js" | grep -E "http_req_failed|✗" || true
[ "$lost" = 0 ] || { echo "FAIL: the courier lost data" >&2; exit 1; }
echo "ok: results in $RUN_DIR"
