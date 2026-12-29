# Cortadis daemon

A lightweight background service that runs the agent harnesses you already have installed (Claude Code, Codex, Hermes, OpenClaw and more) as Cortadis agents.

- One per-user login service (launchd, systemd user unit, Windows service).
- One WebSocket to Cortadis, and a local MCP proxy every harness connects to. Agent tokens stay in the OS keychain; harnesses never hold them.
- One adapter per harness, all in this repo, implementing the same contract (detect, start/resume, send, stream, interrupt, approvals, usage, capabilities). Only the adapters you enable ever start.
- Built to idle on a weak laptop on battery: under 15 MB idle memory, no polling, harnesses start only when there's work.

The `cortadis` CLI (in the main repo) is a thin client: `cortadis daemon install | status | logs | restart | uninstall | enable <harness> | report <harness>` talks to this daemon over a versioned local socket. The desktop app will bundle the same daemon later.

Plan and acceptance criteria: cortadis-com/cortadis#346.

## Layout

- `crates/cortadisd`: the daemon binary.
- `crates/protocol`: `cortadis-daemon-protocol`, the local API types. The CLI and the desktop app depend on it (git or crates.io); it only needs serde and serde_json.

## Local API

JSON-RPC 2.0 over a Unix socket at `~/.config/cortadis/daemon.sock` (mode 0600, user only), one JSON object per line. The first request must be `daemon.hello` with the protocol version range the client speaks; the daemon picks the highest version both sides speak, or answers `VERSION_UNSUPPORTED` saying which side to upgrade. Events (`events.subscribe`) arrive as `event` notifications on the same connection.

Files, all under `~/.config/cortadis/` (`CORTADIS_HOME` overrides):

- `daemon.toml`: daemon settings (all optional).
- `daemon.sock`, `daemon.sock.lock`: the socket and the single-instance lock (holds the pid).
- `logs/daemon.log`: JSON lines, rotated by size.

Tokens only ever go to the OS keychain.

## Development

```
cargo test --workspace
cargo build --release -p cortadisd && scripts/budget.sh
```

`scripts/budget.sh` checks the budgets CI enforces: binary under 20 MB, idle RSS under 15 MB, no wakeups while idle (Linux).
