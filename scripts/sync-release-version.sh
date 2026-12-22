#!/usr/bin/env bash
# Run in the release job's checkout of the default branch, never in the tag checkout.
set -euo pipefail
cd "$(dirname "$0")/.."

if [[ "${GITHUB_EVENT_NAME:-}" != release ]]; then
  echo "Only a published release updates the default branch"
  exit 0
fi
if [[ ! "${TAG:-}" =~ ^v?[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
  echo "::error::Expected a release tag like v1.2.3"
  exit 2
fi

ref="refs/heads/${DEFAULT_BRANCH:?}"
git check-ref-format "$ref"
if [[ "$(git symbolic-ref -q HEAD)" != "$ref" ]]; then
  echo "::error::Expected a checkout of $DEFAULT_BRANCH"
  exit 1
fi

files=(Cargo.toml Cargo.lock tools/cffetch/VERSION)
version="${TAG#v}"
release_commit=$(git rev-parse --verify "${GITHUB_SHA:?}^{commit}")
for attempt in 1 2 3; do
  base=$(git rev-parse HEAD)
  if ! git merge-base --is-ancestor "$release_commit" "$base"; then
    echo "::notice::$TAG is outside the history of $DEFAULT_BRANCH. Skipping version sync."
    exit 0
  fi

  bash scripts/bump-version.sh "$version" --if-newer
  if git diff --quiet HEAD -- "${files[@]}"; then
    echo "No version changes to commit"
    exit 0
  fi

  git -c user.name='github-actions[bot]' \
      -c user.email='41898282+github-actions[bot]@users.noreply.github.com' \
      commit --only -m "Sync Cargo and cffetch with release $TAG" -- "${files[@]}"
  if git push origin "HEAD:$ref"; then
    exit 0
  fi

  # Another release or commit may have landed. Recompute on the new tip so
  # we keep its dependency changes and never overwrite a newer version.
  git fetch --no-tags origin "$ref"
  if [[ "$(git rev-parse FETCH_HEAD)" == "$base" || "$attempt" == 3 ]]; then
    echo "::error::Could not push the version commit to $DEFAULT_BRANCH"
    exit 1
  fi
  git switch --detach FETCH_HEAD
done
