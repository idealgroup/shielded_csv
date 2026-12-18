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
# FAUCET=1 also runs `glass faucet` beside the node (public API :18140,
# welcomes :18141), funded by the genesis deposit as deployments are, its
# sign-in campaign starting today with GitHub's endpoints pointed at
# load/oauth-mock.mjs (:18150, needs node); then makes faucet.js's data with
# the faucet_data example into the run directory, samples the faucet beside
# the node, and after k6 waits for each welcome it accepted (and redeem
# paid), which k6 logs to console.log, to reach its recipient's mailbox.
# It runs under validator sequencing: with SEQUENCING unset it takes
# validator, and SEQUENCING=l1 is refused. Under L1 sequencing block 1, which
# pays the faucet, is the first DA block the node scans, and the memory DA
# mines one only when a sigil is published: the faucet, which serves once it
# has credited block 1, would wait for it.
#
# WEB=1 also runs the web app's server (web/server.js, `npm ci` in web/
# first) on :18300 with TRUST_PROXY=loopback, a fixed CAPTCHA_HMAC_KEY and,
# with FAUCET=1, FAUCET_WELCOME_URL at the faucet's welcome listener. It
# serves a copy of WEB_DIST (default web/dist, a built app) from the run
# directory, and profile.sh then sets WEB to its URL for k6. The spike script
# (load/spike.js) wants FAUCET=1 WEB=1, and its own dataset (DATA default
# load/runs/data-spike, with LOAD_FILL_KEYS fill keys, default 64,000, and
# LOAD_SIGILS sigils, default 100,000).
# WEB_NOFILE and FAUCET_NOFILE are the web server's and the faucet's fd
# limits (default 1024, as their units give).
# Its challenges keep the deployed Argon2id memory, so making one costs the
# server what it will at launch, but CAPTCHA_COUNTER (default 1/32) makes
# their counters 0 or 1: load/solver.mjs (:18310, SOLVER_THREADS, default 4,
# also started) then answers them for k6 in one or two derivations, and
# spike.js waits the device's solving time itself. With PROOFS=1, load_data
# also signs SPIKE_PROOFS (8,000) stand-in proofs of PROOF_BYTES for spike.js.
#
# With CADDY=1 and a k6 script, k6 goes through Caddy: the node's services,
# the faucet (/faucet) and the web app (/, deploy/Caddyfile's :3000) at
# :18400. Seeding and POST /create go direct (CREATE_URL): on one host,
# through Caddy, every request is one address to the node's and the web
# server's per-address limits.
#
# Environment: GLASS (node binary, default release/glass under CARGO_TARGET_DIR or target), FLOOD
# (the flood example, default release/examples/flood there), RUN_DIR
# (default load/runs/<script>-<time>, or <script>-<time>-NN for a run started
# in the same second as another), DATA (load_data output, generated when
# missing; default load/runs/data, or data-port<PORT_OFFSET> on moved ports,
# whose origin its signatures name), PROFILER (heaptrack|none), SEQUENCING (l1|validator, default l1,
# validator with FAUCET=1), PORT_OFFSET,
# LOAD_BUNDLE and LOAD_INTERVAL (sigils per block under L1, seconds between
# flushes or batch checks), LOAD_STORE_MB and LOAD_BACKUP_MB (courier caps), NOFILE (the node's fd limit, default 1024 as
# under systemd), NOSEED=1 (skip seeding), SEED_SIGILS, FAUCET=1, FAUCET_WELCOMES,
# FAUCET_SIGNINS, FAUCET_REDEEMS (faucet_data's rows), FAUCET_DRAIN (seconds to
# wait for every accepted welcome's and paid redeem's recipient to be
# delivered to, default 300; the run fails if one is not).
set -euo pipefail
script=${1:?usage: load/profile.sh <script> [k6 args...]}
shift
here=$(cd "$(dirname "$0")" && pwd)
source "$here/ready.sh"
root=$(dirname "$here")
GLASS=${GLASS:-${CARGO_TARGET_DIR:-$root/target}/release/glass}
FLOOD=${FLOOD:-${CARGO_TARGET_DIR:-$root/target}/release/examples/flood}
# Faucet runs need validator sequencing (above), checked before any data is made.
if [ -n "${FAUCET:-}" ]; then
  case ${SEQUENCING:-} in
    '') SEQUENCING=validator; echo "FAUCET=1: running under validator sequencing (SEQUENCING=validator)" ;;
    l1) echo "FAUCET=1 needs SEQUENCING=validator, not l1: under L1 sequencing the memory DA mines block 1, which pays the faucet, only once a sigil is published, so the faucet would never start" >&2; exit 1 ;;
  esac
  export SEQUENCING
