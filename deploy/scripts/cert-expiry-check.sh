#!/bin/bash
# Fails (exit 1, and a warning in the journal) when the certificate expires within
# CERT_WARN_DAYS days (default 3) or cannot be read. Run by cert-expiry-check.timer; a failed
# unit shows in `systemctl --failed`, and OnFailure= can forward it to any notifier.
set -euo pipefail

cert=${1:-/etc/screensharing/tls/fullchain.pem}
days=${CERT_WARN_DAYS:-3}

if ! end=$(openssl x509 -enddate -noout -in "$cert" 2>/dev/null); then
    logger -p user.err -t cert-expiry "cannot read the certificate $cert"
    echo "cannot read the certificate $cert" >&2
    exit 1
fi
end=${end#notAfter=}

if openssl x509 -checkend $((days * 86400)) -noout -in "$cert" >/dev/null; then
    echo "certificate valid until $end"
else
    logger -p user.warning -t cert-expiry \
        "certificate $cert expires within $days days ($end): check certbot renew"
    echo "certificate $cert expires within $days days ($end)" >&2
    exit 1
fi
