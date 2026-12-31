#!/bin/bash
# Tests traffic-cutoff.sh with a pretended counter, month and systemctl: nothing of the machine is
# touched. Run it as anybody: deploy/tests/traffic-cutoff-test.sh
set -euo pipefail
script=$(cd "$(dirname "$0")/../scripts" && pwd)/traffic-cutoff.sh
dir=$(mktemp -d)
trap 'rm -rf "$dir"' EXIT
mkdir -p "$dir/bin" "$dir/net/eth/statistics" "$dir/units"

# A unit is a file with its state; what cannot start has a file NAME.broken
cat >"$dir/bin/systemctl" <<'F'
#!/bin/bash
unit=$DIR/units/${!#}
case $1 in
is-active) cat "$unit"; [[ $(<"$unit") == active ]] ;;
is-enabled) cat "$unit.enabled" ;;
stop) echo "stop ${!#}" >>"$DIR/calls"; echo inactive >"$unit" ;;
start)
    echo "start ${!#}" >>"$DIR/calls"
    if [[ -e $unit.broken ]]; then echo failed >"$unit"; exit 1; fi
    echo active >"$unit"
    ;;
esac
F
printf '#!/bin/bash\necho "${!#}" >>"$DIR/log"\n' >"$dir/bin/logger"
printf '#!/bin/bash\n[[ $* == "-u +%%Y-%%m" ]] && cat "$DIR/month"\n' >"$dir/bin/date"
chmod +x "$dir"/bin/*
export DIR=$dir PATH=$dir/bin:$PATH
export TRAFFIC_IFACE=eth TRAFFIC_SYSFS=$dir/net TRAFFIC_STATE_DIR=$dir/state

failures=0
expect() { # WHAT GOT EXPECTED
    if [[ $2 == "$3" ]]; then echo "  ok   $1"; else
        echo "  FAIL $1: got '$2', not '$3'"
        failures=$((failures + 1))
    fi
}
fresh() {
    rm -rf "$dir/state" "$dir/calls" "$dir/log" "$dir"/units/*
    for unit in coturn signaling-server; do
        echo active >"$dir/units/$unit.service"
        echo enabled >"$dir/units/$unit.service.enabled"
    done
    echo 2026-12 >"$dir/month"
    : >"$dir/calls"
    sent 0
}
# The interface's counter, in MB since boot; and a run
sent() { echo "$(($1 * 1000000))" >"$dir/net/eth/statistics/tx_bytes"; bash "$script" || true; }
units() { echo "$(<"$dir/units/coturn.service") $(<"$dir/units/signaling-server.service")"; }
total() { cut -d' ' -f2 "$dir/state/$(<"$dir/month")"; }

echo "== 90 and 95 GB, and the month turns"
fresh
sent 89999
expect "just under 90 GB" "$(units)" "active active"
sent 90000
expect "at 90 GB coturn stops" "$(units)" "inactive active"
sent 94999
expect "just under 95 GB" "$(units)" "inactive active"
sent 95000
expect "at 95 GB the web server too" "$(units)" "inactive inactive"
for _ in 1 2 3; do sent 95001; done
expect "each stopped once" "$(tr '\n' ' ' <"$dir/calls")" "stop coturn.service stop signaling-server.service "
echo active >"$dir/units/coturn.service"
sent 95002
expect "started by hand over the limit: stopped again" "$(units)" "inactive inactive"
echo 2027-01 >"$dir/month"
sent 95003
expect "a new month: both are back" "$(units)" "active active"
expect "and the count is at zero" "$(total)" 0
sent 95103
expect "it counts from there" "$(total)" 100000000
expect "nothing left to start" "$(find "$dir/state" -name "stopped-*" | wc -l)" 0
sent 185003
expect "and cuts again at its own 90 GB" "$(units)" "inactive active"

echo "== past both limits at once"
fresh
sent 99000
expect "both stop" "$(units)" "inactive inactive"

echo "== what it did not stop"
fresh
echo inactive >"$dir/units/coturn.service"
sent 96000
echo 2027-01 >"$dir/month"
sent 96000
expect "stopped by hand before: stays so in the new month" "$(units)" "inactive active"
fresh
sent 96000
echo masked >"$dir/units/coturn.service.enabled"
echo 2027-01 >"$dir/month"
sent 96000
sent 96000
expect "masked meanwhile: the same" "$(units)" "inactive active"
expect "and not asked for again" "$(grep -c 'start coturn' "$dir/calls" || true)" 0

echo "== one that does not start"
fresh
sent 96000
: >"$dir/units/coturn.service.broken"
echo 2027-01 >"$dir/month"
for _ in 1 2 3; do sent 96000; done
expect "the other is back" "$(units)" "failed active"
expect "told once" "$(grep -c 'does not start' "$dir/log")" 1
rm "$dir/units/coturn.service.broken"
sent 96000
expect "and back once it can" "$(units)" "active active"

echo "== a higher limit"
fresh
sent 91000
TRAFFIC_LIMIT_GB=93 sent 91000
expect "coturn is back" "$(units)" "active active"

echo "== the count"
fresh
sent 1000
sent 200
expect "a reboot adds what came after it" "$(total)" 1200000000
sent 300
: >"$dir/state/2026-12"
sent 400
expect "an empty file: from the one before" "$(total)" 1400000000
expect "and told" "$(grep -c 'cannot be read' "$dir/log")" 1
: >"$dir/state/2026-12"
: >"$dir/state/2026-12.old"
sent 500
sent 600
expect "both unreadable: it goes on counting" "$(total)" 100000000
# Written by the version before, which had no other files
rm -rf "$dir/state"; mkdir "$dir/state"
echo "600000000 89000000000" >"$dir/state/2026-12"
sent 1600
expect "from the version before: goes on, and cuts" "$(total) $(units)" "90000000000 inactive active"

echo "== a dry run"
fresh
TRAFFIC_DRY_RUN=1 sent 96000 >"$dir/said"
expect "touches nothing" "$(units) $(wc -l <"$dir/calls") $(grep -c 'dry run' "$dir/said")" "active active 0 2"

echo "$failures failures"
exit $((failures > 0))
