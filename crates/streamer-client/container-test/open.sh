# The open mode, and the oldest version that the server takes: who gets a room, and what the others are
# told. The server starts again in each mode.
SCREENSHARING_OPEN=yes . ./common.sh
serve() { # [NAME=VALUE...]
    pkill -x signaling-serve; sleep 0.3
    env SCREENSHARING_ROOM_SECRET_FILE=/tmp/secret SCREENSHARING_ADMIN_SOCKET=/tmp/admin/sock "$@" \
        ./signaling-server >/dev/null 2>&1 &
    sleep 0.5
}
gets() { # WHAT NAME
    start ana "$2"
    check "$1" "$(live ana 8787)" yes
    kill -INT "$streamer"; gone "$streamer" >/dev/null
}
refused() { # WHAT NAME TEXT
    start ana "$2"
    check "$1" "$(gone "$streamer") $(grep -c "$3" "/tmp/$2.txt")" "yes 1"
}
NO_SECRET=1 gets "open: a room without the secret" open
gets "open: and with it" with
head -c 33 /dev/urandom | base64 | tr -d '\n' >/home/ana/secret
gets "open: and with a wrong one" wrong
serve
refused "closed: not with a wrong one" wrong2 'refused the room secret'
NO_SECRET=1 refused "closed: nor without it, and it says that one is needed" without 'wants the room secret'
cat /tmp/secret >/home/ana/secret
gets "closed: with the secret" right
serve SCREENSHARING_MIN_VERSION=0.2.0
gets "this version is new enough" new
serve SCREENSHARING_MIN_VERSION=99.0.0
refused "an old one is told" old 'takes only newer ones'
finish
