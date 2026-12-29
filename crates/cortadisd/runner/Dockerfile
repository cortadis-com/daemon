# The cortadis runner image for isolation = vm (tier 2). The daemon builds
# it on first use from these files (embedded in the binary), tags it
# cortadis-runner:<content hash> and keeps it. Harness sessions and
# `cortadis exec` shells run inside a container made from it.
#
# Debian trixie: a glibc new enough for binaries built on current distros
# (on Linux the daemon binary is mounted in for the Cortadis tools shim,
# `cortadisd mcp-stdio`; it links libdbus for the keychain).
FROM node:24-trixie-slim

RUN apt-get update \
 && apt-get install -y --no-install-recommends \
      git ca-certificates curl openssh-client ripgrep procps less libdbus-1-3 \
 && rm -rf /var/lib/apt/lists/*

# The ACP shims the daemon drives. Each bundles its harness.
RUN npm install -g @agentclientprotocol/claude-agent-acp @agentclientprotocol/codex-acp \
 && npm cache clean --force

COPY bridge.js /usr/local/lib/cortadis/bridge.js
COPY init.sh /usr/local/bin/cortadis-init
RUN chmod 0755 /usr/local/bin/cortadis-init

# Non-root. The daemon runs containers as the host user's uid:gid (so files
# in the bind-mounted folder keep their owner) with HOME on a tmpfs.
USER node
WORKDIR /home/node
ENTRYPOINT ["/usr/local/bin/cortadis-init"]
