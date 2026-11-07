#!/bin/bash
# certbot --deploy-hook: runs as root after each successful issue or renewal, with
# RENEWED_LINEAGE=/etc/letsencrypt/live/<name>. Copies the certificate and key where each
# service can read them (certbot's own copies are root-only), then makes both reload:
# signaling-server on SIGHUP (its ExecReload), coturn on SIGUSR2.
set -euo pipefail

lineage=${RENEWED_LINEAGE:?certbot sets RENEWED_LINEAGE}

copy() {
    local dir=$1 group=$2
    install -D -o root -g "$group" -m 0640 "$lineage/fullchain.pem" "$dir/fullchain.pem"
    install -D -o root -g "$group" -m 0640 "$lineage/privkey.pem" "$dir/privkey.pem"
}

copy /etc/screensharing/tls screensharing
systemctl reload signaling-server.service

if getent group turnserver >/dev/null; then
    copy /etc/coturn/tls turnserver
    if systemctl is-active --quiet coturn.service; then
        systemctl kill --kill-whom=main --signal=SIGUSR2 coturn.service
    fi
fi
