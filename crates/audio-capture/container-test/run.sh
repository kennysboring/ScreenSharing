#!/bin/bash
# Tests the capture against a PipeWire of its own, in a container without network: nothing here
# connects to the PipeWire of this PC. Needs docker, gcc, python3 with numpy, and the PipeWire
# headers.
#
#   container-test/run.sh WORK_DIR [SCENARIO...]
#
# WORK_DIR: new or empty, outside the repository; it gets the recordings.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
work=${1:?usage: run.sh WORK_DIR [SCENARIO...]}
shift
mkdir -p "$work"
work=$(cd "$work" && pwd)
[ -z "$(ls -A "$work")" ] || { echo "$work is not empty" >&2; exit 1; }
target=${CARGO_TARGET_DIR:-$here/../../../target}

cargo build --offline --manifest-path "$here/../Cargo.toml" --features capture --example audio-probe
# shellcheck disable=SC2046
gcc -Wall -o "$work/tone" "$here/tone.c" $(pkg-config --cflags --libs libpipewire-0.3) -lm
cp "$target/debug/examples/audio-probe" "$here/inside.sh" "$here/graph.py" "$work/"
python3 - "$work" <<'PY'
import sys
import numpy as np
for freq in (1100, 3400):
    tone = 0.2 * np.sin(2 * np.pi * freq * np.arange(48000 * 60) / 48000)
    np.repeat(tone, 2).astype("<f4").tofile(f"{sys.argv[1]}/tone{freq}.raw")
PY
docker build -q -t audio-capture-test - <"$here/Dockerfile" >/dev/null
docker run --rm --init --network none --user "$(id -u):$(id -g)" --tmpfs /run/pw:mode=1777 \
    -e LEAD -e XDG_RUNTIME_DIR=/run/pw -e HOME=/run/pw -v "$work:/work" \
    audio-capture-test bash /work/inside.sh "$@"
python3 "$here/check.py" "$work" "$@"
