#!/bin/sh
# Stands in for "node" when the Go test starts "node testdata/browser_e2ee.mjs
# <bridge URL>": it publishes the bridge URL and keeps the Go bridge alive
# until /tmp/bridge.stop appears. No Go file and no script is touched.
echo "$2" > /tmp/bridge.url
while [ ! -f /tmp/bridge.stop ]; do sleep 0.2; done
echo "parked bridge released"
exit 1