fi
name=$script
[ "$script" = flood ] && name=flood-${1:-}
# A run directory of its own (ready.sh), unless RUN_DIR names one.
made_run_dir=
[ -n "${RUN_DIR:-}" ] || { RUN_DIR=$(run_dir "$name"); made_run_dir=1; }
# The spike takes a 4 KiB first backup upload per wallet, every fourth fill
# key: a dataset of its own, so the others' is not regenerated.
data_args=("${LOAD_SIGILS:-100000}" "${LOAD_CAS_KEYS:-64}" "${LOAD_CAS_STEPS:-1000}" "${LOAD_FILL_KEYS:-1200}")
if [ "$script" = spike ]; then
  DATA=${DATA:-$(data_dir data-spike)}
  data_args[3]="${LOAD_FILL_KEYS:-64000}"
  [ -z "${PROOFS:-}" ] || data_args+=(--proofs "${SPIKE_PROOFS:-8000}" --proof-bytes "${PROOF_BYTES:=204800}")
  export PROOF_BYTES
fi
DATA=${DATA:-$(data_dir data)}
export DATA
mkdir -p "$RUN_DIR"
RUN_DIR=$(cd "$RUN_DIR" && pwd)

# Before any data is made, the offset's reservation (ready.sh), held to the
# end of the run, and then its ports: a run on these ports shares its dataset.
reserve "$RUN_DIR" || { [ -z "$made_run_dir" ] || rmdir "$RUN_DIR"; exit 1; }
fixture_ports=()
[ "$script" != spike ] || fixture_ports=(18320)
ports_free "${SERVICE_PORTS[@]}" ${fixture_ports[@]+"${fixture_ports[@]}"} ${CADDY:+18400} ${FAUCET:+18140 18141 18150} ${WEB:+18300 18310} || exit 1
host_line
[ ! -e "$RUN_DIR/validator.key" ] && [ ! -e "$RUN_DIR/validator.key.used" ] && [ ! -e "$RUN_DIR/validator" ] ||
  { echo "use a fresh RUN_DIR for the test signer" >&2; exit 1; }
render_config "$RUN_DIR/node.toml"
# Fresh memory-DA runs have no previous signer. Never clone or rewind a
# validator with used leaves when switching the workload or genesis.
if grep -qx 'service_key = "VALIDATOR_SERVICE_KEY"' "$RUN_DIR/node.toml"; then
  (
    set +x
    umask 077
    cd "$RUN_DIR"
    seed=$(openssl rand -hex 32)
    service=$(GLASS_SERVICE_SEED="$seed" "$GLASS" node keygen --out validator.key --leaves 0 65536 --data-dir validator)
    pattern='^service_key = "[0-9a-f]{98}"$'
    [[ "$service" =~ $pattern ]] || exit 1
    sed "s/^service_key = .*/$service/" node.toml >node.toml.tmp
    mv node.toml.tmp node.toml
  )
