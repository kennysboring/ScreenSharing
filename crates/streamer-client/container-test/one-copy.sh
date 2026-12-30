# One copy per user, however it is opened, and each user's panel on a port of its own.
. ./common.sh
open="the program is already open on this PC"

start ana terminal; first=$streamer
check "Ana's, from a terminal" "$(live ana 8787)" yes
# As from an icon: another session, and none of the terminal's environment
as ana env -i PATH="$PATH" HOME=/tmp XDG_STATE_HOME=/tmp/state XDG_RUNTIME_DIR=/tmp/run \
    SCREENSHARING_ROOM_SECRET_FILE=/home/ana/secret setsid -w ./streamer-client 127.0.0.1:3000 >/tmp/icon.txt 2>&1
check "a second one, from an icon, does not run" $? 1
check "and says where the panel is" "$(cat /tmp/icon.txt)" "$open: its panel is at http://127.0.0.1:8787. Only one runs at a time"
check "the first goes on" "$(ask ana link 8787)" yes

start bia bia; other=$streamer
check "Bia's runs beside it, on the next port" "$(live bia 8788)" yes
check "told" "$(grep -c 'usual address: it is at http://127.0.0.1:8788$' /tmp/bia.txt)" 1
check "Ana does not read Bia's" "$(ask ana link 8788)" closed
check "nor Bia Ana's" "$(ask bia link 8787)" closed
check "on it, the usual port's Host does not count" "$(ask bia get 8788 / 127.0.0.1:8787)" 403
kill -INT $other
check "Bia's ends" "$(gone $other)" yes

kill -STOP $first
start ana hung
check "one that hangs still counts" "$(gone $streamer) $(grep -c "$open" /tmp/hung.txt)" "yes 1"
kill -KILL $first
check "killed" "$(gone $first)" yes
check "its port is still written" "$(cat /home/ana/.local/state/screen-sharing/running)" 8787
start ana again; first=$streamer
check "and does not count: the next one runs" "$(live ana 8787)" yes
kill -INT $first
check "it ends" "$(gone $first)" yes

# The number of a live process, or anything, says nothing
echo $$ >/home/ana/.local/state/screen-sharing/running
for n in $(seq 20); do start ana "race$n"; done
sleep 1
check "of 20 at once, 19 are refused" "$(cat /tmp/race*.txt | grep -c "$open")" 19
check "and one runs" "$(pgrep -cu ana -r R,S,D,T -x streamer-client)" 1
check "with its panel" "$(live ana 8787)" yes
pkill -INT -u ana -x streamer-client; sleep 1

as bia python3 -m http.server --bind 127.0.0.1 8787 --directory /usr/share >/dev/null 2>&1 & taken=$!
for _ in $(seq 50); do [ "$(ask bia get 8787 / x)" = 200 ] && break; sleep 0.1; done
start ana moved
check "with the usual port taken, Ana's is on the next" "$(live ana 8788)" yes
check "the room's line too" "$(grep -c 'local panel: http://127.0.0.1:8788$' /tmp/moved.txt)" 1
kill -INT "$streamer" $taken
check "it ends too" "$(gone "$streamer")" yes
finish
