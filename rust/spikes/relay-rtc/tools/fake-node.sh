#!/bin/sh
# Put first on PATH as "node" for the Go baseline: the Go test starts
# "node testdata/browser_e2ee.mjs <bridge URL>"; this routes it through the
# logging proxy without touching any Go file or the script.
exec /usr/bin/node /spike/tools/capture-proxy.mjs "$@"
