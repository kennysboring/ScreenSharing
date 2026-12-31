#!/bin/bash
# Run every 15 s as root, after traffic-cutoff.sh in its service. What the signaling server decides
# about the relay and only root can do:
#   - the relay ports with no quota left go to the firewall, which ends them;
#   - the firewall's table is put back if something removed it;
#   - a coturn whose traffic nobody counts is restarted;
#   - the 30-day record loses its old days even while the server is stopped.
#
# For tests: RELAY_STOPS, RELAY_USAGE, RELAY_RULES, RELAY_RECORD, RELAY_USER.
set -uo pipefail

stops=${RELAY_STOPS:-/run/screensharing/stopped-relays}
usage=${RELAY_USAGE:-/run/screensharing-relay}
rules=${RELAY_RULES:-/etc/screensharing/relay.nft}
record=${RELAY_RECORD:-/var/lib/screensharing/signaling/record}
owner=${RELAY_USER:-screensharing}
table="inet screensharing_relay"

warn() { logger -p user.warning -t relay-stop "$1"; }

# As their owner: root must not follow what that user could put there
if [[ -d $record ]]; then
    first=$(date -u -d '30 days ago' +%F).log
    runuser -u "$owner" -- find "$record" -maxdepth 1 -type f -name '20??-??-??.log' -printf '%f\n' |
        while read -r day; do
            [[ $day < $first ]] && runuser -u "$owner" -- rm -f -- "$record/$day"
        done
fi

[[ $(systemctl is-active coturn.service) == active ]] || exit 0

if ! nft list table inet screensharing_relay >/dev/null 2>&1; then
    if nft -f "$rules"; then warn "the relay's firewall table was gone: loaded again"
    else warn "the relay's firewall table is gone and does not load: stopping coturn"
        systemctl stop coturn.service
        exit 1
    fi
fi

# Nothing but relay ports, whatever the file says
ports=$(head -c 4096 "$stops" 2>/dev/null | grep -xE '49(1[6-9][0-9]|200)' | sort -u | head -n 41 |
    sed 's/$/ timeout 60s/' | paste -sd,)
{
    echo "flush set $table stopped"
    if [[ -n $ports ]]; then echo "add element $table stopped { $ports }"; fi
} | nft -f - || warn "the relay ports with no quota could not be stopped"

# The meter writes every 5 s. A coturn that has been up for a minute without it relays uncounted (the
# signaling server gives nobody a relay meanwhile)
since=$(systemctl show -p ActiveEnterTimestampMonotonic --value coturn.service)
read -r up _ </proc/uptime
if ((${up%.*} - since / 1000000 > 60)) &&
    [[ -z $(find "$usage" -name '*.json' -newermt '-60 seconds' 2>/dev/null) ]]; then
    warn "nobody counts the relay's traffic: restarting coturn"
    systemctl try-restart coturn.service
fi
