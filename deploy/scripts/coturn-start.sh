#!/bin/bash
# coturn's ExecStart (see coturn-screensharing.conf): coturn itself, with its log going to
# `signaling-server relay-meter`, which counts what each relay session sends. The meter listens
# nowhere, runs as coturn's user inside its service, and ends with it.
set -euo pipefail

conf=/run/coturn-screensharing/turnserver.conf
usage=/run/screensharing-relay
port() { sed -n "s/^$1=\([0-9]*\)$/\1/p" "$conf" | tail -n 1; }
ports=$(port min-port)-$(port max-port)
key=$(sed -n 's/^new-log-timestamp-format=//p' "$conf")

# The meter does not end with the service's SIGTERM but with coturn's last line, once it has it
exec /usr/bin/turnserver -c "$conf" --pidfile= > >(
    trap '' TERM INT HUP
    export SCREENSHARING_RELAY_LOG_KEY=$key
    exec /usr/local/bin/signaling-server relay-meter "$usage" "$ports"
)
