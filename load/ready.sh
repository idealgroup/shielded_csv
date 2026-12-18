#!/usr/bin/env bash
# Shared by profile.sh, restart.sh and attacks.sh: the node's config and
# ports, run directories, the port offset's reservation, the readiness check
# (call it after defining the caller's cleanup), a clock and the per-process
# sampler. Runs under macOS's bash 3.2 too.

# Every service port moves by PORT_OFFSET, so a run can sit beside a node
# that already holds 18080-18130.
PORT_OFFSET=${PORT_OFFSET:-0}
SERVICE_PORTS=(18080 18090 18100 18110 18120 18130)
port() { echo $(($1 + PORT_OFFSET)); }

# A dataset's default directory, load/runs/<name>, with -port<PORT_OFFSET>
# when ports are moved: its backup uploads and the signed reads each run
# rewrites name the courier's origin, so runs beside each other on other
# ports keep datasets of their own.
data_dir() {
  if [ "$PORT_OFFSET" = 0 ]; then echo "$here/runs/$1"; else echo "$here/runs/$1-port$PORT_OFFSET"; fi
}

# Makes a run directory of its own and prints it: load/runs/<name>-<time>,
# or <name>-<time>-NN (02 to 99) for a run started in the same second as
# another (beside it on moved ports), each made with mkdir, which fails if
# another run made it first.
run_dir() {
  local stem dir n=1
  mkdir -p "$here/runs" || return 1
  stem=$here/runs/$1-$(date +%Y%m%d-%H%M%S)
  dir=$stem
  until mkdir "$dir" 2>/dev/null; do
    n=$((n + 1))
    [ "$n" -le 99 ] || { echo "cannot make a run directory $stem-NN" >&2; return 1; }
    dir=$stem-$(printf %02d "$n")
  done
  echo "$dir"
}

# Holds PORT_OFFSET for this run until it exits: load/runs/.reserved-port<offset>,
# a symlink to "<pid> <run dir>" ($1), which ln makes or fails to make in one
# step. Two runs on one offset bind the same ports and share its default
# datasets (data_dir), and ports_free cannot see a run still making its data,
# before its node binds: the second would rewrite the fixtures the first
# reads. A reservation whose pid is gone (a run killed with SIGKILL) is taken
# over, under a lock of its own, so that two runs cannot both take it. Call it
# before ports_free and before any data is made; it sets the EXIT trap, which
# runs the caller's cleanup (define it to stop what the run started) and then
# removes the reservation if it is still this run's. The shell runs that
# trap on a normal or failing exit and on SIGINT, SIGTERM and SIGHUP.
cleanup() { :; }
reserve() {
  local lock=$here/runs/.reserved-port$PORT_OFFSET mine="$$ $1" held owner tries=0 gone=0 err
  mkdir -p "$here/runs" || return 1
  until err=$(ln -s "$mine" "$lock" 2>&1); do
    # No link to read: released meanwhile, so try again, or ln cannot make
    # one at all (a read-only load/runs), so give up after a few tries.
    if ! held=$(readlink "$lock" 2>/dev/null); then
      gone=$((gone + 1))
      [ "$gone" -le 5 ] || { echo "cannot reserve PORT_OFFSET=$PORT_OFFSET: $err" >&2; return 1; }
      continue
    fi
    owner=${held%% *}
    if kill -0 "$owner" 2>/dev/null; then
      echo "PORT_OFFSET=$PORT_OFFSET is held by the run in ${held#* } (pid $owner): wait for it, or set another PORT_OFFSET" >&2
      return 1
    fi
    if mkdir "$lock.takeover" 2>/dev/null; then
      # A stale link rm cannot remove (an immutable one, say) or a guard
      # rmdir cannot would have the loop retry forever: give up instead.
      if [ "$(readlink "$lock" 2>/dev/null)" = "$held" ]; then
        if ! err=$(rm -f "$lock" 2>&1); then
          rmdir "$lock.takeover" 2>/dev/null
          echo "cannot take over PORT_OFFSET=$PORT_OFFSET from pid $owner, which is gone: removing $lock failed: $err" >&2
          return 1
        fi
        echo "taking over PORT_OFFSET=$PORT_OFFSET from pid $owner, which is gone (its run: ${held#* })" >&2
      fi
      if ! err=$(rmdir "$lock.takeover" 2>&1); then
        echo "cannot remove $lock.takeover after taking over $lock: $err" >&2
        return 1
      fi
    else
      tries=$((tries + 1))
      [ "$tries" -le 50 ] || { echo "$lock.takeover stays: a run died taking over $lock; remove both" >&2; return 1; }
      sleep 0.1
    fi
  done
  reserved=$lock reserved_by=$mine
  trap release EXIT
}
release() {
  cleanup
  [ "$(readlink "$reserved" 2>/dev/null)" != "$reserved_by" ] || rm -f "$reserved"
}

