# Two people of one system, the signaling server, and what the scenarios share. Nothing of a room
# (its link, its id) is printed: only what was checked.
useradd -m ana
useradd -m bia
umask 077
mkdir /tmp/admin
head -c 33 /dev/urandom | base64 | tr -d '\n' >/tmp/secret
for who in ana bia; do install -o $who -m 600 /tmp/secret /home/$who/secret; done
# 10 places, all for this one address, and rooms made as often as the scenarios like
SCREENSHARING_ROOM_SECRET_FILE=/tmp/secret SCREENSHARING_ADMIN_SOCKET=/tmp/admin/sock \
    SCREENSHARING_MAX_ROOMS=${MAX_ROOMS:-10} SCREENSHARING_MAX_ROOMS_PER_IP=${MAX_ROOMS_PER_IP:-10} \
    SCREENSHARING_RATE_ROOMS=${RATE_ROOMS:-1000:1000/s} SCREENSHARING_RATE_CONNECTIONS=1000:1000/s \
    SCREENSHARING_RATE_REQUESTS=1000:1000/s ./signaling-server >/dev/null 2>&1 &
umask 022
failures=0
check() { # WHAT GOT EXPECTED
    if [ "$2" = "$3" ]; then echo "  ok   $1"; else echo "  FAIL $1: got '$2', not '$3'"; failures=$((failures + 1)); fi
}
as() { runuser -u "$1" -- "${@:2}"; }
# With NO_SECRET=1, without the room secret. Runs in the background, its output in /tmp/NAME.txt; its PID in $streamer
start() { # WHO NAME [OPTION...]
    local secret=(SCREENSHARING_ROOM_SECRET_FILE="/home/$1/secret")
    [ -z "${NO_SECRET:-}" ] || secret=(-u SCREENSHARING_ROOM_SECRET_FILE)
    as "$1" env "${secret[@]}" HOME="/home/$1" \
        sh -c 'echo $$ >"/tmp/$0.pid"; exec ./streamer-client 127.0.0.1:${PORT:-3000} "$@"' "$2" "${@:3}" >"/tmp/$2.txt" 2>&1 &
    for _ in $(seq 50); do [ -s "/tmp/$2.pid" ] && break; sleep 0.02; done
    streamer=$(cat "/tmp/$2.pid"); rm "/tmp/$2.pid"
}
ask() { as "$1" python3 ask.py "${@:2}"; }
# Until WHO reads a room's link on PORT, 5 s at most
live() { # WHO PORT
    for _ in $(seq 50); do [ "$(ask "$1" link "$2")" = yes ] && { echo yes; return; }; sleep 0.1; done
    echo no
}
# Not waited for by its parent yet, a process that ended is still there: a zombie
alive() { grep -q '^State:[[:space:]]*[^ZX[:space:]]' "/proc/$1/status" 2>/dev/null; }
gone() { for _ in $(seq 100); do alive "$1" || { echo yes; return; }; sleep 0.05; done; echo no; }
finish() { echo "$failures failures"; exit $((failures > 0)); }
sleep 0.5
