#!/usr/bin/env bash
# Kills the node (SIGKILL) while the courier is under load, restarts it, and
# checks that every file the courier held before the kill is still there,
# unchanged, that no half-written file is left, and that it serves again.
#
#   load/restart.sh          needs k6 on PATH: nix develop
#
# Environment as load/profile.sh: SHIELDED_CSV, RUN_DIR (default load/runs/restart-<time>,
# or -NN after it for a run started in the same second), DATA, SEQUENCING, PORT_OFFSET.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
source "$here/ready.sh"
SHIELDED_CSV=${SHIELDED_CSV:-${CARGO_TARGET_DIR:-$(dirname "$here")/target}/release/shielded_csv}
made_run_dir=
[ -n "${RUN_DIR:-}" ] || { RUN_DIR=$(run_dir restart); made_run_dir=1; }
# Before any data is made, the offset's reservation (ready.sh), held to the
# end of the run, and then its ports: a run on these ports shares its dataset.
reserve "$RUN_DIR" || { [ -z "$made_run_dir" ] || rmdir "$RUN_DIR"; exit 1; }
cleanup() { kill "${pid:-}" 2>/dev/null || true; }
ports_free "${SERVICE_PORTS[@]}" || exit 1
export DATA=${DATA:-$(data_dir data)}
mkdir -p "$RUN_DIR" "$DATA"
DATA=$(cd "$DATA" && pwd)
cd "$RUN_DIR"
host_line
render_config node.toml
export_urls
# The courier's signed reads in signed.json are good for minutes: sign them now.
(cd "$(dirname "$here")" && cargo run -q --release --locked -p shielded-csv-cli --example load_data -- \
  --reuse --config "$RUN_DIR/node.toml" "$DATA")
k6=(k6 run -q --no-usage-report -e MODE=steady)

start() {
  (ulimit -n 1024; exec "$SHIELDED_CSV" node --config node.toml) >>node.log 2>&1 &
  pid=$!
  begin=$(now_s)
  wait_for_services "$pid"
  awk -v a="$begin" -v b="$(now_s)" 'BEGIN{printf "all services answering %.2f s after start\n", b-a}'
}
sha256=(sha256sum)
command -v sha256sum >/dev/null || sha256=(shasum -a 256) # macOS
snapshot() { (cd courier && find . -type f ! -name '.tmp-*' -exec "${sha256[@]}" {} + | sort) >"$1"; }

start
"${k6[@]}" -e RATE=100 -e DURATION=15 "$here/courier.js" | { grep -E "http_reqs|✗" || true; }
"${k6[@]}" -e RATE=50 -e DURATION=5 "$here/backup.js" | { grep -E "http_reqs|✗" || true; }
snapshot before.txt
echo "held before the kill: $(($(wc -l <before.txt))) files, $(du -sk courier | cut -f1) KiB"

"${k6[@]}" -e RATE=200 -e DURATION=20 "$here/courier.js" >kill-load.log 2>&1 &
load=$!
sleep 6
{ kill -9 "$pid"; wait "$pid"; } 2>/dev/null || true # braces: no "Killed" report
echo "node killed under load ($(($(find courier -name '.tmp-*' | wc -l))) half-written files on disk)"
wait "$load" || true # Request failures during the deliberate outage are expected.
sleep 1
start
snapshot after.txt
# Arithmetic, since BSD wc pads its count.
lost=$(($(comm -23 before.txt after.txt | wc -l)))
temporary=$(($(find courier -name '.tmp-*' | wc -l)))
echo "files lost or changed: $lost; half-written files left: $temporary; files now: $(($(wc -l <after.txt)))"
load_status=0
"${k6[@]}" -e RATE=50 -e DURATION=5 "$here/courier.js" | { grep -E "http_req_failed|✗" || true; } || load_status=$?
[ "$lost" -eq 0 ] || { echo "FAIL: the courier lost data" >&2; exit 1; }
[ "$temporary" -eq 0 ] || { echo "FAIL: the courier left half-written files" >&2; exit 1; }
[ "$load_status" -eq 0 ] || { echo "FAIL: post-restart load failed (k6 exit $load_status)" >&2; exit "$load_status"; }
echo "ok: results in $RUN_DIR"
