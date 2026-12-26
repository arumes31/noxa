#!/bin/sh
# One run of the spike scenario. Usage: run.sh [vp8|h264] [name]
# Starts a fresh Go test bridge (unchanged Go test, parked), the Chromium
# pages and the Rust client; results land in /spike/out/<name>/.
mode=${1:-vp8}
name=${2:-$mode}
cd /spike && cargo build --release || exit 1
bin=/cargo-target/release/client-media
mkdir -p /tmp/sig /spike/out/$name
$bin gen tone /tmp/sig/tone.wav 10 && $bin gen bursts /tmp/sig/bursts.wav 10 || exit 1
url=$(sh /spike/tools/bridge.sh $([ "$mode" = h264 ] && echo h264)) || exit 1
NOXA_FRONTEND=/work/noxa/client/frontend /usr/bin/node /spike/tools/scenario.mjs "$url" $bin /spike/out/$name $mode > /spike/out/$name/scenario.log 2>&1
code=$?
touch /tmp/bridge.stop
tail -25 /spike/out/$name/scenario.log | cut -c1-1500
exit $code
