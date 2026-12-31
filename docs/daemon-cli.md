# The CLI and the daemon

The local daemon (`cortadisd`, `crates/cortadisd`) runs agent harnesses on your machine. The `cortadis` CLI (`crates/cli`) is its client: it talks to the daemon's local API (JSON-RPC over a Unix socket, types from the `cortadis-daemon-protocol` crate) and never runs harnesses itself.

`cortadis daemon install` sets the daemon up as a login service (launchd on macOS, a systemd user unit on Linux) and starts it. To run it by hand instead, start `cortadisd` (add `&` to keep it in the background).

The CLI speaks daemon protocol 10 (minimum 2). A daemon that only speaks 1 (or a CLI that only speaks 1) fails the handshake with exit 10 and says which side to upgrade.

## Protocol and versioning

`cortadis-daemon-protocol` (`crates/protocol`) is published to crates.io on its own semver, independent of the daemon's and CLI's own version: a client (the desktop app, a third-party tool) can depend on it without pulling in the rest of this repo. CI's `protocol compatibility` job (`scripts/protocol-compat-check.sh`) checks each change against the last published version, so a client built against it keeps working against the current daemon. See [crates/protocol/README.md](../crates/protocol/README.md) for the versioning rule (`0.N.x` tracks the wire protocol version `N`) and what counts as additive.

## Finding the daemon

The socket is `daemon.sock` in the daemon's folder: `$CORTADIS_HOME`, else `$XDG_CONFIG_HOME/cortadis`, else `~/.config/cortadis`. Override it with `--daemon-socket PATH` or `CORTADIS_DAEMON_SOCKET`. `CORTADIS_SOCKET` (the daemon's own override) is honored too, unless it holds a URL (the CLI uses it for the WebSocket URL). The full tree, both flavors, precedence, secrets and migrations are in [config-layout.md](config-layout.md).

## Commands

Every command has `--help` with an example.

### The daemon

| Command | What it does |
| --- | --- |
| `cortadis daemon status` | Version, pid, uptime, machine name, agent counts, socket and keychain, plus who the daemon is signed in as (`signed in as @handle on <server>`) and the Cortadis link (`connected`, `reconnecting`, `offline`, `signed out`). `--json` includes `account` and `link`. Exits 3 when the daemon is not running, and 15 when the sign-in expired or was revoked (`your sign-in expired, run cortadis login`). |
| `cortadis daemon logs [-f] [-n N]` | The daemon's own log (`logs/daemon.log`), last 100 lines by default; `-f` follows it across rotations. |
| `cortadis daemon restart` | Stops the daemon (SIGTERM, then waits), starts `cortadisd` in the background and waits until it answers. Starts it if it was not running. |
| `cortadis daemon doctor` | Checks `cortadisd` on PATH, the folder's permissions, the socket and protocol, the keychain, the harness each agent needs, and recent log errors. Prints a fix for each problem; exits 1 on a failure. |
| `cortadis daemon install [--exe PATH]` / `uninstall` | Install (or update) and start the login service, or stop and remove it. Goes through the running daemon (`service.install` / `service.uninstall`); when none is running it runs `cortadisd service install` / `uninstall` (cortadisd from `--exe` or PATH). Prints the label or unit, the unit file, the binary and the service log. A refusal from launchctl or systemctl exits 12. |
| `cortadis daemon report <harness>` | Report a harness problem. Not yet: coming with cortadis-com/cortadis#374 (exit 9). |

### Harnesses

