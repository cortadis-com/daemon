#!/usr/bin/env bash
# Budget checks from cortadis-com/cortadis#346: binary under 20 MB, idle RSS
# under 15 MB, and (on Linux) no wakeups while idle.
set -euo pipefail

BIN=${1:-target/release/cortadisd}
MAX_SIZE=$((20 * 1024 * 1024))
MAX_RSS_KB=$((15 * 1024))
MAX_IDLE_SWITCHES=5

size=$(wc -c <"$BIN" | tr -d ' ')
echo "binary size: $size bytes (limit $MAX_SIZE)"
if [ "$size" -ge "$MAX_SIZE" ]; then
  echo "FAIL: binary over 20 MB"
  exit 1
fi

home=$(mktemp -d)
CORTADIS_HOME="$home" CORTADIS_KEYCHAIN=memory "$BIN" &
pid=$!
trap 'kill $pid 2>/dev/null || true; rm -rf "$home"' EXIT

for _ in $(seq 100); do
  [ -S "$home/daemon.sock" ] && break
  sleep 0.1
done
if [ ! -S "$home/daemon.sock" ]; then
  echo "FAIL: daemon did not start"
  exit 1
fi
sleep 2

rss=$(ps -o rss= -p "$pid" | tr -d ' ')
echo "idle rss: $rss KB (limit $MAX_RSS_KB KB)"
if [ "$rss" -ge "$MAX_RSS_KB" ]; then
  echo "FAIL: idle RSS over 15 MB"
  exit 1
fi

if [ -d "/proc/$pid" ]; then
  switches() {
    cat /proc/"$pid"/task/*/status | awk '/ctxt_switches/ {s += $2} END {print s}'
  }
  before=$(switches)
  sleep 5
  after=$(switches)
  idle=$((after - before))
  echo "context switches while idle for 5 s: $idle (limit $MAX_IDLE_SWITCHES)"
  if [ "$idle" -gt "$MAX_IDLE_SWITCHES" ]; then
    echo "FAIL: daemon wakes up while idle"
    exit 1
  fi
fi

echo "budget ok"
