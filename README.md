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

- `agents/<name>.toml`: one file per agent spec (mode 0600).
- `state/agents.json`: machine binding and whether each agent was running (for restart policies).
- `logs/agents/<name>.log`: each agent's session log, size-capped.
- `worktrees/<name>`: the agent's git worktree with `worktree = "auto"`.

Tokens only ever go to the OS keychain.

## Agents

Agents work like containers: `agent.create` makes one (nothing runs), `agent.run` starts its one session, `agent.stop`, `agent.restart`, `agent.rm`, `agent.list` (ps), `agent.logs` (with follow), `agent.prompt`, `agent.exec` (a command or a PTY shell in the agent's sandbox), `agent.join` / `agent.leave` (rooms), `agent.move` (machine binding).

The spec is one type, `AgentSpec`, in the protocol crate. `FIELDS` lists every field with its CLI flag and description so the CLI and the terminal dashboard can expose all of them; `AgentPatch` changes any subset; `AgentSpec::validate` is the one place for validation.

Until the ACP adapters land, a harness is a command started in the agent's workdir that reads prompts from stdin as JSON lines (`{"type":"prompt","text":"..."}`). Override or add harness commands in `daemon.toml`:

```toml
max_running = 4

[harnesses.codex]
command = ["codex"]
```

## Login service

`service.install`, `service.uninstall` and `service.status` over the API, or `cortadisd service install [--exe PATH] | uninstall | status | restart` when no daemon is running (prints the status as JSON).

- macOS: a LaunchAgent at `~/Library/LaunchAgents/com.cortadis.daemon.plist` (`RunAtLoad`, `KeepAlive`, `ProcessType Background`, `LowPriorityIO`, so App Nap and Low Power Mode can throttle it), loaded with `launchctl bootstrap gui/<uid>`.
- Linux: a systemd user unit at `~/.config/systemd/user/cortadis-daemon.service` (`Restart=always`, idle IO class), managed with `systemctl --user`. For it to run without a login session, enable lingering: `loginctl enable-linger`.
- Windows: not yet (needs the named pipe transport); the methods answer `UNSUPPORTED`.

The unit runs `cortadisd --service`, which waits for the instance lock instead of refusing to start, so installing from a foreground daemon hands over cleanly when that daemon exits. The unit passes `CORTADIS_HOME` (and `CORTADIS_SOCKET` if overridden) so the service uses the same folder. Its own stdout and stderr go to `logs/service.log`; daemon logs stay in `logs/daemon.log`. Uninstalling from inside the service's daemon replies first, then stops it.

## Development

```
cargo test --workspace
cargo build --release -p cortadisd && scripts/budget.sh
```

`scripts/budget.sh` checks the budgets CI enforces: binary under 20 MB, idle RSS under 15 MB, no wakeups while idle (Linux).