# Fails, naming the port, if anything listens on loopback at one of the given
# ports (each moved by PORT_OFFSET): a run there would share its dataset and
# rewrite the signed fixtures a live run reads before its own node failed to
# bind. Call it before any data is made. One connection per port: curl's 7 is
# a refused connection, any other result something there.
ports_free() {
  local p status
  for p in "$@"; do
    p=$(port "$p")
    status=0
    curl -s -o /dev/null --connect-timeout 1 --max-time 2 "127.0.0.1:$p/health" || status=$?
    if [ "$status" -ne 7 ]; then
      echo "something already answers on :$p; stop that node first, or set PORT_OFFSET" >&2
      return 1
    fi
  done
}

# sed arguments that move every loopback 18xxx port in a file by PORT_OFFSET,
# through a placeholder so that a moved port is never moved again.
shift_ports() {
  local p
  for p in "$@"; do printf -- '-e\ns/127\\.0\\.0\\.1:%s([^0-9]|$)/127.0.0.1:@%s@\\1/g\n' "$p" "$p"; done
  for p in "$@"; do printf -- '-e\ns/@%s@/%s/g\n' "$p" "$(port "$p")"; done
}

# Render the node's config into $1: load/node.toml (L1 sequencing), or
# load/node-validator.toml with SEQUENCING=validator, with the load settings
# and the ports moved.
render_config() {
  local out=$1 template=$here/node.toml args=() line
  case ${SEQUENCING:-l1} in
    l1) args+=(-e "s/^bundle = .*/bundle = ${LOAD_BUNDLE:-1000}/" -e "s/^interval = .*/interval = ${LOAD_INTERVAL:-1}/") ;;
    validator)
      template=$here/node-validator.toml
      # The validator orders sigils itself: no bundle key. LOAD_INTERVAL is
      # its seconds between batch checks.
      [ -z "${LOAD_BUNDLE:-}" ] || echo "LOAD_BUNDLE does not apply under validator sequencing" >&2
      [ -z "${LOAD_INTERVAL:-}" ] || args+=(-e "s/^interval = .*/interval = $LOAD_INTERVAL/")
      ;;
    *) echo "SEQUENCING is l1 or validator, not $SEQUENCING" >&2; return 1 ;;
  esac
  args+=(-e "s/^store_cap_mb = .*/store_cap_mb = ${LOAD_STORE_MB:-1024}/" -e "s/^backup_cap_mb = .*/backup_cap_mb = ${LOAD_BACKUP_MB:-256}/")
  while IFS= read -r line; do args+=("$line"); done < <(shift_ports "${SERVICE_PORTS[@]}")
  sed -E "${args[@]}" "$template" >"$out"
}

