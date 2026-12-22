#!/usr/bin/env bash
# Disposable checkouts of a local repository. No GitHub token or network.
set -euo pipefail

root=$(cd "$(dirname "$0")/../.." && pwd)
sandbox=$(mktemp -d)
trap 'rm -rf "$sandbox"' EXIT
export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1 GIT_ALLOW_PROTOCOL=file
export CARGO_NET_OFFLINE=true
export GITHUB_EVENT_NAME=release DEFAULT_BRANCH=trunk

git init --quiet --initial-branch="$DEFAULT_BRANCH" "$sandbox/source"
cd "$sandbox/source"
git config user.name "Release test"
git config user.email "fixture@example.invalid"
mkdir -p scripts tools/cffetch
cp "$root/scripts/bump-version.sh" "$root/scripts/sync-release-version.sh" scripts/

cat > Cargo.toml <<'TOML'
[workspace]
members = ["crates/*"]
resolver = "2"

[workspace.package]
version = "1.5.9"
TOML
for crate in crabindex crab-core; do
  mkdir -p "crates/$crate/src"
  touch "crates/$crate/src/lib.rs"
  cat > "crates/$crate/Cargo.toml" <<TOML
[package]
name = "$crate"
version.workspace = true
edition = "2021"
TOML
done
echo 1.5.9 > tools/cffetch/VERSION
cargo generate-lockfile
git add .
git commit --quiet -m "Initial workspace"
git tag -a v1.5.10 -m "Release from the UI"
GITHUB_SHA=$(git rev-parse HEAD)
export GITHUB_SHA

origin="$sandbox/origin.git"
git clone --quiet --bare . "$origin"
git remote add origin "$origin"
git clone --quiet "$origin" "$sandbox/other"
git clone --quiet "$origin" "$sandbox/newer"

sync_version() {
  TAG="$1" bash scripts/sync-release-version.sh
}

remote_tip() {
  git -C "$origin" rev-parse "refs/heads/$DEFAULT_BRANCH"
}

assert_version() {
  local expected=$1
  git -C "$origin" show HEAD:Cargo.toml | grep -Fx "version = \"$expected\""
  test "$(git -C "$origin" show HEAD:Cargo.lock | grep -Fxc "version = \"$expected\"")" = 2
  test "$(git -C "$origin" show HEAD:tools/cffetch/VERSION)" = "$expected"
}

# Older versions, manual rebuilds and unrelated tags must not write to the branch.
sync_version v1.5.8
GITHUB_EVENT_NAME=workflow_dispatch sync_version v9.0.0
other_commit=$(git commit-tree 'HEAD^{tree}' -m "Unrelated branch")
GITHUB_SHA="$other_commit" sync_version v9.0.0 > "$sandbox/unrelated.log"
grep -q 'outside the history' "$sandbox/unrelated.log"
if sync_version 'v1.5.10/invalid' > "$sandbox/invalid.log" 2>&1; then
  echo "Accepted an invalid release tag" >&2
  exit 1
fi
grep -q 'Expected a release tag' "$sandbox/invalid.log"
test "$(remote_tip)" = "$GITHUB_SHA"

# An unrelated staged file must stay out of the bot commit.
echo "unrelated" > local.txt
git add local.txt
sync_version v1.5.10
assert_version 1.5.10
test "$(git -C "$origin" rev-parse 'v1.5.10^{commit}')" = "$GITHUB_SHA"
expected_files=$(printf '%s\n' Cargo.lock Cargo.toml tools/cffetch/VERSION)
test "$(git -C "$origin" diff --name-only HEAD^ HEAD)" = "$expected_files"
cargo metadata --locked --format-version 1 >/dev/null

# Repair a partial version edit even when the manifest already matches the tag.
git show HEAD^:Cargo.lock > Cargo.lock
git show HEAD^:tools/cffetch/VERSION > tools/cffetch/VERSION
git commit --quiet --only -m "Only Cargo.toml was updated" -- Cargo.lock tools/cffetch/VERSION
git push --quiet origin "HEAD:refs/heads/$DEFAULT_BRANCH"
sync_version v1.5.10
assert_version 1.5.10
git diff --exit-code HEAD~2 HEAD -- Cargo.lock tools/cffetch/VERSION

# Accept a numeric tag and make repeated events idempotent.
sync_version 1.6.0
assert_version 1.6.0
published=$(remote_tip)
sync_version 1.6.0
sync_version v1.5.10
test "$(remote_tip)" = "$published"

# A slower job still has 1.5.9 locally. Its first push loses the race.
cd "$sandbox/other"
sync_version v1.5.11 > "$sandbox/older.log" 2>&1 || {
  cat "$sandbox/older.log"
  exit 1
}
test "$(remote_tip)" = "$published"
assert_version 1.6.0

# If the pending version is higher, retry with the published commit as parent.
cd "$sandbox/newer"
sync_version v1.6.1 > "$sandbox/newer.log" 2>&1 || {
  cat "$sandbox/newer.log"
  exit 1
}
test "$(git -C "$origin" rev-parse HEAD^)" = "$published"
assert_version 1.6.1
echo "Release version sync passed"
