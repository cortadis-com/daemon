#!/usr/bin/env bash
# Daemon issue #49 item 6 ("Protocol stability"): proves a client built
# against the previously published cortadis-daemon-protocol can still parse
# what the current daemon's types produce.
#
# Nothing is published to crates.io yet, so this looks up the latest version
# there itself (the crates.io API, not `cargo info`, which would otherwise
# resolve to this workspace's own path dependency instead of the published
# one). If no version is published, it prints a skip message and exits 0 so
# CI stays green until the first release; once one exists, it builds
# crates/protocol-compat (not a workspace member, see its Cargo.toml) against
# that version and runs its tests.
set -euo pipefail

CRATE=cortadis-daemon-protocol
REPO_ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
COMPAT_SRC="$REPO_ROOT/crates/protocol-compat"

api_response=$(curl -fsS \
  -H "User-Agent: cortadis-daemon-ci (https://github.com/cortadis-com/daemon)" \
  "https://crates.io/api/v1/crates/$CRATE" 2>/dev/null) || api_response=""

if [ -z "$api_response" ]; then
  echo "skip: no published version of $CRATE found on crates.io yet; nothing to check against."
  exit 0
fi

prev_version=$(printf '%s' "$api_response" | grep -o '"max_stable_version":"[^"]*"' | head -1 | cut -d'"' -f4)
if [ -z "$prev_version" ] || [ "$prev_version" = "null" ]; then
  echo "skip: $CRATE is on crates.io but has no stable version yet; nothing to check against."
  exit 0
fi

echo "checking compatibility with $CRATE $prev_version (last published) ..."

workdir=$(mktemp -d)
trap 'rm -rf "$workdir"' EXIT
cp -R "$COMPAT_SRC/." "$workdir/"
# The crate's own path dependency on crates/protocol must still resolve from
# the scratch directory.
sed -i.bak "s#path = \"../protocol\"#path = \"$REPO_ROOT/crates/protocol\"#" "$workdir/Cargo.toml"
sed -i.bak "s/=PREV_VERSION/=$prev_version/" "$workdir/Cargo.toml"
rm -f "$workdir/Cargo.toml.bak"

compat_target=${CARGO_TARGET_DIR:-"$REPO_ROOT/target"}/protocol-compat
mkdir -p "$compat_target"
CARGO_TARGET_DIR="$compat_target" cargo test --manifest-path "$workdir/Cargo.toml"
