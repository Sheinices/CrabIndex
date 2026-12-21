#!/usr/bin/env bash
# Include the same self-contained Docker build context in every release bundle.
set -euo pipefail

root="$(cd "$(dirname "$0")/.." && pwd)"
bundle="${1:?usage: package-cffetch.sh BUNDLE_DIR}"
src="$root/tools/cffetch"
version="$(awk -F '"' '/^version = / { print $2; exit }' "$root/Cargo.toml")"
if [[ -z "$version" || "$(tr -d '\r' < "$src/VERSION")" != "$version" ]]; then
  echo "cffetch and Cargo.toml versions differ. Run scripts/bump-version.sh first." >&2
  exit 1
fi

mkdir -p "$bundle/tools/cffetch"
# Keep the Docker tag free of carriage returns even on Windows checkouts.
printf '%s\n' "$version" > "$bundle/tools/cffetch/VERSION"
for file in .dockerignore Dockerfile app.py requirements.txt test_app.py README.md; do
  cp "$src/$file" "$bundle/tools/cffetch/"
done
cp "$root/docker-compose.example.yml" "$bundle/"
