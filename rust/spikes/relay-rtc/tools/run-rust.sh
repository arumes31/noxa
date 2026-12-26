#!/bin/sh
# Rust relay against the unchanged script. Usage: run-rust.sh [h264] [name]
# The script talks to the relay through the logging proxy; every HTTP exchange
# lands in /spike/rust-capture/. Afterwards the checks of media-bridge.md 7.3
# (which the Go test makes itself) are read from the relay's /selfcheck.
codec="$1"
name=${2:-${codec:-vp8}}
port=8790
cd /spike && cargo build --release || exit 1
/cargo-target/release/relay-rtc $port 127.0.0.1 2> /spike/rust-capture/$name.relay.log &
relay=$!
sleep 0.5
# A relay that could not bind the port has exited; do not test another one.
kill -0 $relay 2>/dev/null || { echo "relay did not start"; exit 1; }
CAPTURE_OUT=/spike/rust-capture/$name.jsonl NOXA_FRONTEND=/work/noxa/client/frontend NOXA_E2EE_TEST_CODEC="$codec" \
  node /spike/tools/capture-proxy.mjs /work/noxa/internal/webrtc/testdata/browser_e2ee.mjs http://127.0.0.1:$port \
  > /spike/rust-capture/$name.script.log 2>&1
code=$?
echo "script exit code $code" >> /spike/rust-capture/$name.script.log
echo "selfcheck $(curl -s http://127.0.0.1:$port/selfcheck)" >> /spike/rust-capture/$name.script.log
kill $relay
tail -4 /spike/rust-capture/$name.script.log | cut -c1-3000
exit $code
