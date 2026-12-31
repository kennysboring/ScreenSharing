#!/bin/bash
# Deploy B (RUNBOOK, "Deploy B"), run as root on the server, from the directory it was sent to:
#   deploy-b.sh SERVER_NAME         installs, checks, and goes back by itself if something fails
#   deploy-b.sh SERVER_NAME back    puts back what was there before
# What was there is kept in /usr/local/lib/screensharing/before-b.
set -euo pipefail

die() { echo "ERROR: $1"; exit 1; }
D=${1:-}
[[ $D == *.* && $D != *[!A-Za-z0-9.-]* ]] || die "usage: deploy-b.sh SERVER_NAME [back]"
WHAT=${2:-install}
[[ $WHAT == install || $WHAT == back ]] || die "usage: deploy-b.sh SERVER_NAME [back]"
[ "$(id -u)" = 0 ] || die "run as root (sudo)"

HERE=$(cd "$(dirname "$0")" && pwd)
LIB=/usr/local/lib/screensharing
OLD=$LIB/before-b
BIN=/usr/local/bin/signaling-server
UNITS=/etc/systemd/system
TEMPLATE=/etc/coturn/turnserver.conf.template
STATE=/var/lib/screensharing
USAGE=/run/screensharing-relay
# Replaced, and new with this deploy
FILES="signaling-server signaling-server.service traffic-cutoff.service coturn-screensharing.conf coturn-config.sh coturn-check.sh turnserver.conf.template"
ADDED="coturn-start.sh relay-stop.sh relay.nft"
place() {
    case $1 in
    signaling-server) echo $BIN ;;
    *.sh) echo "$LIB/$1" ;;
    coturn-screensharing.conf) echo $UNITS/coturn.service.d/screensharing.conf ;;
    turnserver.conf.template) echo $TEMPLATE ;;
    relay.nft) echo /etc/screensharing/relay.nft ;;
    *) echo "$UNITS/$1" ;;
    esac
}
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
    local F
    systemctl stop traffic-cutoff.timer || true
    for F in $FILES $ADDED; do
        if [ -e "$OLD/$F" ]; then cp -p "$OLD/$F" "$(place "$F").new" && mv -f "$(place "$F").new" "$(place "$F")"
        else rm -f "$(place "$F")"; fi
    done
    systemctl daemon-reload
    systemctl reset-failed signaling-server coturn traffic-cutoff.service 2>/dev/null || true
    nft delete table inet screensharing_relay 2>/dev/null || true
    [[ $COTURN != active ]] || systemctl restart coturn || true
    systemctl restart signaling-server || true
    # The version before does not remove its old days
    [ -e $OLD/relay-stop.sh ] || rm -rf $STATE/signaling/record $USAGE
    systemctl start traffic-cutoff.timer || true
    healthy && [[ $(state_of coturn) == "$COTURN" ]]
}

COTURN=$(state_of coturn)
if [[ $WHAT == back ]]; then
    [ -s $OLD/turnserver.conf.template ] || die "nothing kept in $OLD"
    # Once begun it goes to the end, whatever becomes of the connection
    trap '' HUP INT TERM PIPE
    put_back || die "it is all back, but something does not run: systemctl status signaling-server coturn"
    echo "coturn: $COTURN"
    echo "DEPLOY B UNDONE"
    exit 0
fi

cd "$HERE"
sha256sum -c --quiet SHA256SUMS
SAME=yes
for F in signaling-server signaling-server.service coturn-screensharing.conf coturn-config.sh $ADDED; do
    cmp -s "$F" "$(place "$F")" || SAME=no
done
if [ $SAME = yes ]; then echo "Already installed: nothing to do"; exit 0; fi

# What this machine is like
for F in $FILES; do [ -f "$(place "$F")" ] || die "$(place "$F") is not there; nothing changed"; done
systemctl is-active --quiet signaling-server || die "the signaling server is not running; nothing changed"
systemctl is-active --quiet traffic-cutoff.timer || die "traffic-cutoff.timer is not running; nothing changed"
[[ $COTURN == active || $COTURN == inactive ]] || die "coturn is $COTURN; nothing changed"
$BIN admin rooms >/dev/null || die "deploy A is not here; nothing changed"
IFACE=$(sed -n 's/^Environment=TRAFFIC_IFACE=//p' $UNITS/traffic-cutoff.service)
[ -n "$IFACE" ] && [ -e "/sys/class/net/$IFACE/statistics/tx_bytes" ] || die "no TRAFFIC_IFACE; nothing changed"
IP=$(sed -n 's/^listening-ip=//p' $TEMPLATE)
[ -n "$IP" ] || die "no listening-ip in coturn's template; nothing changed"
[ "$(grep -cxE 'min-port=49160|max-port=49200' $TEMPLATE)" = 2 ] || die "other relay ports; nothing changed"
[[ $(turnserver --version 2>/dev/null | tail -n 1) == 4.6.1* ]] || die "coturn is not 4.6.1, whose log this reads; nothing changed"
sent() { cut -d' ' -f2 "$STATE/traffic/$(date -u +%Y-%m)"; }
SENT=$(sent)

# The firewall's command: a program, and a service of its own that stays off
if [ ! -x /usr/sbin/nft ]; then
    export DEBIAN_FRONTEND=noninteractive
    { apt-get -q update && apt-get -qy install --no-install-recommends nftables; } >/run/deploy-b.apt 2>&1 ||
        { tail -n 5 /run/deploy-b.apt; die "nftables does not install; nothing changed"; }