# Install the public directory against the run's pin and make its fresh
# disposable validator. Both node starts of a restart run use these files.
prepare_run() {
  local file=$RUN_DIR/node.toml keys=$RUN_DIR/morps-keys.bin family
  [ ! -e "$RUN_DIR/validator.key" ] && [ ! -e "$RUN_DIR/validator.key.used" ] && [ ! -e "$RUN_DIR/validator" ] ||
    { echo "use a fresh RUN_DIR for the test signer" >&2; return 1; }
  render_config "$file"
  if [ -n "${LOAD_MORPS_KEYS:-}" ]; then
    [ "$LOAD_MORPS_KEYS" -ef "$keys" ] || cp "$LOAD_MORPS_KEYS" "$keys"
    family=$("$GLASS" morps key "$keys")
  else
    family=$("$GLASS" morps keygen "$keys")
  fi
  if ! [[ "$family" =~ ^[0-9a-f]{64}$ ]] || ! grep -Fqx "morps_key = \"$family\"" "$file"; then
    echo "the MORPS key directory must match the load network's family key" >&2
    return 1
  fi
  if grep -qx 'service_key = "VALIDATOR_SERVICE_KEY"' "$file"; then
    (
      set +x
      umask 077
      cd "$RUN_DIR"
      local seed service pattern
      seed=$(openssl rand -hex 32)
      service=$(GLASS_SERVICE_SEED="$seed" "$GLASS" node keygen --out validator.key --leaves 0 65536 --data-dir validator)
      pattern='^service_key = "[0-9a-f]{98}"$'
      [[ "$service" =~ $pattern ]] || exit 1
      sed "s/^service_key = .*/$service/" node.toml >node.toml.tmp
      mv node.toml.tmp node.toml
    )
  fi
}

# The URLs lib.js reads, at the moved ports.
export_urls() {
  export PUBLISHER=http://127.0.0.1:$(port 18080) VRPC=http://127.0.0.1:$(port 18090) \
    ARCHIVE=http://127.0.0.1:$(port 18100) COURIER=http://127.0.0.1:$(port 18110) \
    VALIDATOR=http://127.0.0.1:$(port 18120) EXPLORER=http://127.0.0.1:$(port 18130)
}

# Seconds since the epoch, with a fraction: GNU date has %N, BSD date not.
now_s() {
  if [ -n "${EPOCHREALTIME:-}" ]; then echo "$EPOCHREALTIME"
  else perl -MTime::HiRes=time -e 'printf "%.6f\n", time'; fi
}

# The host a run's numbers come from.
host_line() {
  local mem
  if [ -r /proc/meminfo ]; then mem=$(awk '/MemTotal/{printf "%.0f", $2/1048576}' /proc/meminfo)
  else mem=$(( $(sysctl -n hw.memsize) / 1073741824 )); fi
  echo "host: $(uname -sm), $(getconf _NPROCESSORS_ONLN) CPUs, $mem GiB"
}

# "rss_kb hwm_kb fds threads cpu_seconds" of process $1: /proc on Linux; ps
# and lsof elsewhere (macOS), where hwm_kb is left 0 for the caller's running max.
proc_sample() {
  local pid=$1
  if [ -d "/proc/$pid" ]; then
    awk -v tck="${CLK_TCK:=$(getconf CLK_TCK)}" -v fds="$(ls "/proc/$pid/fd" 2>/dev/null | wc -l)" \
      'FILENAME ~ /status$/ && /VmRSS/{r=$2} FILENAME ~ /status$/ && /VmHWM/{h=$2}
       FILENAME ~ /status$/ && /Threads/{n=$2}
       FILENAME ~ /stat$/ {sub(/.*\) /, ""); c=($12+$13)/tck}
       END{print r+0, h+0, fds+0, n+0, c+0}' "/proc/$pid/status" "/proc/$pid/stat" 2>/dev/null
  else
    local stats
    stats=$(ps -o rss=,time= -p "$pid") || return 1
    # time is [[dd-]hh:]mm:ss.ss of user and system time.
    echo "$stats" | awk -v fds="$(lsof -n -P -p "$pid" 2>/dev/null | awk 'NR>1 && $4 ~ /^[0-9]/' | wc -l)" \
      -v threads="$(ps -M -p "$pid" 2>/dev/null | awk 'NR>1' | wc -l)" \
      '{ n = split($2, a, /[-:]/); s = 0; m = 1
         for (i = n; i > 0; i--) { s += a[i] * m; m = (i == n ? 60 : (i == n - 1 ? 60 : 24)) * m }
         print $1, 0, fds + 0, threads + 0, s }'
  fi
}

wait_for_services() {
  local process=$1
  local deadline=$((SECONDS + ${STARTUP_TIMEOUT:-30}))
  local port
  for port in "${SERVICE_PORTS[@]}"; do
    port=$(port "$port")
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
