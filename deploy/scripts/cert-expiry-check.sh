#!/bin/bash
# Fails (exit 1, and a warning in the journal) when any of the certificates given expires within
# CERT_WARN_DAYS days (default 3) or cannot be read. Run by cert-expiry-check.timer on both
# copies the certbot deploy hook makes (the signaling server's and coturn's), so a copy the hook
# failed to update shows too: it keeps the older end date.
#
# The warning goes only to the journal (logger, tag cert-expiry) and the failed unit to
# `systemctl --failed`: nothing is sent anywhere. Add OnFailure= to the unit to forward it.
set -euo pipefail

days=${CERT_WARN_DAYS:-3}
(($# > 0)) || set -- /etc/screensharing/tls/fullchain.pem
status=0

for cert in "$@"; do
    if ! end=$(openssl x509 -enddate -noout -in "$cert" 2>/dev/null); then
        logger -p user.err -t cert-expiry "cannot read the certificate $cert"
        echo "cannot read the certificate $cert" >&2
        status=1
        continue
    fi
    end=${end#notAfter=}
    if openssl x509 -checkend $((days * 86400)) -noout -in "$cert" >/dev/null; then
        echo "certificate $cert valid until $end"
    else
        logger -p user.warning -t cert-expiry \
            "certificate $cert expires within $days days ($end): check certbot renew"
        echo "certificate $cert expires within $days days ($end)" >&2
        status=1
    fi
done
exit "$status"
