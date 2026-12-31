# Testing

Plain `cargo test --workspace` stays fast: the end-to-end scenario is skipped unless `CORTADIS_E2E=1`.

## Unit and integration tests

```
git submodule update --init
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo test --workspace --features dev
```

Keep `CARGO_TARGET_DIR` on this worktree's `target/` directory.

## End-to-end scenario

`crates/cortadisd/tests/e2e.rs` starts the daemon binary with a temp home, signs in, links, creates an agent bound to a room, and checks that a plain room message is heard, a mention gets a reply, an irrelevant message is passed, a decision card is answered in the room, and a transcript is written. The harness is `crates/fake-acp-agent`.

CI runs the fake-server mode on Ubuntu on every pull request.

### Fake server (default)

The private Cortadis server images are not public, so CI and a local run without a server use the in-process fake from the link tests. It speaks the machine socket and the room REST the daemon uses: messages, mentions, cards, and `pass`.

```
CORTADIS_E2E=1 cargo test -p cortadisd --test e2e -- --nocapture
```

### Real local server

Point the same test at a server you already run:

```
CORTADIS_E2E=1 \
CORTADIS_E2E_URL=http://127.0.0.1:8090 \
CORTADIS_E2E_TOKEN=... \
CORTADIS_E2E_ROOM=eng \
cargo test -p cortadisd --test e2e -- --nocapture
```

`CORTADIS_E2E_HANDLE` defaults to `ada`. `CORTADIS_E2E_SOCKET` defaults to the WebSocket URL that goes with the API. If the token is omitted, the test tries `POST /auth/dev`.

### Containers

This scenario does not start containers. If a later check needs Docker, use OrbStack only, never Docker Desktop.
