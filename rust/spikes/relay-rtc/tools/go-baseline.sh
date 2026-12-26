#!/bin/sh
# Go baseline with capture. Usage: go-baseline.sh [h264] [name]
# Runs the unchanged Go test in /work/noxa; "node" on PATH is the logging
# proxy wrapper, so every HTTP exchange lands in /spike/go-capture/.
set -e
codec="$1"
name=${2:-${codec:-vp8}}
test=TestBrowserE2EEChannelMediaThroughSFU
[ "$codec" = h264 ] && test=TestBrowserE2EEH264ChannelMediaThroughSFU
mkdir -p /opt/fakebin && cp /spike/tools/fake-node.sh /opt/fakebin/node && chmod +x /opt/fakebin/node
cd /work/noxa
CAPTURE_OUT=/spike/go-capture/$name.jsonl PATH=/opt/fakebin:$PATH \
  go test -tags integration -count=1 -timeout=12m -run "^$test\$" -v ./internal/webrtc 2>&1 | tee /spike/go-capture/$name.go-test.log
