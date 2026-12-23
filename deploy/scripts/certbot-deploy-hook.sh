#!/bin/bash
# certbot --deploy-hook: runs as root after each successful issue or renewal, with
# RENEWED_LINEAGE=/etc/letsencrypt/live/<name>. Copies the certificate and key where each
# service can read them (certbot's own copies are root-only), then makes each running service
# take them; a stopped one reads them when it starts, so this works on the first issue, before
# any service runs:
#   signaling-server: SIGHUP (its ExecReload) reloads the certificate.
#   coturn: SIGUSR2 (ExecReload in coturn-screensharing.conf) swaps the certificate of its TLS
#   listener without touching sessions, but never starts a listener that is not up (coturn
#   starts it only if the files were there when it started): then only a restart helps, and a
#   restart drops every relay (measured on coturn 4.6.1 and 4.18.0, see the README).
# Both services are handled even if the first fails; the exit status says whether one did.
set -euo pipefail

lineage=${RENEWED_LINEAGE:?certbot sets RENEWED_LINEAGE}
coturn_template=/etc/coturn/turnserver.conf.template
status=0

# Replaces the certificate and key in $1 as a pair, or leaves the previous pair: a new certificate
# beside an old key would go unnoticed until the service's next restart, which then has no TLS.
# Both are written to temporary files in the same directory, and renamed only when both are
# complete; if the second rename fails, the previous key comes back. (Between the two renames
# there is still an instant with a mixed pair, which only a crash right there would leave.)
# The certificate is public (0644); the key is readable only by the service's group, $2.
# Called in an if, where bash ignores set -e inside the function: every step checks itself.
copy() {
    local dir=$1 group=$2
    local cert=$dir/fullchain.pem key=$dir/privkey.pem
    local new_cert=$dir/.fullchain.pem.new new_key=$dir/.privkey.pem.new
    local old_key=$dir/.privkey.pem.old

    rm -f "$new_cert" "$new_key" "$old_key" || return 1
    if ! install -D -o root -g root -m 0644 "$lineage/fullchain.pem" "$new_cert" ||
        ! install -D -o root -g "$group" -m 0640 "$lineage/privkey.pem" "$new_key" ||
        { [[ -e $key ]] && ! ln "$key" "$old_key"; } ||
        ! mv -f "$new_key" "$key"; then
        rm -f "$new_cert" "$new_key" "$old_key"
        return 1
    fi
    if ! mv -f "$new_cert" "$cert"; then
        # Back to the previous key (on a first issue there was none)
        if [[ -e $old_key ]]; then
            mv -f "$old_key" "$key" || echo "$dir: could not put the previous key back" >&2
        else
            rm -f "$key"
        fi
        rm -f "$new_cert"
        return 1
    fi
    rm -f "$old_key" || true
}

# Whether something listens on coturn's TLS port (tls-listening-port, 5349 by default). Without
# ss this says no, and coturn gets the restart: disruptive, but never a stale certificate.
coturn_tls_up() {
    local port
    port=$(sed -n 's/^[[:space:]]*tls-listening-port[[:space:]]*=[[:space:]]*\([0-9]*\).*/\1/p' \
        "$coturn_template" 2>/dev/null | tail -1)
    [[ -n $(ss -Hltn "sport = :${port:-5349}" 2>/dev/null) ]]
}

# A service whose copy failed is not touched: its files are still the previous pair, so a reload
# would gain nothing and coturn's restart would drop relays for nothing
if copy /etc/screensharing/tls screensharing; then
    # Reloads if running; does nothing if stopped
    systemctl try-reload-or-restart signaling-server.service || status=1
else
    echo "signaling-server: copying the certificate failed; the previous pair stays, not reloaded" >&2
    status=1
fi

if getent group turnserver >/dev/null; then
    if ! copy /etc/coturn/tls turnserver; then
        echo "coturn: copying the certificate failed; the previous pair stays, not reloaded" >&2
        status=1
    elif ! systemctl is-active --quiet coturn.service; then
        : # Stopped (or masked, before its first start): it reads the files when it starts
    elif coturn_tls_up; then
        # SIGUSR2 (does nothing if it stopped meanwhile)
        systemctl try-reload-or-restart coturn.service || status=1
    else
        # Running without its TLS listener (the files were missing at its start): only a
        # restart opens it, and it drops the relays
        echo "coturn has no TLS listener: restarting it (active relays are dropped)" >&2
        systemctl try-restart coturn.service || status=1
    fi
fi
exit "$status"
