# Cortadis daemon

A lightweight background service that runs the agent harnesses you already have installed (Claude Code, Codex, Hermes, OpenClaw and more) as Cortadis agents.

- One per-user login service (launchd, systemd user unit, Windows service).
- One WebSocket to Cortadis, and a local MCP proxy every harness connects to. Agent tokens stay in the OS keychain; harnesses never hold them.
- One adapter per harness, all in this repo, implementing the same contract (detect, start/resume, send, stream, interrupt, approvals, usage, capabilities). Only the adapters you enable ever start.
- Built to idle on a weak laptop on battery: under 15 MB idle memory, no polling, harnesses start only when there's work.

The `cortadis` CLI (in the main repo) is a thin client: `cortadis daemon install | status | logs | restart | uninstall | enable <harness> | report <harness>` talks to this daemon over a versioned local socket. The desktop app will bundle the same daemon later.

Interface: a Machines page in the Cortadis app (the design system, reached through Cortadis, so the daemon serves no web UI itself) and an interactive terminal dashboard (`cortadis daemon`) that follows the same design tokens and layout.

Plan and acceptance criteria: cortadis-com/cortadis#346.
