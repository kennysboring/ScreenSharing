#!/bin/bash
# Keeps this month's outbound traffic on the network interface under the 100 GB/month AWS gives
# free. Counts everything the interface sends, not only TURN: AWS bills it all. At the first limit
# (default 90 GB) it stops coturn, which sends nearly all of it; at the second (95 GB) the signaling
# server too, and then nothing is left that answers strangers but SSH. Run every 15 s by
# traffic-cutoff.timer.
#
# What it stopped it starts again by itself, once the total is under the limit: when the month turns
# (UTC, as AWS counts), or if the limit is raised. What somebody else stopped stays stopped, and so
# does a unit that was disabled or masked meanwhile.
#
# Settings: TRAFFIC_IFACE (required, e.g. ens5), TRAFFIC_LIMIT_GB (default 90),
# TRAFFIC_WEB_LIMIT_GB (default 95), TRAFFIC_STATE_DIR (default /var/lib/screensharing/traffic),
# TRAFFIC_UNIT (default coturn.service), TRAFFIC_WEB_UNIT (default signaling-server.service). For
# tests: TRAFFIC_SYSFS (default /sys/class/net), TRAFFIC_DRY_RUN=1.
set -euo pipefail

iface=${TRAFFIC_IFACE:?set TRAFFIC_IFACE to the network interface, e.g. ens5}
state_dir=${TRAFFIC_STATE_DIR:-/var/lib/screensharing/traffic}
counter=${TRAFFIC_SYSFS:-/sys/class/net}/$iface/statistics/tx_bytes

warn() { logger -p user.warning -t traffic-cutoff "$1"; }

now=$(<"$counter")
month=$(date -u +%Y-%m)
state=$state_dir/$month
mkdir -p "$state_dir"

# State: the counter's last value and the month's total so far. A new month starts at zero. The one
# before the last is kept, for a machine that stops in the middle of writing: a file that cannot be
# read must not end the count.
last=$now
total=0
for file in "$state" "$state.old"; do
    [[ -e $file ]] || continue
    if [[ $(<"$file") =~ ^([0-9]{1,18})\ ([0-9]{1,18})$ ]]; then
        last=${BASH_REMATCH[1]}
        total=${BASH_REMATCH[2]}
        break
    fi
    warn "$file cannot be read"
done
# The counter restarts at 0 on reboot: then all it counts is new
if ((now >= last)); then
    total=$((total + now - last))
else
    total=$((total + now))
fi
printf '%s %s\n' "$now" "$total" >"$state.tmp"
if [[ -e $state ]]; then mv "$state" "$state.old"; fi
mv "$state.tmp" "$state"

# Stops UNIT at LIMIT_GB, and starts it again under it if it was this that stopped it
check() { # UNIT LIMIT_GB
    local unit=$1 limit_gb=$2 mark=$state_dir/stopped-$1 active
    active=$(systemctl is-active "$unit" || true)
    # Decimal GB, so the cut comes a little early rather than late
    if ((total >= limit_gb * 1000 * 1000 * 1000)); then
        [[ $active == inactive || $active == failed ]] && return
        local message="outbound traffic this month $((total / 1000000)) MB >= ${limit_gb} GB"
        if [[ ${TRAFFIC_DRY_RUN:-0} == 1 ]]; then
            echo "dry run: $message: would stop $unit"
            return
        fi
        warn "$message: stopping $unit until the month turns"
        : >"$mark"
        systemctl stop "$unit"
    elif [[ -e $mark ]]; then
        if [[ ${TRAFFIC_DRY_RUN:-0} == 1 ]]; then
            echo "dry run: would start $unit again"
            return
        fi
        case $(systemctl is-enabled "$unit" 2>/dev/null || true) in
        disabled | masked*)
            warn "$unit was turned off by hand: it stays off"
            rm "$mark"
            return
            ;;
        esac
        systemctl reset-failed "$unit" 2>/dev/null || true
        if systemctl start "$unit"; then
            warn "under ${limit_gb} GB again: $unit started"
            rm "$mark"
        elif [[ ! -s $mark ]]; then
            # Told once, tried again every time
            warn "under ${limit_gb} GB again, but $unit does not start: trying again"
            echo told >"$mark"
        fi
    fi
}

# One that fails does not keep the other from its limit
failed=0
check "${TRAFFIC_UNIT:-coturn.service}" "${TRAFFIC_LIMIT_GB:-90}" || failed=1
check "${TRAFFIC_WEB_UNIT:-signaling-server.service}" "${TRAFFIC_WEB_LIMIT_GB:-95}" || failed=1
exit $failed
