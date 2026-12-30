#!/bin/bash
# Tests the program's local panel among real users of one system: each scenario (another .sh here)
# in a container of its own, without network, with the test file for a source: no GPU, no portal,
# no PipeWire. Needs docker and the image of crates/audio-capture/container-test.
#
#   container-test/run.sh WORK_DIR [SCENARIO...]
#
# WORK_DIR: new or empty, outside the repository.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
work=${1:?usage: run.sh WORK_DIR [SCENARIO...]}
shift
mkdir -p "$work"
work=$(cd "$work" && pwd)
[ -z "$(ls -A "$work")" ] || { echo "$work is not empty" >&2; exit 1; }
root=$here/../../..
target=${CARGO_TARGET_DIR:-$root/target}
cargo build --offline --manifest-path "$root/Cargo.toml" -p streamer-client -p signaling-server
cp "$target/debug/streamer-client" "$target/debug/signaling-server" "$here"/* "$work/"
cp -r "$root/test-assets" "$work/"
chmod -R a+rX "$work"

[ $# -gt 0 ] || set -- $(cd "$here" && ls ./*.sh | grep -vE 'run.sh|common.sh' | xargs -n1 basename -s .sh)
running=()
for scenario in "$@"; do
    docker run --rm --init --network none --sysctl net.ipv6.conf.all.disable_ipv6=0 \
        --sysctl net.ipv6.conf.lo.disable_ipv6=0 -v "$work:/work:ro" -w /work \
        audio-capture-test timeout 120 bash "/work/$scenario.sh" >"$work/$scenario.txt" 2>&1 &
    running+=("$!")
done
failed=0
for index in $(seq 0 $(($# - 1))); do
    wait "${running[index]}" || failed=1
    scenario=$((index + 1))
    echo "== ${!scenario}"; cat "$work/${!scenario}.txt"
done
exit $failed
