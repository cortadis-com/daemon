#!/bin/sh
# PID 1 of a cortadis runner container. The proxy sidecar runs the bridge;
# an agent container just stays up while sessions and shells `exec` into it.
if [ -n "$CORTADIS_BRIDGE_LISTEN" ]; then
  exec node /usr/local/lib/cortadis/bridge.js
fi
exec sleep infinity
