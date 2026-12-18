#!/usr/bin/env bash
# The attack suite: every flood scenario against a fresh node behind Caddy
# (load/profile.sh with CADDY=1), the attackers from SOURCE_IPS source
# addresses (default 1: one attacking IP) and the legitimate canary from its
# own. A scenario passes when the canary stays within its thresholds; the
# suite prints a table and fails if any scenario does.
#
#   load/attacks.sh                     every scenario, one attacking IP
#   load/attacks.sh mailbox-spam idle   only these
#   SOURCE_IPS=50 load/attacks.sh       many attacking IPs: what per-IP limits cannot stop
#
# Environment: DURATION (seconds per attack, default 30; the connection
# attacks run 45 to outlast the header timeout), SOURCE_IPS, and those of
# load/profile.sh. Needs the release `shielded_csv` and the flood example built
# (load/README.md) and the dev shell (caddy).
set -uo pipefail
here=$(cd "$(dirname "$0")" && pwd)
source "$here/ready.sh"
duration=${DURATION:-30}

# scenario and its extra flood arguments
declare -A extra=(
  [idle]="--conns 1100 --duration 45"
  [slowloris]="--conns 1100 --duration 45"
  [slow-body]="--conns 1100 --duration 45"
  [mailbox-spam]="--conns 64"
  [store-fill]="--conns 32"
  [backup-fill]="--conns 16"
  [list-amplify]="--conns 64"
  [auth-junk]="--conns 64"
  [tx-junk]="--conns 32"
  [tx-bad-sig]="--conns 64"
  [tx-queue]="--conns 64"
  [proof-flood]="--conns 64"
  [explorer-flood]="--conns 64"
)
order=(idle slowloris slow-body mailbox-spam store-fill backup-fill list-amplify auth-junk tx-junk tx-bad-sig tx-queue proof-flood explorer-flood)
[ $# -gt 0 ] && order=("$@")

results=()
failed=0
for scenario in "${order[@]}"; do
  [ -n "${extra[$scenario]+x}" ] || { echo "unknown scenario $scenario" >&2; exit 2; }
  echo "=== $scenario" >&2
  # A run directory of its own (ready.sh), its log beside it.
  dir=$(run_dir "attack-$scenario") || exit 1
  # shellcheck disable=SC2046,SC2086 # the extra arguments are words
  RUN_DIR=$dir CADDY=1 PROFILER=${PROFILER:-none} LOAD_STORE_MB=${LOAD_STORE_MB:-256} LOAD_BACKUP_MB=${LOAD_BACKUP_MB:-64} \
    "$here/profile.sh" flood "$scenario" --base "http://127.0.0.1:$((18400 + ${PORT_OFFSET:-0}))" --source-ips "${SOURCE_IPS:-1}" \
    $([[ ${extra[$scenario]} == *--duration* ]] || echo --duration "$duration") ${extra[$scenario]} >"$dir.log" 2>&1
  status=$?
  # The canary routes that degraded, from the run's table.
  worst=$(grep -E "^canary .*DEGRADED" "$dir/flood.log" 2>/dev/null | awk '{print $2" "$3}' | sort -u | paste -sd, -)
  if [ "$status" -eq 0 ]; then
    results+=("$(printf '%-16s PASS' "$scenario")")
  else
    failed=1
    results+=("$(printf '%-16s FAIL  %s' "$scenario" "${worst:-see $dir.log}")")
  fi
done

echo
echo "attacks from ${SOURCE_IPS:-1} source address(es), ${duration} s each:"
printf '%s\n' "${results[@]}"
exit "$failed"
