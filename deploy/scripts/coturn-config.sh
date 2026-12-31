#!/bin/bash
# coturn's ExecStartPre (see coturn-screensharing.conf): writes the configuration coturn reads,
# the repository template plus static-auth-secret, into the service's private runtime
# directory. coturn has no option to read the secret from a file; this way it never sits in
# /etc in the clear, in a command line or in the repository. The secret comes from systemd's
# LoadCredential=turn-secret (the same file the signaling server reads).
set -euo pipefail
umask 077

template=${1:-/etc/coturn/turnserver.conf.template}
out=${2:-/run/coturn-screensharing/turnserver.conf}
secret_file=${CREDENTIALS_DIRECTORY:?needs LoadCredential=turn-secret:...}/turn-secret

secret=$(<"$secret_file")
if ((${#secret} < 32)) || [[ $secret == *[[:space:]]* ]]; then
    echo "turn secret: at least 32 characters, no spaces" >&2
    exit 1
fi
if grep -q '^[[:space:]]*static-auth-secret' "$template"; then
    echo "$template must not contain static-auth-secret" >&2
    exit 1
fi

# coturn puts the usernames of strangers in its log, line breaks and all. Its own lines begin with this
# key, which only the meter knows (as the format of their time: hexadecimal, nothing in it is a date)
key=$(od -An -N16 -tx1 /dev/urandom | tr -d ' \n')
((${#key} == 32)) || exit 1

{
    cat "$template"
    printf '\n# Added at start from the turn-secret credential\nstatic-auth-secret=%s\n' "$secret"
    printf 'new-log-timestamp\nnew-log-timestamp-format=%s\n' "$key"
} >"$out.tmp"
mv "$out.tmp" "$out"
