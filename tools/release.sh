#!/bin/bash
# tools/release.ps1 for a Mac: sets the app's version, commits, tags v<version> and pushes. GitHub
# Actions then builds, signs and publishes both systems' files; no key is needed here.
#   tools/release.sh 0.6.0
set -euo pipefail
cd "$(dirname "$0")/.."
version=${1:-}
fail() { echo "$1" >&2; exit 1; }
[[ $version =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || fail "version must look like 1.2.3"

# Releases come from main as it is on GitHub, nothing else.
branch=$(git rev-parse --abbrev-ref HEAD)
[ "$branch" = main ] || fail "releases are cut from main (this is $branch)"
[ -z "$(git status --porcelain)" ] || fail "commit or stash your changes first"
git fetch origin main --quiet
[ "$(git rev-parse HEAD)" = "$(git rev-parse origin/main)" ] ||
    fail "main isn't the same as origin/main; pull or push first"

sed -i '' "s/^version = \".*\"/version = \"$version\"/" app/Cargo.toml
cargo check -p music-app --quiet # updates Cargo.lock
git add app/Cargo.toml Cargo.lock
git commit -m "Release $version"
git tag "v$version"
git push origin HEAD "v$version"
echo "Pushed v$version. The build is at https://github.com/Taxents/Ember/actions"
