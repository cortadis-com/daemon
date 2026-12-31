# cortadis-daemon-protocol

Local API types for the [Cortadis daemon](https://github.com/cortadis-com/daemon): the JSON-RPC
2.0 methods, params, results and events served over a Unix socket (one JSON object per line).
Used by the daemon itself, the `cortadis` CLI, and the desktop app. Depends only on `serde` and
`serde_json` (plus `dirs`, with the default `paths` feature, for config/socket path resolution).

The first request on every connection is `daemon.hello`; see [`handshake`] for the versioned
negotiation and the full per-version changelog.

## Versioning

This crate's version is independent of the daemon's own version (the workspace version in the
root `Cargo.toml`). It tracks the wire protocol instead:

- The crate version is always `0.N.x`, where `N` is the current [`PROTOCOL_VERSION`] constant
  (`crates/protocol/src/handshake.rs`).
- An **additive** change to the wire protocol (new optional field, new event variant, new
  method that old clients simply never call) bumps the **patch** version: `0.N.x` -> `0.N.(x+1)`.
  `PROTOCOL_VERSION` does not change.
- A **protocol version bump** (`PROTOCOL_VERSION` goes from `N` to `N+1`) is a **new minor**
  version: `0.N.0` -> `0.(N+1).0`.

In short: `PROTOCOL_VERSION` and the crate's minor version always move together. A unit test in
this crate (`handshake::tests::crate_version_matches_protocol_version`) fails the build if they
drift apart, so this is enforced, not just documented.

Since the crate is still `0.x`, every minor bump is a breaking semver change by Cargo's own
rules, which matches reality: clients built against protocol version `N` are not guaranteed to
decode every new shape introduced at version `N+1` (even though the daemon keeps *serving* old
versions down to `MIN_PROTOCOL_VERSION` for backward compatibility).

## License

MIT, see the [repository](https://github.com/cortadis-com/daemon).
