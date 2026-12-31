# Config layout

One module owns every path the daemon and the CLI store:
`crates/protocol/src/paths.rs`. Production (`cortadis` / `cortadisd`) and
development (`cortadis-dev` / `cortadisd-dev`, the `dev` feature) both
resolve through it. See also [daemon-cli.md](daemon-cli.md).

## Flavors

| | production | development |
| --- | --- | --- |
| Daemon folder name | `cortadis` | `cortadis-dev` |
| CLI sign-in folder name | `dev.cortadis` | `dev.cortadis-dev` |
| Keychain service | `cortadis` | `cortadis-dev` |
| launchd label | `com.cortadis.daemon` | `com.cortadis.daemon.dev` |
| systemd unit | `cortadis-daemon.service` | `cortadis-daemon-dev.service` |

Env var names are the same in both flavors.

## Daemon folder

`$CORTADIS_HOME`, else `$XDG_CONFIG_HOME/<dir>`, else `~/.config/<dir>`
on Unix. `<dir>` is the flavor folder name above.

```
<daemon folder>/
  daemon.toml                 daemon settings (all optional)
  daemon.sock                 Unix socket (mode 0600)
  daemon.sock.lock            single-instance lock (holds the pid)
  agents/
    <name>.toml               agent spec (mode 0600)
    <name>/Agentfile          reserved for Agentfiles (#47); not read yet
  logs/
    daemon.log                JSON lines, rotated by size
    service.log               login service stdout/stderr
    agents/                   old plaintext session logs; migrated on start
  state/
    agents.json               machine binding, last harness session
    link.json                 delivered requests, last-seen room seqs
  transcripts/
    <name>/                   encrypted transcripts, session log, agent key
  worktrees/
    <name>/                   git worktree when worktree = auto
  gitguard/
    <name>                    git guard record
    <name>.d/                 saved hooks
  mcp/
    <agent>/<session>/sock    per-session MCP socket (sandbox)
  vm/
    image/                    tier 2 runner image build dir
    <container>/              tier 2 session state
```

`$CORTADIS_SOCKET` overrides the socket path.

The instance lock is `<socket>.lock`. An unused leftover named
`daemon.lock` is copied onto that path at daemon start if the live lock
file is missing.

## CLI sign-in folder

The CLI runs without a daemon, so the sign-in stays in the OS config dir,
not in the daemon folder.

`$CORTADIS_CONFIG_DIR`, else:

macOS:
```
~/Library/Application Support/dev.cortadis/          (dev.cortadis-dev)
  credentials.toml            local API
  servers/<host>.toml         other APIs
  locks/
  mcp/
  claude/
```

Linux:
```
~/.config/dev.cortadis/                             (dev.cortadis-dev)
  credentials.toml
  servers/<host>.toml
  locks/
  mcp/
  claude/
```

The daemon reads this folder and never copies the token.

## Login service file

macOS:
```
~/Library/LaunchAgents/com.cortadis.daemon.plist
~/Library/LaunchAgents/com.cortadis.daemon.dev.plist
```

Linux:
```
$XDG_CONFIG_HOME/systemd/user/cortadis-daemon.service
$XDG_CONFIG_HOME/systemd/user/cortadis-daemon-dev.service
```
If `XDG_CONFIG_HOME` is unset, `~/.config/systemd/user/`.

The unit writes `CORTADIS_HOME` (and `CORTADIS_SOCKET` when it is not the
default) so the service uses the same folder.

## Skills (`cortadis setup --link`)

```
~/.cortadis/skills/<name>/
```

Unchanged across flavors so an existing `--link` install keeps working.

## Secrets vs on disk

On disk (owner-only): daemon.toml, agent specs, state, logs, encrypted
transcripts, git guard records, worktrees, CLI credentials files.

OS keychain only (never written to the daemon folder):

- service: flavor keychain service
- `transcripts/key`: machine transcript data key
- `harness/<name>`: harness sign-in token for sandboxed sessions
- `agent-token:<host>:<agent-id>`: Cortadis agent token

The CLI sign-in token lives in the CLI credentials file, readable only by
its owner. The daemon reads it and does not copy it.

## Precedence

First match wins:

1. CLI flag
2. env var
3. `daemon.toml`
4. agent spec
5. default

`paths::pick` applies that order. Every agent spec field stays a CLI flag
(`FIELDS`).

Examples:

| Setting | Flag | Env | File | Default |
| --- | --- | --- | --- | --- |
| daemon folder | | `CORTADIS_HOME` | | `~/.config/<dir>` |
| socket | `--daemon-socket` | `CORTADIS_DAEMON_SOCKET`, then `CORTADIS_SOCKET` (not a URL) | | `<folder>/daemon.sock` |
| log level | | `CORTADIS_LOG` | `daemon.toml` `log_level` | `info` |
| keychain | | `CORTADIS_KEYCHAIN` | `daemon.toml` `keychain` | `os` |
| Cortadis link | | `CORTADIS_LINK=off` | `daemon.toml` `[cortadis] enabled` | on |
| agent spec field | spec flags | | `-f` file, then stored spec | spec default |

## Agentfiles

Reserved, not implemented: `<daemon folder>/agents/<name>/Agentfile`.

Specs stay `agents/<name>.toml` so current installs keep working. A spec
found at `agents/<name>/spec.toml` is copied to `agents/<name>.toml` on
start if the live spec is missing.

## Migrations

Run once at daemon start (`paths::migrate`). Idempotent. A file is copied
to the new path first; the old path is removed only after the copy exists.
User data is never deleted without a copy.

- leftover `daemon.lock` -> `<socket>.lock` when the live lock is missing
- `agents/<name>/spec.toml` -> `agents/<name>.toml` when the live spec is missing
- plaintext `logs/agents/<name>.log` -> encrypted `transcripts/<name>/session.log` (existing transcript boot)

Nothing else moved in this layout.