fi
if [ -n "${LOAD_MORPS_KEYS:-}" ]; then
  family=$("$GLASS" morps key "$LOAD_MORPS_KEYS")
  [[ "$family" =~ ^[0-9a-f]{64}$ ]] || exit 1
  cp "$LOAD_MORPS_KEYS" "$RUN_DIR/morps-keys.bin"
  {
    printf 'morps_key = "%s"\nmorps_keys = "morps-keys.bin"\n' "$family"
    cat "$RUN_DIR/node.toml"
  } >"$RUN_DIR/node.toml.tmp"
  mv "$RUN_DIR/node.toml.tmp" "$RUN_DIR/node.toml"
fi
export_urls
caddy_port=$(port 18400)
if [ -n "${CADDY:-}" ]; then
  # Not sed -i, whose argument GNU and BSD sed read differently.
  sed "s|^url = \"http://127.0.0.1:$(port 18110)\"|url = \"http://127.0.0.1:$caddy_port/courier\"|" \
    "$RUN_DIR/node.toml" >"$RUN_DIR/node.toml.tmp" && mv "$RUN_DIR/node.toml.tmp" "$RUN_DIR/node.toml"
  shifts=()
  while IFS= read -r line; do shifts+=("$line"); done < <(shift_ports 18080 18090 18100 18110 18120 18130 18140 18300)
  sed -e 's|^\tadmin .*|\tadmin off|' -e '/^import /d' \
    -e "s|^https://DEPLOY_HOST {|http://127.0.0.1:$caddy_port {\\
	bind 127.0.0.1|" \
    -e '/^\ttls {/,/^\t}/d' -e 's|127\.0\.0\.1:\(8[0-9][0-9]0\)|127.0.0.1:1\1|g' -e 's|127\.0\.0\.1:3000|127.0.0.1:18300|g' \
    "$root/deploy/Caddyfile" | sed -E "${shifts[@]}" >"$RUN_DIR/Caddyfile"
fi
if [ -n "${FAUCET:-}" ]; then
  export FAUCET_URL=http://127.0.0.1:$(port 18140) WELCOME_URL=http://127.0.0.1:$(port 18141) FAUCET_DATA=$RUN_DIR
  oauth=http://127.0.0.1:$(port 18150)
  case ${FAUCET_LOCAL_DELIVERY:-true} in
    true|false) ;;
    *) echo "FAUCET_LOCAL_DELIVERY must be true or false" >&2; exit 1 ;;
  esac
  # As deploy/glass_coins.toml's, with a campaign from today (UTC) and no
  # enrolment limits; its requests name the node's courier.
  cat >>"$RUN_DIR/node.toml" <<TOML

