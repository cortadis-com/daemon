# The cortadis runner image for isolation = vm (tier 2). The daemon builds
# it on first use from these files (embedded in the binary), tags it
# cortadis-runner:<content hash> and keeps it. Harness sessions and
# `cortadis exec` shells run inside a container made from it.
#
# The MCP shim is a static musl binary built in this file's first stage
# (x86_64 or aarch64, matching the daemon's Docker VM) so the host
# cortadisd binary is never mounted into the container.

FROM rust:1.89-alpine AS shim
WORKDIR /src
COPY mcp-shim/Cargo.toml ./
COPY mcp-shim/src ./src
ENV RUSTFLAGS="-C target-feature=+crt-static"
RUN cargo build --release \
 && cp target/release/cortadis-mcp-shim /cortadis-mcp-shim

# Debian trixie: a glibc new enough for current harness binaries. The
# static shim does not need glibc.
FROM node:24-trixie-slim

RUN apt-get update \
 && apt-get install -y --no-install-recommends \
      git ca-certificates curl openssh-client ripgrep procps less \
 && rm -rf /var/lib/apt/lists/*

# The ACP shims the daemon drives. Each bundles its harness.
RUN npm install -g @agentclientprotocol/claude-agent-acp @agentclientprotocol/codex-acp \
 && npm cache clean --force

COPY --from=shim /cortadis-mcp-shim /usr/local/bin/cortadis-mcp-shim
COPY bridge.js /usr/local/lib/cortadis/bridge.js
COPY init.sh /usr/local/bin/cortadis-init
RUN chmod 0755 /usr/local/bin/cortadis-init /usr/local/bin/cortadis-mcp-shim

# Non-root. The daemon runs containers as the host user's uid:gid (so files
# in the bind-mounted folder keep their owner) with HOME on a tmpfs.
USER node
WORKDIR /home/node
ENTRYPOINT ["/usr/local/bin/cortadis-init"]
