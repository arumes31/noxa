#!/bin/sh
# Copies the read-only checkout (/repo) to /work/noxa inside the container and
# installs Linux node_modules there. The checkout itself is never written.
set -e
mkdir -p /work/noxa
rsync -a --delete \
  --exclude .git --exclude node_modules --exclude target --exclude strix_runs \
  --exclude graphify-out --exclude output --exclude temp --exclude .tmp --exclude .cache \
  --exclude test-results --exclude '*.exe' --exclude website --exclude rust \
  --exclude .source-aware --exclude .stfolder --exclude bin --exclude .env \
  /repo/ /work/noxa/
for d in client/frontend mobile; do
  if [ ! -d /work/noxa/$d/node_modules ]; then (cd /work/noxa/$d && npm ci --no-audit --no-fund); fi
done
cd /work/noxa/client/frontend && npx playwright install chromium
