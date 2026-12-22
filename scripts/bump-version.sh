#!/usr/bin/env bash
# Bump the workspace and cffetch versions together. Keep Cargo.lock in step
# so the locked builds in CI and the release workflow keep working.
#
#   scripts/bump-version.sh 1.2.3        # set version, refresh Cargo.lock, verify --locked
#   scripts/bump-version.sh 1.2.3 --if-newer  # leave a newer workspace version alone
#   scripts/bump-version.sh 1.2.3 --tag  # ...and create the git tag v1.2.3 (after you commit)
#
# Only the workspace members are touched in Cargo.lock (`cargo update --workspace`), third-party
# dependencies stay pinned; no network access is needed.
set -euo pipefail
cd "$(dirname "$0")/.."

version="${1:-}"
mode="${2:-}"
if [[ ! "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ || ! "$mode" =~ ^(--if-newer|--tag)?$ ]]; then
  echo "usage: $0 X.Y.Z [--if-newer|--tag]" >&2
  exit 2
fi

current=$(sed -n 's/^version = "\([^"]*\)"/\1/p' Cargo.toml | head -1)
if [[ "$mode" == --if-newer ]]; then
  if [[ ! "$current" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
    echo "Cannot determine the current workspace version" >&2
    exit 1
  fi
  if [[ "$(printf '%s\n' "$current" "$version" | sort -V | tail -1)" != "$version" ]]; then
    echo "Keeping newer workspace version $current (release $version)"
    exit 0
  fi
fi

if [[ "$current" == "$version" ]]; then
  echo "Cargo.toml already at $version"
else
  # first `version = "..."` in Cargo.toml is [workspace.package]; awk instead of sed's `0,/re/`,
  # which BSD sed (macOS) does not support
  awk -v cur="$current" -v new="$version" '!done && $0 == "version = \"" cur "\"" { $0 = "version = \"" new "\""; done = 1 } { print }' Cargo.toml > Cargo.toml.tmp && mv Cargo.toml.tmp Cargo.toml
  echo "Cargo.toml: $current -> $version"
fi

printf '%s\n' "$version" > tools/cffetch/VERSION

# refresh the workspace members' entries in Cargo.lock without touching dependencies
cargo update --workspace --quiet
# prove the lock file is consistent the way CI checks it
cargo metadata --locked --format-version 1 >/dev/null
echo "Cargo.lock: in step with $version"

if [[ "$mode" == "--tag" ]]; then
  if [[ -n "$(git status --porcelain Cargo.toml Cargo.lock tools/cffetch/VERSION)" ]]; then
    echo "commit Cargo.toml, Cargo.lock and tools/cffetch/VERSION first, then tag" >&2
    exit 1
  fi
  git tag "v$version"
  echo "tag v$version created: git push origin main v$version"
elif [[ -z "$mode" && -z "${GITHUB_ACTIONS:-}" ]]; then
  echo "next: git add Cargo.toml Cargo.lock tools/cffetch/VERSION && git commit -m \"v$version\" && git tag v$version && git push origin main v$version"
fi