| Command | What it does |
| --- | --- |
| `cortadis harness ls [--probe]` | Every harness the daemon knows: state (`ready`, `needs adapter`, `not installed`, `no adapter`, `too new`, `too old`, `signed out`, `disabled`), the harness CLI's version, its ACP adapter and version, whether that version is in the daemon's supported range, and with `--probe` whether it is signed in (the daemon starts each ready harness briefly to ask), and whether a sign-in token for sandboxed agents is stored (`TOKEN`: `stored`, `none`, or `-` when the harness takes none). Below the table: how to install a missing adapter, and which versions pause agents. |
| `cortadis harness login NAME` / `logout NAME` | Store or forget the sign-in token sandboxed agents of a harness use. The sandbox hides the Keychain, so a tier 1 or 2 agent signs in with this token only: Claude Code gets it as `CLAUDE_CODE_OAUTH_TOKEN` (make one with `claude setup-token`), Codex as `CODEX_API_KEY` (an OpenAI API key); other harnesses need `[harnesses.NAME] token_env` in `daemon.toml`. `login` reads the token from stdin when piped, else asks without echoing. The daemon keeps it in its keychain entry, redacts it from output and never returns it. Running a sandboxed agent without one exits 13 (`HARNESS_NOT_SIGNED_IN`). Unsandboxed agents use the harness's own sign-in. |
| `cortadis harness enable NAME` / `disable NAME` | Allow or refuse new sessions on a harness (running sessions keep going). Saved in the daemon's `daemon.toml` as `[harnesses.NAME] enabled = false`. Running an agent on a disabled harness exits 9 (`HARNESS_DISABLED`). |

### Agents

| Command | What it does |
| --- | --- |
| `cortadis agent create NAME --harness H [spec flags] [--move]` | Create an agent: the Cortadis agent `@you/NAME` (found or created on Cortadis first, so it shows in the web app at once), running on this machine with the harness; nothing runs yet. Needs `cortadis login`. `--dir` defaults to the current folder. `-f spec.toml` (or `.json`, or `-` for stdin) starts from a spec file; flags override it. `--move` takes over a Cortadis agent of that name bound to another machine (like `agent move`). Without `--harness`, `-f` or any spec flag it creates only the Cortadis agent, bound to no machine. |
| `cortadis agent update NAME [spec flags]` | Change only the fields given. Applies from the next session. `--name NEW` renames a stopped agent. |
| `cortadis agent ls` | Every Cortadis agent of yours: on this machine (harness, state, rooms), on another machine, or Cortadis only (no machine). `cortadis ps` shows what runs here. Without a daemon it lists Cortadis's view only. |
| `cortadis agent inspect NAME [--format toml\|json]` | Spec and state: why it is paused, and for a running session the harness version, the permission mode in effect, the harness session (and whether it resumed), whether a turn is running, queued prompts, and usage (context, cost, turns). `--format` prints just the spec, which `agent create -f` reads back. |
| `cortadis agent rm NAME... [--retire]` | Stop and remove from this machine. The Cortadis agent stays, with its rooms and history, bound to no machine; `--retire` deletes it too. |
| `cortadis agent join NAME ROOM` / `leave NAME ROOM` | Add to or take out of a room. |
| `cortadis agent move NAME --to MACHINE` | Bind the agent to another machine; it then refuses to run here. |
| `cortadis agent trust-git NAME [--yes]` | Show git settings that changed since the agent's last sandboxed session (keys with old and new values, hooks added or changed with a short diff), ask for confirmation, then accept them as the new baseline. `--yes` skips the question (required with `--json` or when stdin is not a terminal). |

### Sessions

