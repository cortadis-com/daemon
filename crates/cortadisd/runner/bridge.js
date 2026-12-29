// TCP forwarder for network = allowlist. Runs in the proxy sidecar, the only
// peer an agent container can reach on its internal network, and forwards
// every connection to the daemon's allowlist proxy: a unix socket mounted
// from the host (Linux) or host.docker.internal:PORT (Docker on macOS).
//
// CORTADIS_BRIDGE_LISTEN   host:port to listen on, e.g. 0.0.0.0:3128
// CORTADIS_BRIDGE_UPSTREAM unix:/path or tcp:host:port
//
// Optionally a second pair, CORTADIS_BRIDGE_MCP_LISTEN and
// CORTADIS_BRIDGE_MCP_UPSTREAM, forwards the daemon's MCP endpoint (Cortadis
// tools for HTTP harnesses, Docker on macOS).
"use strict";
const net = require("net");

function bridge(listen, upstream) {
  const i = listen.lastIndexOf(":");
  const host = listen.slice(0, i);
  const port = Number(listen.slice(i + 1));
  net
    .createServer((c) => {
      const u = connect(upstream);
      c.pipe(u).pipe(c);
      u.on("error", () => c.destroy());
      c.on("error", () => u.destroy());
    })
    .listen(port, host, () => console.error(`cortadis bridge ${listen} -> ${upstream}`));
}

function connect(upstream) {
  if (upstream.startsWith("unix:")) return net.connect(upstream.slice(5));
  if (upstream.startsWith("tcp:")) {
    const t = upstream.slice(4);
    const j = t.lastIndexOf(":");
    return net.connect(Number(t.slice(j + 1)), t.slice(0, j));
  }
  throw new Error("CORTADIS_BRIDGE_UPSTREAM must be unix:PATH or tcp:HOST:PORT");
}

bridge(
  process.env.CORTADIS_BRIDGE_LISTEN || "0.0.0.0:3128",
  process.env.CORTADIS_BRIDGE_UPSTREAM || "",
);
if (process.env.CORTADIS_BRIDGE_MCP_LISTEN) {
  bridge(process.env.CORTADIS_BRIDGE_MCP_LISTEN, process.env.CORTADIS_BRIDGE_MCP_UPSTREAM || "");
}
