#!/usr/bin/env bash
# The production daemon must not know the development environment: no
# "cortadis.dev" endpoint and none of the dev-only names anywhere in the
# binary. Run on the release build of `cortadisd` (built without `--features dev`).
set -euo pipefail

BIN=${1:-target/release/cortadisd}
fail=0
for s in 'cortadis.dev' 'cortadis-dev' 'com.cortadis.daemon.dev' 'cortadis-daemon-dev'; do
  if LC_ALL=C grep -aqF "$s" "$BIN"; then
    echo "FAIL: $BIN contains \"$s\""
    fail=1
  fi
done
if ! LC_ALL=C grep -aqF 'cortadis.com' "$BIN"; then
  echo "FAIL: $BIN does not contain \"cortadis.com\" (is this the production build?)"
  fail=1
fi
if [ "$fail" -eq 0 ]; then
  echo "production binary ok: no development names"
fi
exit "$fail"
