# The administrator closes a room, or blocks its address: the program says so and ends, and does not
# make another by itself.
PORT=3001 export PORT
. ./common.sh
python3 count.py /tmp/asked &
admin() { SCREENSHARING_ADMIN_SOCKET=/tmp/admin/sock ./signaling-server admin "$@"; }
number() { admin rooms | awk 'NR == 2 {print $1}'; }
asked() { grep -c "$1" /tmp/asked || true; }
start ana ana
check "there is a link" "$(live ana 8787)" yes
check "the list has the room, and where it is from" "$(admin rooms | awk 'NR == 2 {print $3, $NF}')" "0 127.0.0.2"
check "and no id" "$(admin rooms | grep -cE '[0-9a-f]{8}-' || true)" 0
check "Ana cannot ask" "$(as ana env SCREENSHARING_ADMIN_SOCKET=/tmp/admin/sock ./signaling-server admin rooms 2>&1)" "only root may do this (sudo)"
check "it is closed" "$(admin close "$(number)" | grep -c closed)" 1
check "it ends by itself" "$(gone "$streamer")" yes
check "it is told why" "$(grep -c "administrator ended the transmission" /tmp/ana.txt)" 1
sleep 5
check "no room after that" "$(admin rooms)" "no rooms"
check "made once" "$(asked 'POST /rooms$')" 1
check "it did not come back to it" "$(asked 'GET /ws/host')" 1

# Its address blocked
made=$(asked 'POST /rooms$')
start ana again
check "it transmits again" "$(live ana 8787)" yes
check "blocked" "$(admin block 127.0.0.2 --for 1h | grep -c 'rooms closed: 1')" 1
check "it ends by itself" "$(gone "$streamer")" yes
check "it is told why" "$(grep -c 'blocked this address' /tmp/again.txt)" 1
check "no room" "$(admin rooms)" "no rooms"
check "nor asked for" "$(($(asked 'POST /rooms$') - made))" 1
start ana third
check "a new one gets no room" "$(gone "$streamer") $(admin rooms)" "yes no rooms"
check "and is told why" "$(grep -c 'blocked this address' /tmp/third.txt)" 1
check "until it is unblocked" "$(admin unblock 127.0.0.2)" "127.0.0.2 unblocked"
start ana fourth
check "then it does" "$(live ana 8787)" yes
finish
