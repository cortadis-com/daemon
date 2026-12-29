// TCP forwarder for network = allowlist. Runs in the proxy sidecar, the only
// peer an agent container can reach on its internal network, and forwards
// every connection to the daemon's allowlist proxy: a unix socket mounted
// from the host (Linux) or host.docker.internal:PORT (Docker on macOS).
//
// CORTADIS_BRIDGE_LISTEN   host:port to listen on, e.g. 0.0.0.0:3128
// CORTADIS_BRIDGE_UPSTREAM unix:/path or tcp:host:port
"use strict";
const net = require("net");

const listen = process.env.CORTADIS_BRIDGE_LISTEN || "0.0.0.0:3128";
const upstream = process.env.CORTADIS_BRIDGE_UPSTREAM || "";
const i = listen.lastIndexOf(":");
const host = listen.slice(0, i);
const port = Number(listen.slice(i + 1));

function connect() {
  if (upstream.startsWith("unix:")) return net.connect(upstream.slice(5));
  if (upstream.startsWith("tcp:")) {
    const t = upstream.slice(4);
    const j = t.lastIndexOf(":");
    return net.connect(Number(t.slice(j + 1)), t.slice(0, j));
  }
  throw new Error("CORTADIS_BRIDGE_UPSTREAM must be unix:PATH or tcp:HOST:PORT");
}

net
  .createServer((c) => {
    const u = connect();
    c.pipe(u).pipe(c);
    u.on("error", () => c.destroy());
    c.on("error", () => u.destroy());
  })
  .listen(port, host, () => console.error(`cortadis bridge ${listen} -> ${upstream}`));