[faucet]
local_delivery = ${FAUCET_LOCAL_DELIVERY:-true}
addr = "127.0.0.1:$(port 18140)"
url = "$FAUCET_URL"
app = "http://127.0.0.1:$(port 18300)/"
data_dir = "faucet"
courier = "$(awk -F'"' '/^\[/{s=$0} s=="[courier]" && /^url = /{print $2}' "$RUN_DIR/node.toml")"
welcome_addr = "127.0.0.1:$(port 18141)"
welcome_amount = 2
amount = 100
campaign_start = "$(date -u +%Y-%m-%d)"
campaign_days = 14

[faucet.github]
client_id = "load"
client_secret = "load-secret"
auth_url = "$oauth/authorize"
token_url = "$oauth/token"
userinfo_url = "$oauth/user"
TOML
  # The faucet's wallet first, then the deposit to it, as a deployment's
  # first start: block 1 pays it, and the faucet credits that.
  address=$(cd "$RUN_DIR" && "$GLASS" faucet --config node.toml address)
  printf '\n[genesis_deposit]\nrecipient = "%s"\namount = 2100000000000000\n' "$address" >>"$RUN_DIR/node.toml"
fi

mkdir -p "$DATA"
DATA=$(cd "$DATA" && pwd)
(cd "$root" && cargo run -q --release --locked -p glass-cli --example load_data -- \
  --reuse --config "$RUN_DIR/node.toml" "$DATA" ${data_args[@]+"${data_args[@]}"})

profiler=${PROFILER:-heaptrack}
command -v heaptrack >/dev/null || profiler=none
launch=("$GLASS")
[ "$profiler" = heaptrack ] && launch=(heaptrack -o "$RUN_DIR/heaptrack" "$GLASS")
cd "$RUN_DIR"
(ulimit -n "${NOFILE:-1024}"; exec "${launch[@]}" node --config node.toml) >node.log 2>&1 &
launcher=$!
cleanup() { for p in "${pid:-${launcher:-}}" "${caddy:-}" "${faucet:-}" "${mock:-}" "${web:-}" "${solver:-}" "${sampler:-}" "${fixtures:-}"; do [ -z "$p" ] || kill "$p" 2>/dev/null || true; done; }

wait_for_services "$launcher"
if [ -n "${CADDY:-}" ]; then
  XDG_DATA_HOME="$RUN_DIR" XDG_CONFIG_HOME="$RUN_DIR" caddy run --config Caddyfile --adapter caddyfile >caddy.log 2>&1 &
  caddy=$!
  for _ in $(seq 100); do curl -sf -o /dev/null "127.0.0.1:$caddy_port/courier/health" && break; sleep 0.1; done
  curl -sf -o /dev/null "127.0.0.1:$caddy_port/courier/health" || { echo "caddy did not start; see $RUN_DIR/caddy.log" >&2; exit 1; }
fi
if [ -n "${FAUCET:-}" ]; then
  node "$here/oauth-mock.mjs" "$(port 18150)" load-secret >oauth.log 2>&1 &
  mock=$!
  # Each line timed, for the welcomes' pace after the run.
  # The faucet's and web server's units set no LimitNOFILE: systemd's 1024
  # (FAUCET_NOFILE and WEB_NOFILE move them).
  (ulimit -n "${FAUCET_NOFILE:-1024}"; exec "$GLASS" faucet --config node.toml) > >(perl -MTime::HiRes=time -ne '$|=1; printf "%.3f %s", time, $_' >faucet.log) 2>&1 &
  faucet=$!
  # It serves once it has credited the deposit block 1 pays.
  deadline=$((SECONDS + ${STARTUP_TIMEOUT:-30} * 2))
  until curl -sf -o /dev/null "$FAUCET_URL/health" && curl -sf -o /dev/null "$oauth/health"; do
    kill -0 "$faucet" 2>/dev/null && [ "$SECONDS" -lt "$deadline" ] || { echo "the faucet did not start; see $RUN_DIR/faucet.log" >&2; exit 1; }
    sleep 0.2
  done
  echo "faucet: balance $(curl -sf "$FAUCET_URL/status" | jq -r .balance)"
  # faucet.js's default ramp: 6 levels of LEVEL_STRIDE (15,000) welcomes,
  # one in 10 signing in. The spike's default ramp takes 15,505 and signs no
  # one in.
  welcomes=90000 signins=9000 redeems=200
  [ "$script" != spike ] || welcomes=20000 signins=0 redeems=0
  (cd "$root" && cargo run -q --release --locked -p glass-cli --example faucet_data -- --config "$RUN_DIR/node.toml" \
    --faucet "$FAUCET_URL" --welcomes "${FAUCET_WELCOMES:-$welcomes}" --signins "${FAUCET_SIGNINS:-$signins}" \
    --redeems "${FAUCET_REDEEMS:-$redeems}" "$RUN_DIR")
fi
if [ -n "${WEB:-}" ]; then
  dist=${WEB_DIST:-$root/web/dist}
  [ -f "$dist/index.html" ] || { echo "no built app at $dist: set WEB_DIST, or build it (web/README.md: scripts/build-wasm.sh web/client/pkg, then npm ci and npm run build in web/)" >&2; exit 1; }
  [ -d "$root/web/node_modules/altcha-lib" ] || { echo "web/ has no node_modules: npm ci in web/" >&2; exit 1; }
  # server.js serves ./dist and keeps metrics.json in its working directory.
  mkdir -p web && cp -R "$dist" web/dist
  export WEB=http://127.0.0.1:$(port 18300) SOLVER=http://127.0.0.1:$(port 18310)
  echo "web: CAPTCHA_COUNTER=${CAPTCHA_COUNTER:=0.03125}, solver threads ${SOLVER_THREADS:=4}"
  (cd web && ulimit -n "${WEB_NOFILE:-1024}" && PORT=$(port 18300) HOST=127.0.0.1 TRUST_PROXY=loopback CAPTCHA_HMAC_KEY=load-test-captcha-key \
    CAPTCHA_COUNTER=$CAPTCHA_COUNTER FAUCET_WELCOME_URL=${WELCOME_URL:+$WELCOME_URL/welcome} exec node "$root/web/server.js") >web.log 2>&1 &
  web=$!
  node "$here/solver.mjs" "$(port 18310)" "$SOLVER_THREADS" >solver.log 2>&1 &
  solver=$!
  deadline=$((SECONDS + ${STARTUP_TIMEOUT:-30}))
  until curl -sf -o /dev/null "$WEB/welcome-retry" && curl -sf -o /dev/null "$SOLVER/health"; do
    kill -0 "$web" 2>/dev/null && kill -0 "$solver" 2>/dev/null && [ "$SECONDS" -lt "$deadline" ] \
      || { echo "the web server or solver did not start; see $RUN_DIR/web.log, solver.log" >&2; exit 1; }
    sleep 0.2
  done
fi
# The script's URLs through Caddy; seeding goes direct, since through Caddy
# every request is one caller to the node's per-caller limits.
via_caddy=()
if [ -n "${CADDY:-}" ] && [ "$script" != flood ]; then
  caddy_url=http://127.0.0.1:$caddy_port
  via_caddy=(-e "PUBLISHER=$caddy_url/publisher" -e "VRPC=$caddy_url/vrpc" -e "ARCHIVE=$caddy_url/archive"
    -e "COURIER=$caddy_url/courier" -e "VALIDATOR=$caddy_url/validator" -e "EXPLORER=$caddy_url/explorer-api")
  [ -z "${FAUCET:-}" ] || via_caddy+=(-e "FAUCET_URL=$caddy_url/faucet")
  [ -z "${WEB:-}" ] || via_caddy+=(-e "CREATE_URL=$WEB" -e "WEB=$caddy_url")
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
# Then <name>_rss_kb,<name>_cpu_pct,<name>_fds of the faucet (FAUCET=1), the
# web server (WEB=1) and k6, all sharing the host: 0 while one is not running.
extras=(k6)
[ -z "${solver:-}" ] || extras=(solver "${extras[@]}")
[ -z "${web:-}" ] || extras=(web "${extras[@]}")
[ -z "${faucet:-}" ] || extras=(faucet "${extras[@]}")
header="t,rss_kb,hwm_kb,fds,threads,courier_kb,cpu_pct"
for e in "${extras[@]}"; do header="$header,${e}_rss_kb,${e}_cpu_pct,${e}_fds"; done
echo "$header" >samples.csv
(
  start=$(now_s) last=$start cpu_last= hwm=0
  elast=()
  while kill -0 "$pid" 2>/dev/null; do
    now=$(now_s)
    # A sample that fails (ps or lsof under load) is skipped, not the rest.
    rss=
    read -r rss h fds threads cpu < <(proc_sample "$pid") || true
    if [ -z "$rss" ]; then sleep 1; continue; fi
    [ "$h" -gt 0 ] && hwm=$h || { [ "$rss" -gt "$hwm" ] && hwm=$rss; }
    # du fails when courier files vanish mid-walk: the last size stands.
    disk=$(du -sk courier 2>/dev/null | cut -f1) || true
    disk=${disk:-${disk_last:-0}} disk_last=$disk
    # CPU times in pairs, now and last; RSS and fds in pairs.
    pairs="$cpu ${cpu_last:-$cpu}" others=
    i=0
    for e in "${extras[@]}"; do
      case $e in
        faucet) p=$faucet ;;
        web) p=$web ;;
        solver) p=$solver ;;
        k6) p=$(pgrep -n -f "summary-export=$RUN_DIR/summary.json" || true) ;;
      esac
      er=0 ec= ef=0
      [ -z "$p" ] || read -r er _ ef _ ec < <(proc_sample "$p") || true
      if [ -n "$ec" ]; then pairs="$pairs $ec ${elast[$i]:-$ec}"; else pairs="$pairs 0 0"; fi
      others="$others ${er:-0} ${ef:-0}"
      elast[$i]=$ec
      i=$((i + 1))
    done
    awk -v t="$now" -v s="$start" -v l="$last" -v rest="$rss,$hwm,$fds,$threads,${disk:-0}" -v pairs="$pairs" -v others="$others" \
      'BEGIN{ d = t > l ? t - l : 0; n = split(pairs, p, " "); split(others, o, " ")
              printf "%d,%s,%.1f", t - s, rest, (d ? (p[1] - p[2]) / d * 100 : 0)
              for (i = 3; i < n; i += 2) { k = (i - 1) / 2
                printf ",%s,%.1f,%s", o[2 * k - 1], (d && p[i + 1] <= p[i] ? (p[i] - p[i + 1]) / d * 100 : 0), o[2 * k] }
              print "" }' >>samples.csv
    last=$now cpu_last=$cpu
    sleep 1
  done
) &
sampler=$!