| Command | What it does |
| --- | --- |
| `cortadis run NAME [--rm] [--queue] [--fresh] [-p TEXT]` | Start a session. With spec flags (or `-f`) it creates the agent first. `--rm` removes it when the session ends; `--queue` waits for a free slot instead of failing at the cap. A session resumes the agent's last harness session when the harness can; `--fresh` starts a new one. |
| `cortadis stop NAME...` / `restart NAME...` | Stop, or stop and start. |
| `cortadis cancel NAME` | Interrupt the turn the agent is working on (ACP `session/cancel`). The session keeps running and takes the next prompt; decisions it was waiting on are cancelled. |
| `cortadis ps [-a]` | A header with who the daemon is signed in as and the link state, then name, state, harness, isolation, limits, status, rooms and folder. Status is the uptime (with `busy` while a turn runs and queued prompts), the last exit, or for a `paused` agent why it is paused (its harness version is outside the supported range; `cortadis run` checks again). |
| `cortadis logs NAME [-f] [-n N]` | Lines from the agent's transcripts (the one history store); `-f` keeps streaming. Live output is styled by stream: agent text plain and printed as it streams in, thoughts dim and italic, tool calls and plan steps indented, the daemon's own lines and usage dim. Follow is event-driven: the daemon tails new transcript lines, it does not poll. |
| `cortadis prompt NAME TEXT...` | Send a prompt, starting the session if needed. Reads stdin without TEXT. |
| `cortadis exec [-i] [-t] NAME [-- CMD...]` | Run a command in the agent's sandbox, or a shell without CMD. `-it` gives it a terminal: raw mode, stdin forwarded, window resizes forwarded, terminal restored on exit. Exits with the command's code (128 + signal when killed). `--env K=V` adds variables. |
| `cortadis attach NAME [--read-only]` | Follow the live session, styled like `logs -f`; each stdin line is sent as a prompt unless `--read-only`. On connect the last transcript lines replay, then new lines stream. Ctrl-D detaches and the agent keeps running. Editors that call `agent.attach` get the last ACP updates from the same transcript. |

### Decisions

| Command | What it does |
| --- | --- |
| `cortadis decisions [--agent NAME]` | Permissions, questions, plans and trust gates waiting on you. Each shows its id, agent, kind, age, room and deadline, the prompt (e.g. "Allow Write hello.txt?"), the detail (the command or the tool input), and every option: id, label, ACP kind, and `recommended` on the recommended one. |
| `cortadis decide ID OPTION` / `decide ID --text "..."` | Answer one. The first answer wins; a late one fails with "already decided by ..." (exit 5). |
| `cortadis approve ID` / `cortadis deny ID` | Shortcuts for permissions: `approve` picks the option of kind `allow_once`, `deny` the one of kind `reject_once` (else options named allow / reject). `approve` still takes task and approval message ids; daemon decision ids (`dec-12`) go to the daemon. |

### Shell completions and man pages

`cortadis completions bash|zsh|fish|powershell|elvish` prints completions. `cortadis man DIR` (hidden) writes a man page per command into DIR.

## Agent spec flags

Every field of the agent spec is a flag on `agent create`, `agent update` and `run`. The flags are generated from the protocol's `FIELDS` list (name, choices, repeatable, description as help), and a test checks every field has one, so the CLI and the schema can't drift.

| Flag | Field | Values |
| --- | --- | --- |
| `NAME` (positional) / `--name` on update | `name` | lowercase letters, digits, `-`, `_`, `.` |
| `--harness` | `harness` | e.g. `claude-code`, `codex` |
| `--dir` | `dir` | a folder; relative paths are made absolute |
| `--room` (repeatable) | `rooms` | |
| `--worktree` | `worktree` | `off`, `auto` |
| `--isolation` | `isolation` | `none`, `process`, `vm` |
| `--network` | `network` | `none`, `allowlist`, `full` |
| `--restart` | `restart` | `no`, `on-failure`, `unless-stopped` |
| `--idle-timeout` | `idle_timeout_secs` | seconds or `90s`, `10m`, `2h`, `1d`; 0 = never |
| `--permissions` | `permissions` | `ask` (default), `auto-edits`, `auto` |
| `--env K=V` (repeatable) | `env` | |
| `--mount PATH[:ro]` (repeatable) | `mounts` | |
| `--cpus` | `limits.cpus` | a number; `unset` clears it |
| `--memory` | `limits.memory_mb` | MB or `512M`, `2G`; `unset` clears it |
| `--wall-time` | `limits.wall_time_secs` | a length; `unset` clears it |
| `--trust-owner`, `--trust-org`, `--trust-outside` | `trust.*` | `process`, `vm`, `approval`, `deny` |
| `--decision-timeout` | `decisions.timeout_secs` | a length; 0 = forever |
| `--decision-on-timeout` | `decisions.on_timeout` | `deny`, `recommended` |

