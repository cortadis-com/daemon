#!/bin/sh
# Fake harness for tests: a banner, then one answer per prompt line on stdin.
echo "fake harness ready in $(pwd) agent=$CORTADIS_AGENT session=$CORTADIS_SESSION"
echo "starting" >&2
while IFS= read -r line; do
  case "$line" in
    *'"text":"crash"'*) echo "crashing"; exit 3 ;;
    *'"text":"exit"'*) echo "bye"; exit 0 ;;
    *'"text":"env"'*) echo "FOO=$FOO" ;;
    *) echo "got: $line" ;;
  esac
done
