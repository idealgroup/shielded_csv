#!/usr/bin/env bash
# Runs a k6 script against a fresh node (memory DA) and records its memory.
#
#   load/profile.sh <script> [k6 args...]       e.g. load/profile.sh publisher -e MODE=steady -e RATE=400 -e DURATION=150
#
# Starts `glass node` from a clean run directory under heaptrack (when it is
# on PATH and PROFILER is not "none"), samples the node's RSS, CPU, threads and open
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
# SEQUENCING=validator runs load/node-validator.toml (the validator orders
# sigils into blocks, as the L2 launch runs) in place of load/node.toml (L1).
# PORT_OFFSET moves every port above (the node's, Caddy's) and the URLs k6 is
# given, to run beside a node that holds them. Linux samples /proc; macOS ps
# and lsof.
#
# Environment: GLASS (node binary, default release/glass under CARGO_TARGET_DIR or target), FLOOD
# (the flood example, default release/examples/flood there), RUN_DIR
# (default load/runs/<script>-<time>, or <script>-<time>-NN for a run started
# in the same second as another), DATA (load_data output, generated when
# missing; default load/runs/data, or data-port<PORT_OFFSET> on moved ports,
# whose origin its signatures name), PROFILER (heaptrack|none), SEQUENCING (l1|validator), PORT_OFFSET,
# LOAD_BUNDLE and LOAD_INTERVAL (sigils per block under L1, seconds between
# flushes or batch checks), LOAD_STORE_MB and LOAD_BACKUP_MB (courier caps), NOFILE (the node's fd limit, default 1024 as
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
# A run directory of its own (ready.sh), unless RUN_DIR names one.
made_run_dir=
[ -n "${RUN_DIR:-}" ] || { RUN_DIR=$(run_dir "$name"); made_run_dir=1; }
DATA=${DATA:-$(data_dir data)}
export DATA
mkdir -p "$RUN_DIR"
RUN_DIR=$(cd "$RUN_DIR" && pwd)

# Before any data is made, the offset's reservation (ready.sh), held to the
# end of the run, and then its ports: a run on these ports shares its dataset.
reserve "$RUN_DIR" || { [ -z "$made_run_dir" ] || rmdir "$RUN_DIR"; exit 1; }
ports_free "${SERVICE_PORTS[@]}" ${CADDY:+18400} || exit 1
host_line
render_config "$RUN_DIR/node.toml"
export_urls
caddy_port=$(port 18400)
if [ -n "${CADDY:-}" ]; then
  # Not sed -i, whose argument GNU and BSD sed read differently.
  sed "s|^url = \"http://127.0.0.1:$(port 18110)\"|url = \"http://127.0.0.1:$caddy_port/courier\"|" \
    "$RUN_DIR/node.toml" >"$RUN_DIR/node.toml.tmp" && mv "$RUN_DIR/node.toml.tmp" "$RUN_DIR/node.toml"
  shifts=()
  while IFS= read -r line; do shifts+=("$line"); done < <(shift_ports 18080 18090 18100 18110 18120 18130 18140)
  sed -e 's|^\tadmin .*|\tadmin off|' -e '/^import /d' \
    -e "s|^https://DEPLOY_HOST {|http://127.0.0.1:$caddy_port {\\
	bind 127.0.0.1|" \
    -e '/^\ttls {/,/^\t}/d' -e 's|127\.0\.0\.1:\(8[0-9][0-9]0\)|127.0.0.1:1\1|g' \
    "$root/deploy/Caddyfile" | sed -E "${shifts[@]}" >"$RUN_DIR/Caddyfile"
fi

mkdir -p "$DATA"
DATA=$(cd "$DATA" && pwd)
(cd "$root" && cargo run -q --release --locked -p glass-cli --example load_data -- \
  --reuse --config "$RUN_DIR/node.toml" "$DATA")

profiler=${PROFILER:-heaptrack}
command -v heaptrack >/dev/null || profiler=none
launch=("$GLASS")
[ "$profiler" = heaptrack ] && launch=(heaptrack -o "$RUN_DIR/heaptrack" "$GLASS")
cd "$RUN_DIR"
(ulimit -n "${NOFILE:-1024}"; exec "${launch[@]}" node --config node.toml) >node.log 2>&1 &
launcher=$!
cleanup() { for p in "${pid:-${launcher:-}}" "${caddy:-}" "${sampler:-}"; do [ -z "$p" ] || kill "$p" 2>/dev/null || true; done; }

wait_for_services "$launcher"
if [ -n "${CADDY:-}" ]; then
  XDG_DATA_HOME="$RUN_DIR" XDG_CONFIG_HOME="$RUN_DIR" caddy run --config Caddyfile --adapter caddyfile >caddy.log 2>&1 &
  caddy=$!
  for _ in $(seq 100); do curl -sf -o /dev/null "127.0.0.1:$caddy_port/courier/health" && break; sleep 0.1; done
  curl -sf -o /dev/null "127.0.0.1:$caddy_port/courier/health" || { echo "caddy did not start; see $RUN_DIR/caddy.log" >&2; exit 1; }
