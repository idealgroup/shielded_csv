#!/usr/bin/env bash
# Runs a k6 script against a fresh node (memory DA) and records its memory.
#
#   load/profile.sh <script> [k6 args...]       e.g. load/profile.sh publisher -e MODE=steady -e RATE=400 -e DURATION=150
#
# Starts `glass node` from a clean run directory under heaptrack (when it is
# on PATH and PROFILER is not "none"), samples the node's RSS, threads and open
# fds every second into samples.csv, seeds the chain the read-service scripts
# need, runs the script with --summary-export, stops the node and prints the
# RSS summary and heaptrack's top allocation sites. Needs k6 (and heaptrack, jq
# for the extras): k6 is in the dev shell (nix develop); nix-shell -p heaptrack jq
#
#   load/profile.sh flood <scenario> [flood args...]   e.g. load/profile.sh flood store-fill --conns 32
#
# runs the `flood` example instead of k6 (no k6 needed): it seeds the chain
# itself and writes its table to summary.json (see load/README.md, Floods).
#
# CADDY=1 also puts Caddy in front of the node on http://127.0.0.1:18400, its
# Caddyfile rendered from deploy/Caddyfile (the same paths and server
# settings, plain HTTP, ports 18xxx), with the courier's url there; pass the
# flood example `--base http://127.0.0.1:18400` to go through it.
#
# Environment: GLASS (node binary, default release/glass under CARGO_TARGET_DIR or target), FLOOD
# (the flood example, default release/examples/flood there), RUN_DIR
# (default load/runs/<script>-<time>), DATA (load_data output, generated when
# missing), PROFILER (heaptrack|none), LOAD_BUNDLE and LOAD_INTERVAL (sigils per
# block, seconds between flushes), LOAD_STORE_MB and LOAD_BACKUP_MB (courier caps), NOFILE (the node's fd limit, default 1024 as
# under systemd), NOSEED=1 (skip seeding), SEED_SIGILS.
set -euo pipefail
script=${1:?usage: load/profile.sh <script> [k6 args...]}
shift
here=$(cd "$(dirname "$0")" && pwd)
source "$here/ready.sh"
root=$(dirname "$here")
GLASS=${GLASS:-${CARGO_TARGET_DIR:-$root/target}/release/glass}
FLOOD=${FLOOD:-${CARGO_TARGET_DIR:-$root/target}/release/examples/flood}
name=$script
[ "$script" = flood ] && name=flood-${1:-}
RUN_DIR=${RUN_DIR:-$here/runs/$name-$(date +%Y%m%d-%H%M%S)}
DATA=${DATA:-$here/runs/data}
export DATA
mkdir -p "$RUN_DIR"
RUN_DIR=$(cd "$RUN_DIR" && pwd)

sed -e "s/^bundle = .*/bundle = ${LOAD_BUNDLE:-1000}/" -e "s/^interval = .*/interval = ${LOAD_INTERVAL:-1}/" \
  -e "s/^store_cap_mb = .*/store_cap_mb = ${LOAD_STORE_MB:-1024}/" -e "s/^backup_cap_mb = .*/backup_cap_mb = ${LOAD_BACKUP_MB:-256}/" \
  "$here/node.toml" >"$RUN_DIR/node.toml"
if [ -n "${CADDY:-}" ]; then
  sed -i 's|^url = "http://127.0.0.1:18110"|url = "http://127.0.0.1:18400/courier"|' "$RUN_DIR/node.toml"
  sed -e 's|^\tadmin .*|\tadmin off|' -e '/^import /d' \
    -e 's|^https://DEPLOY_HOST {|http://127.0.0.1:18400 {\n\tbind 127.0.0.1|' \
    -e '/^\ttls {/,/^\t}/d' -e 's|127\.0\.0\.1:\(8[0-9][0-9]0\)|127.0.0.1:1\1|g' \
    "$root/deploy/Caddyfile" >"$RUN_DIR/Caddyfile"
fi

mkdir -p "$DATA"
DATA=$(cd "$DATA" && pwd)
(cd "$root" && cargo run -q --release --locked -p glass-cli --example load_data -- \
  --reuse --config "$RUN_DIR/node.toml" "$DATA")

profiler=${PROFILER:-heaptrack}
command -v heaptrack >/dev/null || profiler=none
launch=("$GLASS")
[ "$profiler" = heaptrack ] && launch=(heaptrack -o "$RUN_DIR/heaptrack" "$GLASS")
if curl -sf -o /dev/null localhost:18080/health; then
  echo "something already answers on :18080; stop that node first" >&2
  exit 1
fi
cd "$RUN_DIR"
(ulimit -n "${NOFILE:-1024}"; exec "${launch[@]}" node --config node.toml) >node.log 2>&1 &
launcher=$!
trap 'kill "${pid:-$launcher}" 2>/dev/null || true; [ -n "${sampler:-}" ] && kill "$sampler" 2>/dev/null || true' EXIT

