#!/usr/bin/env bash
# Install a staged monitor package on the staging host.
set -euo pipefail

stage=${1:?a staged monitor package directory is required}
config_dir=/etc/glass-mainnet-monitor
install_dir=/opt/glass-mainnet-monitor
unit_dir=/etc/systemd/system
service=glass-mainnet-monitor.service
timer=glass-mainnet-monitor.timer
lock=/run/lock/glass-mainnet-monitor-install.lock

# One install at a time, from its first look at the host to its activation
# or rollback: an install that overlapped another could record that one's
# release as the previous one, or roll it back. The lock goes with the
# process, whatever ends it.
exec 9>"$lock"
if ! flock -w 300 9; then
    echo "Another monitor install has held $lock for 5 minutes; try again once it has finished." >&2
    exit 1
fi

# The release is the script, the metrics page's publish step, both units,
# the settings the deploy sends (monitor.env always, webhook.env when the
# staging Environment holds the Telegram bot's token), and the timer's
# enabled and running states. Settings the deploy does not send stay as
# they are on the host.
sources=("$stage/mainnet-monitor.py" "$stage/publish-page.py" "$stage/$service" "$stage/$timer")
destinations=("$install_dir/mainnet-monitor.py" "$install_dir/publish-page.py" "$unit_dir/$service" "$unit_dir/$timer")
modes=(0644 0644 0644 0644)
settings=()
for name in monitor.env webhook.env; do
    file=$config_dir/$name
    if [[ -f "$stage/$name" ]]; then
        sources+=("$stage/$name") destinations+=("$file") modes+=(0600)
        continue
    fi
    if [[ ! -f "$file" || -L "$file" || ! -s "$file" ]] ||
        [[ ! $(stat -c '%u:%a' -- "$file") =~ ^0:(400|600)$ ]]; then
        if [[ $name == webhook.env ]]; then
            echo "Set the Telegram bot token (MAINNET_MONITOR_TELEGRAM_BOT_TOKEN) in the staging Environment, or configure $file on staging, before installing the monitor. It needs a root-owned file with mode 0400 or 0600." >&2
        else
            echo "Configure $file on staging before installing the monitor. It needs a root-owned file with mode 0400 or 0600." >&2
        fi
        exit 1
    fi
done

install -d -m 0755 -- "$install_dir"
install -d -m 0700 -- "$config_dir"

fresh=() backups=()
phase=prepare # prepare, stopping, swap, then done (or restored, or broken)
was_enabled=false was_active=false

# Put the previous release back whole: its files (or none, where there was
# none), then the timer as it was, enabled or not and running or not. The
# timer comes back only once every file is back and systemd has reloaded
# them: otherwise the files may be a mix of two releases, and the timer is
# left stopped and disabled, so no run and no boot starts it. Nor are the
# files replaced under a timer that would not stop. Returns nonzero if any
# part of it failed.
restore() {
    echo "Installing the monitor failed; restoring the previous release." >&2
    local ok=true i
    if ! systemctl stop "$timer"; then
        # Stopping a timer systemd does not know fails too (a first install
        # that failed before loading it): there is no run to fear. Any other
        # failure, and it may still start runs.
        if [[ $(systemctl show -p LoadState --value "$timer") != not-found ]]; then
            systemctl disable "$timer" || true
            echo "The timer could not be stopped, so the files are left as they are." >&2
            return 1
        fi
    fi
    if [[ $was_enabled == false && -e "$unit_dir/$timer" ]]; then
        systemctl disable "$timer" || ok=false
    fi
    for i in "${!destinations[@]}"; do
        if [[ -n "${backups[i]:-}" ]]; then
            mv -fT -- "${backups[i]}" "${destinations[i]}" || ok=false
        else
            rm -f -- "${destinations[i]}" || ok=false
        fi
    done
    systemctl daemon-reload || ok=false
    if [[ $ok == false ]]; then
        systemctl disable "$timer" || true
        echo "The timer is left stopped and disabled until the files are put back by hand." >&2
        return 1
    fi
    if [[ $was_enabled == true ]]; then
        systemctl enable "$timer" || ok=false
    fi
    if [[ $was_active == true ]]; then
        systemctl start "$timer" || ok=false
    fi
    [[ $ok == true ]]
}

