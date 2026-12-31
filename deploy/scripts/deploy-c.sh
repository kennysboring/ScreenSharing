#!/bin/bash
# Deploy C (RUNBOOK, "Deploy C"), run as root on the server, from the directory it was sent to:
#   deploy-c.sh SERVER_NAME         installs, checks, and goes back by itself if something fails
#   deploy-c.sh SERVER_NAME back    puts back what was there before
# It replaces the signaling server, and one line of coturn's configuration. What was there is kept in
# /usr/local/lib/screensharing/before-c.
set -euo pipefail

die() { echo "ERROR: $1"; exit 1; }
D=${1:-}
[[ $D == *.* && $D != *[!A-Za-z0-9.-]* ]] || die "usage: deploy-c.sh SERVER_NAME [back]"
WHAT=${2:-install}
[[ $WHAT == install || $WHAT == back ]] || die "usage: deploy-c.sh SERVER_NAME [back]"
[ "$(id -u)" = 0 ] || die "run as root (sudo)"

HERE=$(cd "$(dirname "$0")" && pwd)
LIB=/usr/local/lib/screensharing
OLD=$LIB/before-c
BIN=/usr/local/bin/signaling-server
TEMPLATE=/etc/coturn/turnserver.conf.template
USAGE=/run/screensharing-relay
# As many as the server counts for a credential (SCREENSHARING_RELAY_CONNECTIONS_PER_VIEWER)
QUOTA=user-quota=3

healthy() {
    for _ in 1 2 3 4 5 6 7 8 9 10; do
        sleep 1
        systemctl is-active --quiet signaling-server &&
            curl -fsS -o /dev/null --max-time 5 --resolve "$D:443:127.0.0.1" "https://$D/health" 2>/dev/null &&
            return 0
    done
    return 1
}
state_of() { systemctl is-active "$1" || true; }

# Puts back what OLD has. COTURN: whether it runs in the end
put_back() {
    cp -p $OLD/signaling-server $BIN.new && mv -f $BIN.new $BIN
    cp -p $OLD/turnserver.conf.template $TEMPLATE.new && mv -f $TEMPLATE.new $TEMPLATE
    systemctl reset-failed signaling-server coturn 2>/dev/null || true
    [[ $COTURN != active ]] || systemctl restart coturn || true
    systemctl restart signaling-server || true
    healthy && [[ $(state_of coturn) == "$COTURN" ]]
}

COTURN=$(state_of coturn)
if [[ $WHAT == back ]]; then
    [[ -s $OLD/signaling-server && -s $OLD/turnserver.conf.template ]] || die "nothing kept in $OLD"
    # Once begun it goes to the end, whatever becomes of the connection
    trap '' HUP INT TERM PIPE
    put_back || die "it is all back, but something does not run: systemctl status signaling-server coturn"
    echo "coturn: $COTURN"
    echo "DEPLOY C UNDONE"
    exit 0
fi

cd "$HERE"
sha256sum -c --quiet SHA256SUMS

# What this machine is like: only what the two services use is asked for
[ -f $BIN ] || die "$BIN is not there; nothing changed"
[ -f $TEMPLATE ] || die "$TEMPLATE is not there; nothing changed"
if cmp -s signaling-server $BIN && [ "$(grep '^user-quota=' $TEMPLATE)" = $QUOTA ]; then
    echo "Already installed: nothing to do"
    exit 0
fi
systemctl is-active --quiet signaling-server || die "the signaling server is not running; nothing changed"
[[ $COTURN == active || $COTURN == inactive ]] || die "coturn is $COTURN; nothing changed"
$BIN admin usage >/dev/null || die "deploy B is not here; nothing changed"
healthy || die "https://$D/health does not answer now; nothing changed"
CUTOFF=$(state_of traffic-cutoff.timer)

back() {
    # With the connection the terminal goes too: nothing here may stop at what cannot be shown
    set +e
    trap '' HUP INT TERM PIPE
    echo "putting the previous version back"
    journalctl -u signaling-server -u coturn -n 20 --no-pager || true
    local SAID="the previous version is back, but something does not run"
    if put_back; then SAID="the new version was refused; the previous one is back"; fi
    logger -t deploy-c "$SAID"
    echo "ERROR: $SAID"
}

rm -rf $OLD
install -d -m 0700 $LIB $OLD
chmod 0755 $LIB
cp -p $BIN $OLD/signaling-server
cp -p $TEMPLATE $OLD/turnserver.conf.template
trap 'exit 1' HUP INT TERM
trap back EXIT

install -o root -g root -m 0755 signaling-server $BIN.new
mv -f $BIN.new $BIN
# The template there has this machine's addresses: only what changes
cp -p $TEMPLATE $TEMPLATE.new
{
    grep -v '^user-quota=' $OLD/turnserver.conf.template
    echo $QUOTA
} >$TEMPLATE.new
mv -f $TEMPLATE.new $TEMPLATE
systemctl restart signaling-server
healthy || die "the new version does not answer"
$BIN admin rooms || die "the admin command: rooms"

if [ "$COTURN" = active ]; then
    systemctl stop coturn
    touch $OLD/stopped
    systemctl start coturn || die "coturn does not start"
    # It is counted, and the server knows. What the coturn of before left written is no proof
    counted() { [ -n "$(find $USAGE -name '*.json' -newer $OLD/stopped)" ] && [[ $($BIN admin usage) != *WARNING* ]]; }
    for _ in $(seq 15); do
        sleep 1
        ! counted || break
    done
    counted || die "coturn runs, but nobody counts it"
    IP=$(sed -n 's/^listening-ip=//p' $TEMPLATE)
    if [ -n "$IP" ] && command -v python3 >/dev/null && command -v turnutils_uclient >/dev/null; then
        # A credential of 1 minute, for one address and port of this machine
        NAME=deploy.$(date +%s)
        C=$(python3 -c '
import base64, hashlib, hmac, sys, time
user = "%d:%s" % (time.time() + 60, sys.argv[1])
key = open("/etc/credstore/screensharing-turn-secret", "rb").read()
print(user, base64.b64encode(hmac.new(key, user.encode(), hashlib.sha1).digest()).decode())' "$NAME") ||
            die "a credential to try the relay"
        # It sends after 3 to 5 s
        SAID=$(timeout 8 turnutils_uclient -c -n 5 -u "${C% *}" -w "${C#* }" -e "$IP" -r 40000 "$IP" 2>&1 || true)
        [[ $SAID == *"tot_send_msgs=5"* ]] || die "the relay does not work"
        sleep 2
        [[ $(cat $USAGE/*.json) == *":$NAME"* ]] || die "what is relayed is not counted"
        # Ends what this opened
        systemctl restart coturn || die "coturn does not start again"
    else
        echo "NOTE: the relay was not tried (it takes python3 and turnutils_uclient)"
    fi
fi

[ "$(state_of coturn)" = "$COTURN" ] || die "coturn changed"
[ "$(state_of traffic-cutoff.timer)" = "$CUTOFF" ] || die "the traffic cutoff's timer changed"
healthy || die "the signaling server stopped"

trap - EXIT
install -m 0755 $OLD/signaling-server $LIB/signaling-server.previous || true
$BIN admin usage || true
echo "coturn: $COTURN"
[ "$COTURN" = active ] || echo "NOTE: coturn was already stopped, and was not started"
[ "$CUTOFF" = active ] || echo "WARNING: traffic-cutoff.timer is not running: nothing stops the traffic at 90 GB"
echo "DEPLOY C OK"
