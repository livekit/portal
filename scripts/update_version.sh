#!/bin/sh
# Set the project version in the workspace Cargo.toml, python/pyproject.toml and
# js/package.json,
# then sync Cargo.lock and uv.lock. The lockfiles must be committed with the
# bump: a stale Cargo.lock gets rewritten by `cargo build` during the publish
# workflow, dirtying the tree at the tag, and hatch-vcs then stamps the wheels
# with a local dev version that PyPI rejects.
# Usage: scripts/update_version.sh <version>
set -eu

if [ $# -ne 1 ]; then
    echo "usage: $0 <version>" >&2
    exit 1
fi

VERSION=$1
if ! echo "$VERSION" | grep -Eq '^[0-9]+\.[0-9]+\.[0-9]+(-rc\.[0-9]+)?$'; then
    echo "error: '$VERSION' is not a semver (expected X.Y.Z or X.Y.Z-rc.N)" >&2
    exit 1
fi

REPO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"

for file in "$REPO_ROOT/Cargo.toml" "$REPO_ROOT/python/pyproject.toml"; do
    sed "s/^version = \".*\"/version = \"$VERSION\"/" "$file" > "$file.tmp"
    mv "$file.tmp" "$file"
    echo "updated $file"
done

sed "s/^  \"version\": \".*\",/  \"version\": \"$VERSION\",/" "$REPO_ROOT/js/package.json" > "$REPO_ROOT/js/package.json.tmp"
mv "$REPO_ROOT/js/package.json.tmp" "$REPO_ROOT/js/package.json"
echo "updated $REPO_ROOT/js/package.json"

# Every crate (livekit-portal-core, livekit-portal, livekit-portal-ffi, js/wasm) inherits the
# workspace version; fail loudly if one stops doing so and would be skipped.
for crate in livekit-portal-wire livekit-portal-core livekit-portal livekit-portal-ffi; do
    if ! grep -q '^version = { workspace = true }' "$REPO_ROOT/$crate/Cargo.toml"; then
        echo "error: $crate/Cargo.toml does not inherit the workspace version" >&2
        exit 1
    fi
done

# Sync lockfile entries for workspace members to the new version.
(cd "$REPO_ROOT" && cargo update --workspace --offline)
echo "updated $REPO_ROOT/Cargo.lock"

(cd "$REPO_ROOT/python" && uv lock)
echo "updated $REPO_ROOT/python/uv.lock"