fi
# The node's own pid: heaptrack's launcher starts it as a child; without it
# the launcher's subshell execs the node. Found among the launcher's
# descendants only, not by name, since other runs' nodes share the command.
node_below() {
  local child
  for child in $(pgrep -P "$1"); do
    case $(ps -o command= -p "$child") in
      */glass\ node\ --config\ node.toml*) echo "$child"; return 0 ;;
    esac
    node_below "$child" && return 0
  done
  return 1
}
pid=$launcher
[ "$profiler" = heaptrack ] && pid=$(node_below "$launcher" || true)
[ -n "$pid" ] || { echo "node did not start; see $RUN_DIR/node.log" >&2; exit 1; }

# cpu_pct: the node's CPU time over the last interval's wall time (100 is one
# core); hwm_kb: the kernel's high-water mark, or on macOS the running max.
echo "t,rss_kb,hwm_kb,fds,threads,courier_kb,cpu_pct" >samples.csv
(
  start=$(now_s) last=$start cpu_last= hwm=0
  while kill -0 "$pid" 2>/dev/null; do
    now=$(now_s)
    read -r rss h fds threads cpu < <(proc_sample "$pid") || break
    [ -n "$rss" ] || break
    [ "$h" -gt 0 ] && hwm=$h || { [ "$rss" -gt "$hwm" ] && hwm=$rss; }
    # du fails when courier files vanish mid-walk: the last size stands.
    disk=$(du -sk courier 2>/dev/null | cut -f1) || true
    disk=${disk:-${disk_last:-0}} disk_last=$disk
    awk -v t="$now" -v s="$start" -v l="$last" -v c="$cpu" -v cl="${cpu_last:-$cpu}" \
      -v rest="$rss,$hwm,$fds,$threads,${disk:-0}" \
      'BEGIN{ printf "%d,%s,%.1f\n", t - s, rest, (t > l ? (c - cl) / (t - l) * 100 : 0) }' >>samples.csv
    last=$now cpu_last=$cpu
    sleep 1
  done
) &
sampler=$!

k6=(k6 run -q --no-usage-report)
# The flood example's services, at the moved ports; its courier is the one
# signatures name, [courier] url.
flood_urls=(--publisher "$PUBLISHER" --vrpc "$VRPC" --archive "$ARCHIVE" --validator "$VALIDATOR" --explorer "$EXPLORER"
  --courier "$(awk -F'"' '/^\[/{s=$0} s=="[courier]" && /^url = /{print $2}' node.toml)")
if [ -z "${NOSEED:-}" ] && [ "$script" = flood ]; then
  "$FLOOD" seed "${flood_urls[@]}" --first-sigil 0 --count "${SEED_SIGILS:-3000}" --data "$DATA" >seed.log 2>&1
elif [ -z "${NOSEED:-}" ] && [ "$script" != publisher ] && [ "$script" != courier ] && [ "$script" != backup ] && [ "$script" != web ]; then
  "${k6[@]}" -e SEED_SIGILS="${SEED_SIGILS:-3000}" "$here/seed.js" >seed.log 2>&1
fi
sleep 2
echo "rss at start: $(awk -F, 'NR==2{printf "%.0f MiB", $2/1024}' samples.csv)"
# Finish collecting the profile even when k6 fails, then return its status.
# grep finding no summary lines is not a load-test failure.
load_status=0
if [ "$script" = flood ]; then
  "$FLOOD" "$@" "${flood_urls[@]}" --data "$DATA" --out "$RUN_DIR/summary.json" 2>&1 | tee flood.log || load_status=$?
else
  "${k6[@]}" --summary-export="$RUN_DIR/summary.json" "$@" "$here/$script.js" | tee k6.log | { grep -E "✓|✗|http_reqs|vus_max|accepted|backlogged|cas_|backup_|hot_|refused|corrupt" || true; } || load_status=$?
fi

# In braces with stderr dropped, so the shell does not report the jobs killed.
{
  kill "$sampler" || true
  wait "$sampler" || true
  sampler=
  kill "$pid" || true # SIGTERM; under heaptrack the file is written as the node exits
  for _ in $(seq 240); do kill -0 "$pid" || break; sleep 0.5; done
  wait "$launcher" || true
} 2>/dev/null
echo
awk -F, 'NR>1{ if ($2>max) max=$2; if ($4>fd) fd=$4; if ($6>disk) disk=$6; last=$2 }
  NR>2{ if ($7>cpu) cpu=$7; sum+=$7; n++ }
  END{printf "rss peak %.0f MiB, last %.0f MiB; max open fds %d; courier dir %.0f MiB; cpu peak %.0f%%, mean %.0f%%\n",
      max/1024, last/1024, fd, disk/1024, cpu, n ? sum/n : 0}' samples.csv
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