fi
rules() { nft list ruleset | sed '/^table inet screensharing_relay {/,/^}/d' | sed 's/counter packets [0-9]* bytes [0-9]*/counter/' | sha256sum; }
RULES=$(rules)
nft -c -f relay.nft || die "the firewall refuses the rules; nothing changed"

back() {
    # With the connection the terminal goes too: nothing here may stop at what cannot be shown
    set +e
    trap '' HUP INT TERM PIPE
    echo "putting the previous version back"
    journalctl -u signaling-server -u coturn -u traffic-cutoff -n 20 --no-pager || true
    local SAID="the previous version is back, but something does not run"
    if put_back; then SAID="the new version was refused; the previous one is back"; fi
    logger -t deploy-b "$SAID"
    echo "ERROR: $SAID"
}

rm -rf $OLD
install -d -m 0700 $OLD
for F in $FILES $ADDED; do [ ! -e "$(place "$F")" ] || cp -p "$(place "$F")" "$OLD/$F"; done
trap 'exit 1' HUP INT TERM
trap back EXIT

systemctl stop traffic-cutoff.timer
for F in $FILES $ADDED; do
    TO=$(place "$F")
    case $F in signaling-server | *.sh) M=0755 ;; *) M=0644 ;; esac
    case $F in
    turnserver.conf.template)
        # The one there has this machine's addresses: only what changes
        cp -p $TEMPLATE "$TO.new"
        {
            grep -vxE 'syslog|verbose|log-file=.*|relay-threads=.*|new-log-timestamp.*' "$OLD/$F"
            printf '\n# Deploy B: the log is how the relay is counted (see the template in the repository)\n'
            printf 'log-file=stdout\nverbose\nrelay-threads=1\n'
        } >"$TO.new"
        ;;
    *)
        install -o root -g root -m $M "$F" "$TO.new"
        [ "$F" != traffic-cutoff.service ] || sed -i \
            -e "s/^Environment=TRAFFIC_IFACE=.*/Environment=TRAFFIC_IFACE=$IFACE/" \
            -e "s/^Environment=TRAFFIC_LIMIT_GB=.*/$(grep -m 1 '^Environment=TRAFFIC_LIMIT_GB=' "$OLD/$F")/" \
            -e "s/^Environment=TRAFFIC_WEB_LIMIT_GB=.*/$(grep -m 1 '^Environment=TRAFFIC_WEB_LIMIT_GB=' "$OLD/$F")/" "$TO.new"
        ;;
    esac
    mv -f "$TO.new" "$TO"
done
systemctl daemon-reload
systemctl restart signaling-server
healthy || die "the new version does not answer"
$BIN admin rooms || die "the admin command"
[ "$(stat -c '%U %a' $STATE/signaling/record)" = "screensharing 700" ] || die "who can read the record"

if [ "$COTURN" = active ]; then
    # What is found there is from now on
    systemctl stop coturn
    rm -rf $USAGE
    systemctl start coturn || die "coturn does not start"
    # It is counted, and the server knows
    for _ in $(seq 15); do
        sleep 1
        SAID=$($BIN admin usage) || die "the admin command: usage"
        [[ $SAID == *WARNING* ]] || break
    done
    [[ $SAID != *WARNING* ]] || die "coturn runs, but nobody counts it"
    # A credential of 1 minute, for one address and port of this machine
    relay_to() { # PORT
        local C
        C=$(python3 -c '
import base64, hashlib, hmac, sys, time
user = "%d:deploy-%s" % (time.time() + 60, sys.argv[1])
key = open("/etc/credstore/screensharing-turn-secret", "rb").read()
print(user, base64.b64encode(hmac.new(key, user.encode(), hashlib.sha1).digest()).decode())' "$1")
        # It sends after 3 to 5 s
        timeout 8 turnutils_uclient -c -n 5 -u "${C% *}" -w "${C#* }" -e "$IP" -r "$1" "$IP" 2>&1 || true
    }
    refused() { nft list chain inet screensharing_relay output | sed -n 's/.*dport < 1024 counter packets \([0-9]*\) .*/\1/p'; }
    [[ $(relay_to 40000) == *"tot_send_msgs=5"* ]] || die "the relay does not work"
    [ "$(refused)" = 0 ] || die "the firewall refuses what it should not"
    relay_to 1023 >/dev/null
    [ "$(refused)" -gt 0 ] || die "the relay reaches ports below 1024"
    sleep 2
    [[ $(cat $USAGE/*.json) == *:deploy-40000* ]] || die "what is relayed is not counted"
    # Ends what these checks opened
    systemctl restart coturn || die "coturn does not start again"
fi

# Nothing else of the machine: the other rules, names, and the month's count
[ "$(rules)" = "$RULES" ] || die "other firewall rules changed"
getent ahostsv4 "$D" >/dev/null || die "names are not found"
systemctl start traffic-cutoff.service || die "the traffic cutoff"
systemctl restart traffic-cutoff.timer
systemctl is-active --quiet traffic-cutoff.timer || die "the cutoff's timer"
[ "$(sent)" -ge "$SENT" ] || die "the month's traffic count was lost"
[ "$(state_of coturn)" = "$COTURN" ] || die "coturn changed"
healthy || die "the signaling server stopped"
[ "$(systemctl show -p Result --value traffic-cutoff.service)" = success ] || die "the traffic cutoff failed"

trap - EXIT
rm -f $LIB/signaling-server.previous
install -m 0755 $OLD/signaling-server $LIB/signaling-server.previous
$BIN admin usage
echo "coturn: $COTURN"
[ "$COTURN" = active ] || echo "NOTE: coturn was already stopped, and was not started"
echo "DEPLOY B OK"
