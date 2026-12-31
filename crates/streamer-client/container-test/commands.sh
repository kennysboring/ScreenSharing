# Ana commands from the panel (--panel). Bia, on the same PC, and root cannot, even with Ana's token.
. ./common.sh
start ana ana --panel --source file
for _ in $(seq 50); do [ "$(ask ana get 8787 /api/status 127.0.0.1:8787)" = 200 ] && break; sleep 0.1; done
ask ana token 8787 /tmp/token; chmod 644 /tmp/token
begin='{"turn":0,"act":{"start":{"mode":"game","sound":false}}}'
for who in bia root; do
    check "$who starts nothing" "$(ask $who order 8787 /tmp/token "$begin")" closed
    check "$who does not close it" "$(ask $who order 8787 /tmp/token '{"turn":0,"act":{"quit":{"confirmed":true}}}')" closed
done
check "nothing started" "$(ask ana link 8787)" "no link yet"
check "Ana starts" "$(ask ana order 8787 /tmp/token "$begin")" 204
check "the same click again" "$(ask ana order 8787 /tmp/token "$begin")" 409
check "there is a link" "$(live ana 8787)" yes
check "not closed without a yes" "$(ask ana order 8787 /tmp/token '{"turn":1,"act":{"quit":{"confirmed":false}}}')" 409
check "Ana stops" "$(ask ana order 8787 /tmp/token '{"turn":1,"act":"stop"}')" 204
check "Ana closes it" "$(ask ana order 8787 /tmp/token '{"turn":0,"act":{"quit":{"confirmed":false}}}')" 204
check "it ends" "$(gone "$streamer")" yes
finish