# Every exit runs this, a signal's too. Once the swap has begun, an exit
# before it is done restores the previous release. The backups are deleted
# only once the new release or the restored one is in place: a restore that
# fails keeps them, and says where they are.
finish() {
    local status=$?
    trap '' HUP INT TERM
    if [[ $phase == stopping ]]; then
        # Interrupted or failed while stopping the timer: no file has
        # changed, so the previous release only needs its timer back.
        status=1
        echo "Installing the monitor stopped before any file changed; restarting the timer." >&2
        systemctl start "$timer" || echo "The timer could not be started again." >&2
    fi
    if [[ $phase == swap ]]; then
        status=1
        if restore; then phase=restored; else phase=broken; fi
    fi
    rm -f -- ${fresh[@]+"${fresh[@]}"}
    if [[ $phase == broken ]]; then
        echo "Restoring the previous release failed. Its files are kept at:" >&2
        local backup
        for backup in ${backups[@]+"${backups[@]}"}; do
            [[ -e "$backup" ]] && echo "  $backup" >&2
        done
    else
        rm -f -- ${backups[@]+"${backups[@]}"}
    fi
    exit "$status"
}
trap finish EXIT
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM

# Each destination is a regular file or absent: a link would be replaced
# by a file on restore, and a pipe would hold the copy below, the lock held.
for destination in "${destinations[@]}"; do
    if [[ -L "$destination" || ( -e "$destination" && ! -f "$destination" ) ]]; then
        echo "$destination is not a regular file; nothing was changed." >&2
        exit 1
    fi
done

# Prepare the whole release beside its destinations before any changes.
sink= sink_changed=false
for i in "${!sources[@]}"; do
    fresh[i]=$(mktemp -- "${destinations[i]}.new.XXXXXXXXXX")
    install -m "${modes[i]}" -- "${sources[i]}" "${fresh[i]}"
    backups[i]=
    if [[ -e "${destinations[i]}" ]]; then
        backups[i]=$(mktemp -- "${destinations[i]}.old.XXXXXXXXXX")
        cp -p -- "${destinations[i]}" "${backups[i]}"
    fi
    if [[ ${destinations[i]} == "$config_dir/webhook.env" ]]; then
        sink=${fresh[i]}
    fi
done
for name in monitor.env webhook.env; do
    file=$config_dir/$name
    for i in "${!destinations[@]}"; do
        [[ ${destinations[i]} != "$file" ]] || file=${fresh[i]}
    done
    settings+=("$file")
done

# The deploy names the Telegram bot and, optionally, its group. Without a
# group, the one these settings already name is kept; failing that, the
# bot's recent updates name it: the group it was just added to.
if [[ -n $sink ]] && grep -q '^MONITOR_TELEGRAM_BOT_TOKEN=' "$sink" &&
    ! grep -q '^MONITOR_TELEGRAM_CHAT_ID=' "$sink"; then
    chat=
    if [[ -f "$config_dir/webhook.env" && ! -L "$config_dir/webhook.env" ]]; then
        chat=$(sed -n 's/^MONITOR_TELEGRAM_CHAT_ID=\(-\{0,1\}[0-9]\{1,\}\)$/\1/p' "$config_dir/webhook.env" | tail -n 1)
    fi
    if [[ -z $chat ]]; then
        chat=$(systemd-run --quiet --wait --pipe --collect \
            --property=DynamicUser=yes \
            --property="EnvironmentFile=$sink" \
            /usr/bin/python3 - --find-telegram-chat < "$stage/mainnet-monitor.py") || {
            echo "Found no Telegram group for the alerts (see above); nothing was changed." >&2
            exit 1
        }
    fi
    if [[ ! $chat =~ ^-?[0-9]+$ ]]; then
        echo "The Telegram group's id is not a number; nothing was changed." >&2
        exit 1
    fi
    printf 'MONITOR_TELEGRAM_CHAT_ID=%s\n' "$chat" >> "$sink"
fi