k6=(k6 run -q --no-usage-report -e "SEQUENCING=${SEQUENCING:-l1}")
# The flood example's services, at the moved ports; its courier is the one
# signatures name, [courier] url.
flood_urls=(--publisher "$PUBLISHER" --vrpc "$VRPC" --archive "$ARCHIVE" --validator "$VALIDATOR" --explorer "$EXPLORER"
  --courier "$(awk -F'"' '/^\[/{s=$0} s=="[courier]" && /^url = /{print $2}' node.toml)")
if [ -z "${NOSEED:-}" ] && [ "$script" = flood ]; then
  "$FLOOD" seed "${flood_urls[@]}" --first-sigil 0 --count "${SEED_SIGILS:-3000}" --data "$DATA" >seed.log 2>&1 \
    || { echo "seeding failed; see $RUN_DIR/seed.log" >&2; exit 1; }
elif [ -z "${NOSEED:-}" ] && [ "$script" != publisher ] && [ "$script" != courier ] && [ "$script" != backup ] && [ "$script" != web ] && [ "$script" != faucet ] && [ "$script" != tabs ]; then
  "${k6[@]}" -e SEED_SIGILS="${SEED_SIGILS:-3000}" "$here/seed.js" >seed.log 2>&1 \
    || { echo "seeding failed; see $RUN_DIR/seed.log" >&2; exit 1; }
fi
if [ "$script" = spike ]; then
  export SPIKE_FIXTURES=http://127.0.0.1:$(port 18320)
  (cd "$root" && exec cargo run -q --release --locked -p glass-cli --example load_data -- \
    --serve-spike "$(port 18320)" --config "$RUN_DIR/node.toml" "$DATA" "${data_args[@]}") >fixtures.log 2>&1 &
  fixtures=$!
  deadline=$((SECONDS + ${STARTUP_TIMEOUT:-30}))
  until curl -sf -o /dev/null "$SPIKE_FIXTURES/health"; do
    kill -0 "$fixtures" 2>/dev/null && [ "$SECONDS" -lt "$deadline" ] || { echo "spike fixtures unavailable: see fixtures.log" >&2; exit 1; }
    sleep 0.2
  done
  curl -fsS -o /dev/null "$SPIKE_FIXTURES/lists/0" &&
    curl -fsS -o /dev/null "$SPIKE_FIXTURES/tx/0" || { echo "cannot generate signed spike fixtures" >&2; exit 1; }
fi
sleep 2
echo "rss at start: $(awk -F, 'NR==2{printf "%.0f MiB", $2/1024}' samples.csv)"
# Finish collecting the profile even when k6 fails, then return its status.
# grep finding no summary lines is not a load-test failure.
load_status=0
if [ "$script" = flood ]; then
  "$FLOOD" "$@" "${flood_urls[@]}" --data "$DATA" --out "$RUN_DIR/summary.json" 2>&1 | tee flood.log || load_status=$?
else
  "${k6[@]}" --summary-export="$RUN_DIR/summary.json" --console-output="$RUN_DIR/console.log" ${via_caddy[@]+"${via_caddy[@]}"} "$@" "$here/$script.js" | tee k6.log | { grep -E "✓|✗|http_reqs|vus_max|accepted|backlogged|cas_|backup_|backups_|hot_|refused|corrupt|welcomes_|signins_|redeems_|exhausted|create_|skipped" || true; } || load_status=$?
fi

# The welcomes k6 saw accepted, paid and delivered. k6 logs each row it saw
# accepted (and each redeem paid) to console.log, in any --log-format; faucet_data's
# welcome-mailboxes.json and redeem-mailboxes.json name the courier mailbox
# each row is paid at. Every one of those mailboxes must hold a proof: a
# recipient counts once however many times it was delivered to, so a
# re-delivery cannot stand in for a missing one, and the stand-in proofs
# (PROOFS=1) to load_data's mailboxes are not looked at. A run whose
# recipients are not all delivered to within FAUCET_DRAIN fails.
# The faucet's timed log then gives its batches: `welcomed N on one sigil`,
# and `publishing N welcomes: <error>`, made and then published by a later
# cycle (the delivery check says whether it was); a batch the faucet could
# not record is not taken and is logged when it is paid. Made per second
# from the first batch to the last is the faucet's real welcome throughput.
# Without summary.json (k6 args that disable or move it) nothing is checked,
# so the run fails; a moved --console-output leaves the summary's count
# unmatched by console.log's records, which fails it below.
if [ -n "${FAUCET:-}" ] && [ ! -f summary.json ]; then
  echo "faucet: no summary.json from k6 (--summary-mode disabled, or --summary-export moved?): cannot check the welcomes' delivery" >&2
  [ "$load_status" -ne 0 ] || load_status=1
fi
if [ -n "${FAUCET:-}" ] && [ -f summary.json ]; then
  ended=$(now_s)
  accepted=$(jq '.metrics.welcomes_accepted.count // 0' summary.json)
  redeemed=$(jq '.metrics.redeems_paid.count // 0' summary.json)
  # Each record is the whole message, `<record> <row>`, found wherever k6's
  # --log-format frames it (text's msg="…", json's "msg":"…", raw bare): a
  # format given in the k6 args moves the frame, not the record.
  rows() { { grep -oE "(^|[^a-z0-9-])$1 [0-9]+" console.log 2>/dev/null || true; } | sed -E 's/.* ([0-9]+)$/\1/' | jq -r --slurpfile m "$2" 'tonumber as $n | $m[0][$n]'; }
  { rows welcome-accepted welcome-mailboxes.json; rows redeem-paid redeem-mailboxes.json; } | LC_ALL=C sort -u >owed.txt
  owed=$(wc -l <owed.txt | tr -d ' ')
  if [ "$owed" -ne $((accepted + redeemed)) ]; then
    echo "faucet: k6 logged $owed recipients accepted or paid, its summary $((accepted + redeemed)): cannot check their delivery" >&2
    [ "$load_status" -ne 0 ] || load_status=1
  fi
  # Each delivered mailbox once, then the files at the owed ones.
  delivered() { find courier -mindepth 2 -type f ! -name '.tmp-*' ! -path 'courier/backup/*' 2>/dev/null | awk -F/ '{print $2}'; }
  undelivered() { delivered | LC_ALL=C sort -u | LC_ALL=C comm -23 owed.txt - | wc -l | tr -d ' '; }
  deadline=$((SECONDS + ${FAUCET_DRAIN:-300}))
  while [ "$(undelivered)" -gt 0 ]; do
    if [ "$SECONDS" -ge "$deadline" ]; then
      echo "faucet: $(undelivered) of $owed recipients (welcomes accepted, redeems paid) have no proof at the courier after ${FAUCET_DRAIN:-300} s" >&2
      [ "$load_status" -ne 0 ] || load_status=1
      break
    fi
    sleep 1
  done
  files=$(delivered | awk 'NR == FNR { owed[$1]; next } $1 in owed { n++ } END { print n + 0 }' owed.txt -)
  awk -v accepted="$accepted" -v ended="$ended" -v redeemed="$redeemed" -v owed="$owed" -v missing="$(undelivered)" -v files="$files" \
    '$3 == "welcomed" || ($3 == "publishing" && $5 == "welcomes:") {
       if (!first) { first = $1; f = $4 }; last = $1; n += $4; b++; if ($3 == "publishing") retried += $4; if ($1 <= ended) during += $4 }
     $4 == "welcomes" && $5 == "not" && $6 == "paid:" { dropped += $3 }
     END { printf "welcomes: %d accepted, %d made in %d batches (%d published on a retry, %d not paid), %.1f/s from the first batch to the last; last batch %.0f s after the load\n",
           accepted, n, b, retried, dropped, (last > first ? (n - f) / (last - first) : 0), last - ended
           printf "welcomes: %d made while the load ran, %d still queued when it ended\n", during, accepted - during
           printf "delivered: %d of %d recipients (%d welcomes, %d redeems paid), %d proofs at them (%d re-deliveries)\n",
           owed - missing, owed, accepted, redeemed, files, files - (owed - missing) }' faucet.log
  echo "faucet courier HTTP 429 responses: $(grep -c 'courier returned 429' faucet.log || true)"
  grep -cE "faucet: (publishing|ratcheting|a payout failed|delivering|recovering|[0-9]+ welcomes not paid)" faucet.log | awk '$1 > 0 {print "faucet errors in faucet.log: " $1}' || true
fi
# In braces with stderr dropped, so the shell does not report the jobs killed.
{
  kill "$sampler" || true
  wait "$sampler" || true
  sampler=
  [ -z "${faucet:-}" ] || kill "$faucet" "$mock" || true
  [ -z "${web:-}" ] || { kill "$web" "$solver"; wait "$web" "$solver"; } || true
  kill "$pid" || true # SIGTERM; under heaptrack the file is written as the node exits
  for _ in $(seq 240); do kill -0 "$pid" || break; sleep 0.5; done
  wait "$launcher" || true
} 2>/dev/null
echo
awk -F, 'NR>1{ if ($2>max) max=$2; if ($4>fd) fd=$4; if ($6>disk) disk=$6; last=$2 }
  NR>2{ if ($7>cpu) cpu=$7; sum+=$7; n++ }
  END{printf "rss peak %.0f MiB, last %.0f MiB; max open fds %d; courier dir %.0f MiB; cpu peak %.0f%%, mean %.0f%%\n",
      max/1024, last/1024, fd, disk/1024, cpu, n ? sum/n : 0}' samples.csv
# The others' peaks, by their columns; a mean over the seconds each ran.
awk -F, 'NR==1{ for (i = 8; i <= NF; i += 3) { name[i] = $i; sub(/_rss_kb$/, "", name[i]) }; next }
  { for (i in name) { if ($i > rss[i]) rss[i] = $i; if ($(i+2) > fd[i]) fd[i] = $(i+2)
      if ($i > 0 && NR > 2) { if ($(i+1) > cpu[i]) cpu[i] = $(i+1); sum[i] += $(i+1); n[i]++ } } }
  END{ for (i = 8; i in name; i += 3) printf "%s rss peak %.0f MiB, max open fds %d; cpu peak %.0f%%, mean %.0f%%\n",
         name[i], rss[i]/1024, fd[i], cpu[i], n[i] ? sum[i]/n[i] : 0 }' samples.csv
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