- On update, `--room`, `--mount` and `--env` add; `--room-rm`, `--mount-rm PATH` and `--env-rm KEY` remove. Everything else replaces the field.
- `--trust org=process,outside=approval` sets several trust fields at once (`run` means `process`, `approve` means `approval`).
- `--permissions` decides which tool calls become decisions. The daemon sets the harness's own permission mode at the start of every session, so the machine's local harness settings don't decide it: `ask` is Claude Code `default` / Codex `read-only` (everything the harness gates asks), `auto-edits` is `acceptEdits` / `workspace-write` (file edits run, commands ask), `auto` is `bypassPermissions` / `agent-full-access` (nothing asks).
- `--env` is also the global flag that picks the server (`prod`, `staging`, `local`). A `KEY=VALUE` value is an agent variable, accepted only by `agent create`, `agent update`, `run` and `exec`.

## Output

Human tables and lines by default, in the CLI's usual colors (off when piped or with `NO_COLOR`). `--json` works on every command:

- One JSON document on stdout: an agent (`create`, `update`, `inspect`, `run`, `stop`, `restart`, `cancel`, `prompt`, `join`, `leave`, `move`), a list (`ps`, `agent ls`, `decisions`, `harness ls`), a harness (`harness enable`, `harness disable`, `harness login`, `harness logout`), the service status (`daemon install`, `daemon uninstall`), `{"removed": [...]}` for `rm`, `{"lines": [...]}` for `logs`, the daemon status, or the doctor report.
- Following (`logs -f`, `attach`, `daemon logs -f`) prints one JSON object per complete line (`name`, `stream`, `session`, `line`); streamed pieces of a line are not printed in JSON.
- Errors go to stderr as `{"error": {"kind", "message", "hint", "field", "flag", "exit_code"}}`.

## Exit codes

| Code | Kind | Meaning |
| --- | --- | --- |
| 0 | | Done |
| 1 | | Anything else |
| 2 | `USAGE` | Bad flags or arguments |
| 3 | `DAEMON_NOT_RUNNING` | The daemon is not running or can't be reached; the message says how to start it |
| 4 | `NOT_FOUND` | No such agent, room membership or decision |
| 5 | `CONFLICT`, `ALREADY_EXISTS`, `NOT_RUNNING` | Already running, folder held by another agent, name taken, already decided |
| 6 | `AT_CAPACITY` | The machine's running cap is reached; stop an agent or pass `--queue` |
| 7 | `WRONG_MACHINE` | The agent is bound to another machine; `agent move` it |
| 8 | `INVALID_SPEC` | A spec field is invalid; the error names the flag |
| 9 | `HARNESS_NOT_INSTALLED`, `HARNESS_DISABLED`, `HARNESS_UNSUPPORTED_VERSION`, `UNSUPPORTED`, `NOT_YET`, `NOT_INSTALLED` | The harness isn't installed, is disabled (`cortadis harness enable`), or its version is outside the supported range (`cortadis harness ls`); or the feature isn't available here yet |
| 10 | `VERSION_UNSUPPORTED` | The CLI and daemon share no protocol version; the message says which to upgrade |
| 11 | `HARNESS_ERROR` | The harness broke the ACP contract (failed handshake, bad reply); `cortadis logs NAME` shows what it said |
| 12 | `SERVICE_FAILED` | launchctl or systemctl refused to install or remove the login service |
| 13 | `HARNESS_NOT_SIGNED_IN` | A sandboxed agent's harness has no sign-in token; store one with `cortadis harness login HARNESS` |
| 14 | `GIT_CONFIG_CHANGED` | The git settings that run code outside the sandbox (hooks, `core.hooksPath`, includes, ...) changed in the agent's folder since its last sandboxed session; review them, and if the change is yours run `cortadis agent trust-git NAME` |
| 15 | `NOT_SIGNED_IN` | Not signed in to Cortadis, or the sign-in expired or was revoked; `agent create`, `agent join` and `run` of a room agent fail with `your sign-in expired, run cortadis login` until you sign in again |
| 16 | `REMOTE_FAILED` | Cortadis refused or could not be reached; nothing changed on this machine |

`exec` exits with the remote command's code once it has started.
