# The administrator closes a room, or blocks its address: the program does not make another by itself,
# and does not insist. With WHOLE=1, until it ends by itself, 10 minutes later.
PORT=3001 export PORT
. ./common.sh
python3 count.py /tmp/asked &
admin() { SCREENSHARING_ADMIN_SOCKET=/tmp/admin/sock ./signaling-server admin "$@"; }
number() { admin rooms | awk 'NR == 2 {print $1}'; }
asked() { grep -c "$1" /tmp/asked || true; }
start ana ana
check "there is a link" "$(live ana 8787)" yes
check "the list has the room, and where it is from" "$(admin rooms | awk 'NR == 2 {print $3, $4}')" "0 127.0.0.2"
check "and no id" "$(admin rooms | grep -cE '[0-9a-f]{8}-' || true)" 0
check "Ana cannot ask" "$(as ana env SCREENSHARING_ADMIN_SOCKET=/tmp/admin/sock ./signaling-server admin rooms 2>&1)" "only root may do this (sudo)"
check "it is closed" "$(admin close "$(number)" | grep -c closed)" 1
sleep 40
check "no room 40 s later" "$(admin rooms)" "no rooms"
check "made once" "$(asked 'POST /rooms$')" 1
check "it is told why" "$(grep -c 'ended by the administrator' /tmp/ana.txt)" 1
tries=$(asked 'GET /ws/host')
check "few tries: $tries" "$((tries <= 9))" 1
if [ -n "${WHOLE:-}" ]; then
    for _ in $(seq 600); do alive "$streamer" || break; sleep 1; done
    check "it ends by itself" "$(gone "$streamer")" yes
    echo "  at $(tail -1 /tmp/asked), $(asked 'GET /ws/host') tries in all"
    check "still made once" "$(asked 'POST /rooms$')" 1
    tail -2 /tmp/ana.txt | sed 's/^/  | /'
    finish
fi
kill -INT "$streamer"
check "and stops when told" "$(gone "$streamer")" yes

# Its address blocked, nothing answers it at all
made=$(asked 'POST /rooms$')
start ana again
check "it transmits again" "$(live ana 8787)" yes
check "blocked" "$(admin block 127.0.0.2 --for 1h | grep -c 'rooms closed: 1')" 1
sleep 20
check "no room 20 s later" "$(admin rooms)" "no rooms"
check "nor asked for" "$(($(asked 'POST /rooms$') - made))" 1
kill -INT "$streamer"
check "and stops when told" "$(gone "$streamer")" yes
start ana third
check "a new one gets no room" "$(gone "$streamer") $(admin rooms)" "yes no rooms"
tail -1 /tmp/third.txt | sed 's/^/  | /'
check "until it is unblocked" "$(admin unblock 127.0.0.2)" "127.0.0.2 unblocked"
start ana fourth
check "then it does" "$(live ana 8787)" yes
finish