# Let systemd parse the environment files the timer will use. Check
# configuration in isolation and leave endpoint and webhook calls to the timer.
# A check left without its settings must be named in MONITOR_OPTIONAL_CHECKS,
# so a missing line cannot silently turn it off.
systemd-run --quiet --wait --pipe --collect \
    --property=DynamicUser=yes \
    --property="EnvironmentFile=${settings[0]}" \
    --property="EnvironmentFile=${settings[1]}" \
    /usr/bin/python3 -c '
import os, sys

if sys.version_info < (3, 10):
    sys.exit("The mainnet monitor requires Python 3.10 or later on staging.")
module = {"__name__": "monitor_preflight"}
exec(compile(sys.stdin.buffer.read(), "mainnet-monitor.py", "exec"), module)
try:
    config = module["load_config"](need_sink=True)
except module["ConfigError"] as error:
    sys.exit(f"Invalid monitor configuration: {error}")
if not config["explorer"] or any("MAINNET_HOST" in url for url in
                                 [config["explorer"], config["metrics"], config["faucet"],
                                  config["admission"], config["wallet_metrics"],
                                  *config["health_urls"]]):
    sys.exit("Set the public wallet hostname (MAINNET_WALLET_HOST) in /etc/glass-mainnet-monitor/monitor.env.")
optional = set(os.environ.get("MONITOR_OPTIONAL_CHECKS", "").split())
unknown = optional - {"endpoints", "metrics"}
if unknown:
    sys.exit(f"MONITOR_OPTIONAL_CHECKS names unknown checks: {sorted(unknown)}")
missing = [f"{setting} (or {check} in MONITOR_OPTIONAL_CHECKS)" for setting, check, given in [
    ("MONITOR_HEALTH_URLS", "endpoints", config["health_urls"]),
    ("MONITOR_METRICS_URL", "metrics", config["metrics"]),
] if not given and check not in optional]
if missing:
    sys.exit("Set " + ", ".join(missing) + " in /etc/glass-mainnet-monitor/monitor.env.")
' < "$stage/mainnet-monitor.py"

# New alert settings must deliver before they replace the old ones: one
# test message, sent only when they change, so a routine deploy sends none.
if [[ -n $sink ]] && ! cmp -s -- "$sink" "$config_dir/webhook.env"; then
    sink_changed=true
    systemd-run --quiet --wait --pipe --collect \
        --property=DynamicUser=yes \
        --property="EnvironmentFile=${settings[0]}" \
        --property="EnvironmentFile=${settings[1]}" \
        /usr/bin/python3 - --test-alert < "$stage/mainnet-monitor.py" || {
        echo "The new alert settings did not deliver a test message (see above); nothing was changed." >&2
        exit 1
    }
fi

# Ask systemd outright, so a query that fails stops the install here
# instead of reading as "disabled" or "stopped": a timer taken for stopped
# would not be stopped, and a run could start among the files being
# swapped. A unit systemd does not know reads as inactive.
enabled_state=$(systemctl show -p UnitFileState --value "$timer")
active_state=$(systemctl show -p ActiveState --value "$timer")
if [[ $enabled_state == enabled ]]; then
    was_enabled=true
fi
if [[ $active_state != inactive && $active_state != failed ]]; then
    was_active=true
fi

# No run may start while the files are a mix of two releases, so the timer
# stops first. The phase says so before systemd is asked: an exit while
# stopping, a failed stop or a signal, changes no file and starts the timer
# again. From the swap on, any failure exits, and finish() restores.
if [[ $was_active == true ]]; then
    phase=stopping
    systemctl stop "$timer"
fi
# New alert settings: a run still going would deliver to the old
# destination what the new one should hear. Stopping it leaves its unsent
# messages queued (each send is saved for first) for the first run under the
# new settings, which also re-announces every check still failing there.
if [[ $sink_changed == true ]]; then
    service_state=$(systemctl show -p ActiveState --value "$service")
    if [[ $service_state != inactive && $service_state != failed ]]; then
        systemctl stop "$service"
    fi
fi
phase=swap
for i in "${!destinations[@]}"; do
    mv -fT -- "${fresh[i]}" "${destinations[i]}"
done
systemctl daemon-reload
systemctl enable --now "$timer"
systemctl is-active --quiet "$timer"
phase=done
