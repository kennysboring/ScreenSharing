# Ana streams. Bia, on the same PC, gets nothing from the panel, and neither does root.
. ./common.sh
start ana ana
check "Ana reads the link" "$(live ana 8787)" yes
check "and through an IPv6 socket" "$(ask ana link 8787 ::ffff:127.0.0.1)" yes
check "localhost leads Ana to the address" "$(ask ana get 8787 / localhost:8787)" "307 http://127.0.0.1:8787"
check "and has nothing itself" "$(ask ana get 8787 /api/status localhost:8787)" 403
ask ana token 8787 /tmp/token; chmod 644 /tmp/token
# 404: let in, and there is no sound to change in this run
check "Ana's page changes the sound" "$(ask ana change 8787 /tmp/token)" 404
for who in bia root; do
    check "$who, IPv4" "$(ask $who link 8787)" closed
    check "$who, IPv4 through an IPv6 socket" "$(ask $who link 8787 ::ffff:127.0.0.1)" closed
    check "$who, the page" "$(ask $who get 8787 / 127.0.0.1:8787)" closed
    check "$who, a change with Ana's own token" "$(ask $who change 8787 /tmp/token)" closed
done
# IPv6 works here, or its absence would say nothing
as bia python3 -m http.server --bind ::1 9000 --directory /usr/share >/dev/null 2>&1 & six=$!
for _ in $(seq 50); do [ "$(ask bia get 9000 / x ::1)" = 200 ] && break; sleep 0.1; done
check "IPv6 works in this container" "$(ask bia get 9000 / x ::1)" 200
kill $six
for who in ana bia; do
    check "$who, IPv6: the panel is not there" "$(ask $who link 8787 ::1)" "nobody listens"
done
# Bia's connections come and go: hers are all refused, and none of Ana's is
ask bia churn 8787 8 >/tmp/bia & a=$!
ask bia churn 8787 8 >/tmp/bia2 & b=$!
check "Ana, 1000 times meanwhile" "$(ask ana many 8787 1000)" 200
wait $a $b
check "Bia, all that time" "$(cat /tmp/bia /tmp/bia2 | sort -u)" closed
check "told once" "$(grep -c 'refused a connection' /tmp/ana.txt)" 1
kill -INT "$streamer"
check "it ends" "$(gone "$streamer")" yes
finish
