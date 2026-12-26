#!/bin/sh
# Starts the unchanged Go test bridge and parks it. Usage: bridge.sh [h264]
# Prints the bridge URL. Stop it with: touch /tmp/bridge.stop
# The Go test itself ends as FAILED afterwards (its script never ran); that
# is expected and says nothing about the spike.
test=TestBrowserE2EEChannelMediaThroughSFU
[ "$1" = h264 ] && test=TestBrowserE2EEH264ChannelMediaThroughSFU
touch /tmp/bridge.stop; sleep 1; rm -f /tmp/bridge.stop /tmp/bridge.url
mkdir -p /opt/fakebin && cp /spike/tools/park-node.sh /opt/fakebin/node && chmod +x /opt/fakebin/node
cd /work/noxa
PATH=/opt/fakebin:$PATH nohup go test -tags integration -count=1 -timeout=3h -run "^$test\$" -v ./internal/webrtc > /tmp/bridge.log 2>&1 &
while [ ! -s /tmp/bridge.url ]; do sleep 0.5; kill -0 $! 2>/dev/null || { cat /tmp/bridge.log; exit 1; }; done
cat /tmp/bridge.url
