# The room closes with the program: 15 in a row where the server has 10 places, and only its owner
# closes it. With OLD_SERVER, a server from before that request: the program ends all the same.
. ./common.sh
secret="Authorization: Bearer $(cat /tmp/secret)"
server=http://127.0.0.1:3000
code() { curl -s -o /dev/null -w '%{http_code}' "$@"; }
# Free places, by making rooms until there are none; closes them again
places() {
    local n=0 made
    : >/tmp/made
    while made=$(curl -sf -X POST -H "$secret" $server/rooms); do echo "$made" >>/tmp/made; n=$((n + 1)); done
    while read -r made; do
        curl -s -o /dev/null -X DELETE -H "Authorization: Bearer $(field hostToken "$made")" "$server/rooms/$(field roomId "$made")"
    done </tmp/made
    echo $n
}
field() { sed -E "s/.*\"$1\":\"([^\"]*)\".*/\1/" <<<"$2"; }

if [ -z "${OLD_SERVER:-}" ]; then
    check "10 places" "$(places)" 10
    room=$(curl -sf -X POST -H "$secret" $server/rooms); other=$(curl -sf -X POST -H "$secret" $server/rooms)
    url=$server/rooms/$(field roomId "$room")
    check "without a token, not closed" "$(code -X DELETE "$url")" 401
    check "nor with the secret that makes rooms" "$(code -X DELETE -H "$secret" "$url")" 401
    check "nor by another room's host" "$(code -X DELETE -H "Authorization: Bearer $(field hostToken "$other")" "$url")" 401
    check "its host closes it" "$(code -X DELETE -H "Authorization: Bearer $(field hostToken "$room")" "$url")" 204
    check "once" "$(code -X DELETE -H "Authorization: Bearer $(field hostToken "$room")" "$url")" 404
    curl -s -o /dev/null -X DELETE -H "Authorization: Bearer $(field hostToken "$other")" "$server/rooms/$(field roomId "$other")"
fi
lives=0; ends=0; slowest=0; signals=(INT TERM)
for n in $(seq 15); do
    start ana "run$n"
    [ "$(live ana 8787)" = yes ] || break
    lives=$((lives + 1))
    from=$(date +%s%N)
    kill -"${signals[n % 2]}" "$streamer"
    [ "$(gone "$streamer")" = yes ] && ends=$((ends + 1))
    took=$((($(date +%s%N) - from) / 1000000)); [ $took -gt $slowest ] && slowest=$took
done
echo "  slowest end: $slowest ms"
if [ -n "${OLD_SERVER:-}" ]; then
    check "with the old server the 11th finds no place, as before" "$lives $ends" "10 10"
    check "and is told" "$(cat "/tmp/run$n.txt" | grep -c 'all rooms are full')" 1
else
    check "15 in a row, all with a room, all ended" "$lives $ends" "15 15"
    check "every place is free" "$(places)" 10
    # Without a word: the room stays for its grace period
    start ana killed; live ana 8787 >/dev/null
    kill -KILL "$streamer"; gone "$streamer" >/dev/null
    check "after a kill -9 the room is still there" "$(places)" 9
fi
check "nothing was said to be wrong" "$(cat /tmp/run?.txt /tmp/run10.txt | grep -c 'did not confirm')" 0
finish