wait_for_services "$launcher"
if [ -n "${CADDY:-}" ]; then
  XDG_DATA_HOME="$RUN_DIR" XDG_CONFIG_HOME="$RUN_DIR" caddy run --config Caddyfile --adapter caddyfile >caddy.log 2>&1 &
  caddy=$!
  trap 'kill "${pid:-$launcher}" "$caddy" 2>/dev/null || true; [ -n "${sampler:-}" ] && kill "$sampler" 2>/dev/null || true' EXIT
  for _ in $(seq 100); do curl -sf -o /dev/null 127.0.0.1:18400/courier/health && break; sleep 0.1; done
  curl -sf -o /dev/null 127.0.0.1:18400/courier/health || { echo "caddy did not start; see $RUN_DIR/caddy.log" >&2; exit 1; }
fi
# The node's own pid: heaptrack's launcher starts it as a child.
pid=$(pgrep -n -f "^[^ ]*/glass node --config node.toml" || true)
[ -n "$pid" ] || { echo "node did not start; see $RUN_DIR/node.log" >&2; exit 1; }

echo "t,rss_kb,hwm_kb,fds,threads,courier_kb" >samples.csv
(
  start=$(date +%s)
  while kill -0 "$pid" 2>/dev/null; do
    awk -v t=$(( $(date +%s) - start )) -v fds="$(ls /proc/$pid/fd 2>/dev/null | wc -l)" \
        -v disk="$(du -sk courier 2>/dev/null | cut -f1)" \
        '/VmRSS/{r=$2} /VmHWM/{h=$2} /Threads/{n=$2} END{print t","r","h","fds","n","disk+0}' "/proc/$pid/status" >>samples.csv
    sleep 1
  done
) &
sampler=$!

k6=(k6 run -q --no-usage-report)
if [ -z "${NOSEED:-}" ] && [ "$script" = flood ]; then
  "$FLOOD" seed --first-sigil 0 --count "${SEED_SIGILS:-3000}" --data "$DATA" >seed.log 2>&1
elif [ -z "${NOSEED:-}" ] && [ "$script" != publisher ] && [ "$script" != courier ] && [ "$script" != backup ] && [ "$script" != web ]; then
  "${k6[@]}" -e SEED_SIGILS="${SEED_SIGILS:-3000}" "$here/seed.js" >seed.log 2>&1
fi
sleep 2
echo "rss at start: $(awk -F, 'NR==2{printf "%.0f MiB", $2/1024}' samples.csv)"
# Finish collecting the profile even when k6 fails, then return its status.
# grep finding no summary lines is not a load-test failure.
load_status=0
if [ "$script" = flood ]; then
  "$FLOOD" "$@" --data "$DATA" --out "$RUN_DIR/summary.json" 2>&1 | tee flood.log || load_status=$?
else
  "${k6[@]}" --summary-export="$RUN_DIR/summary.json" "$@" "$here/$script.js" | tee k6.log | { grep -E "✓|✗|http_reqs|vus_max|accepted|backlogged|cas_|backup_|hot_|refused|corrupt" || true; } || load_status=$?
fi

kill "$sampler" 2>/dev/null || true
sampler=
kill "$pid" 2>/dev/null || true # SIGTERM; under heaptrack the file is written as the node exits
for _ in $(seq 240); do kill -0 "$pid" 2>/dev/null || break; sleep 0.5; done
wait "$launcher" 2>/dev/null || true
echo
awk -F, 'NR>1{ if ($2>max) max=$2; if ($4>fd) fd=$4; if ($6>disk) disk=$6; last=$2 }
  END{printf "rss peak %.0f MiB, last %.0f MiB; max open fds %d; courier dir %.0f MiB\n", max/1024, last/1024, fd, disk/1024}' samples.csv
if command -v jq >/dev/null && [ -f summary.json ]; then
  jq -r '.metrics | if .accepted then "accepted sigils: \(.accepted.count), backlogged (429): \(.backlogged.count // 0)" else empty end' summary.json
fi
for f in "$RUN_DIR"/heaptrack*.zst "$RUN_DIR"/heaptrack*.gz; do
  [ -f "$f" ] || continue
  # Bytes live at the heap's peak, by allocation site (innermost frames first).
  heaptrack_print -t 0 -p 0 -a 0 -T 0 --flamegraph-cost-type peak -F stacks.txt "$f" | grep -E "peak (heap|RSS)" || true
  awk '{ n = $NF; sub(/ [0-9]+$/, ""); k = split($0, a, ";"); s = "";
         for (i = k; i > 0 && i > k - 6; i--) s = s (s == "" ? "" : " < ") substr(a[i], 1, 90);
         printf "%8.1f MiB  %s\n", n / 1048576, s }' stacks.txt | sort -rn | head -8 | tee heaptrack-peak.txt
done
echo "results in $RUN_DIR"
exit "$load_status"
