#!/bin/bash
# Checks the running coturn from the machine itself, before its ports open in the firewall:
#   coturn-check.sh SERVER_NAME
# Run as root. Exits 1 at the first check that fails. The last step restarts coturn, to free the
# allocations of its own test clients: active relays are dropped.
set -euo pipefail

name=${1:?usage: coturn-check.sh SERVER_NAME}
template=/etc/coturn/turnserver.conf.template
running=/run/coturn-screensharing/turnserver.conf
secret=/etc/credstore/screensharing-turn-secret

fail() {
    echo "FAILED: $1" >&2
    exit 1
}

((EUID == 0)) || fail "run as root"
private_ip=$(sed -n 's/^listening-ip=//p' "$template")
[[ -n $private_ip ]] || fail "no listening-ip in $template"
systemctl is-active --quiet coturn.service || fail "coturn is not running"
systemctl is-active --quiet traffic-cutoff.timer || fail "traffic-cutoff.timer is not running"

# coturn's listeners. (It also opens UDP 5349, DTLS, which the firewall keeps closed.)
tcp=$(ss -Hltnp | awk '/"turnserver"/ {print $4}' | sort -u | tr '\n' ' ')
[[ $tcp == "$private_ip:3478 $private_ip:5349 " ]] || fail "unexpected coturn TCP ports: $tcp"
udp=$(ss -Hlunp)
awk '/"turnserver"/ {print $4}' <<<"$udp" | grep -xF "$private_ip:3478" >/dev/null ||
    fail "coturn does not listen on UDP 3478"

# Relayed clients reach the machine's own private address, so no other UDP socket may listen
# outside loopback, but the DHCP client's (port 68)
others=$(awk '!/"turnserver"/ && $4 !~ /^(127\.|\[::1\])/ && $4 !~ /:68$/ {print $4, $6}' <<<"$udp")
[[ -z $others ]] || fail "UDP sockets reachable through the relay:
$others
Stop each one or bind it to loopback (0.0.0.0:5355 is systemd-resolved's LLMNR: install
resolved-screensharing.conf)"

# The CLI, and the file that holds the secret
grep -qx no-cli "$running" || fail "no-cli is missing"
grep -qx relay-threads=1 "$running" || fail "relay-threads=1 is missing"
[[ -z $(ss -Hltn 'sport = :5766') ]] || fail "the CLI is listening"
[[ $(stat -c '%a %U' "$running") == "600 turnserver" ]] || fail "mode or owner of $running"

# The certificate on the TLS port, for a domain or for an IP
verify=(-servername "$name" -verify_hostname "$name")
[[ $name =~ ^[0-9.]+$ ]] && verify=(-verify_ip "$name")
openssl s_client -connect "$private_ip:5349" "${verify[@]}" -verify_return_error </dev/null 2>/dev/null |
    grep 'Verify return code: 0 (ok)' || fail "the certificate on TCP 5349"

# The relay's own firewall rules, and the count of what it sends
nft list table inet screensharing_relay >/dev/null 2>&1 || fail "the firewall table screensharing_relay"
sleep 6
[[ -n $(find /run/screensharing-relay -name '*.json' -newermt '-10 seconds') ]] ||
    fail "nobody counts the relay's traffic"

# denied-peer-ip, with a TURN client. A credential of 2 minutes for each target: the allocations
# outlive the client and would use up user-quota
relay_to() {
    local credential
    credential=$(python3 -c '
import base64, hashlib, hmac, sys, time
secret = open(sys.argv[2], "rb").read()
user = "%d:check-%s" % (time.time() + 120, sys.argv[1])
print(user, base64.b64encode(hmac.new(secret, user.encode(), hashlib.sha1).digest()).decode())
' "$1" "$secret")
    timeout 5 turnutils_uclient -c -n 1 -u "${credential% *}" -w "${credential#* }" \
        -e "$1" -r 40000 "$private_ip" 2>&1 || true
}
for peer in 169.254.169.254 10.255.255.254 172.31.0.2 192.168.0.1 127.0.0.1; do
    out=$(relay_to "$peer")
    [[ $out == *"403 (Forbidden IP)"* ]] || fail "peer $peer was not refused"
    echo "peer $peer refused (403)"
done
# The control: the machine's own address is allowed, so the 403s above come from the rules
out=$(relay_to "$private_ip")
[[ $out == *"Total connect time"* ]] || fail "the control peer did not connect"

systemctl restart coturn.service
systemctl is-active --quiet coturn.service || fail "coturn did not come back"
echo "coturn-check: OK"
