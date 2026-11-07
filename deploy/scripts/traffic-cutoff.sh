#!/bin/bash
# Stops coturn when this month's outbound traffic on the network interface reaches the limit
# (default 90 GB, under the 100 GB/month AWS gives free). Counts everything the interface
# sends, not only TURN: AWS bills it all. Run every 5 minutes by traffic-cutoff.timer.
# coturn stays stopped until someone starts it again (next month, by hand).
#
# Settings: TRAFFIC_IFACE (required, e.g. ens5), TRAFFIC_LIMIT_GB (default 90),
# TRAFFIC_STATE_DIR (default /var/lib/screensharing/traffic), TRAFFIC_UNIT (default
# coturn.service). For tests: TRAFFIC_SYSFS (default /sys/class/net), TRAFFIC_DRY_RUN=1.
set -euo pipefail

iface=${TRAFFIC_IFACE:?set TRAFFIC_IFACE to the network interface, e.g. ens5}
limit_gb=${TRAFFIC_LIMIT_GB:-90}
state_dir=${TRAFFIC_STATE_DIR:-/var/lib/screensharing/traffic}
unit=${TRAFFIC_UNIT:-coturn.service}
counter=${TRAFFIC_SYSFS:-/sys/class/net}/$iface/statistics/tx_bytes

now=$(<"$counter")
month=$(date -u +%Y-%m)
state=$state_dir/$month
mkdir -p "$state_dir"

# State: the counter's last value and the month's total so far. A new month starts at zero.
if [[ -r $state ]]; then
    read -r last total <"$state"
else
    last=$now
    total=0
fi
# The counter restarts at 0 on reboot: then all it counts is new
if ((now >= last)); then
    total=$((total + now - last))
else
    total=$((total + now))
fi
printf '%s %s\n' "$now" "$total" >"$state.tmp"
mv "$state.tmp" "$state"

# Decimal GB, so the cut comes a little early rather than late
limit=$((limit_gb * 1000 * 1000 * 1000))
if ((total >= limit)); then
    message="outbound traffic this month $((total / 1000000)) MB >= ${limit_gb} GB: stopping $unit"
    if [[ ${TRAFFIC_DRY_RUN:-0} == 1 ]]; then
        echo "dry run: $message"
    else
        logger -p user.warning -t traffic-cutoff "$message"
        systemctl stop "$unit"
    fi
fi
