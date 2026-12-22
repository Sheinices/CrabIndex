#!/usr/bin/env bash
# Exercise the installer's real YAML writer and service probes with a fake Docker CLI.
set -euo pipefail

root="$(cd "$(dirname "$0")/../.." && pwd)"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

sed -n '
  /^t() {/,/^}/p
  /^info() {/p
  /^warn() {/p
  /^yaml_section_get() {/,/^}/p
  /^replace_content() {/,/^}/p
  /^yaml_section_set() {/,/^}/p
  /^managed_container_exists() {/,/^# install \/ update \/ uninstall/p
' "$root/scripts/install.sh" >"$work/functions.sh"
# shellcheck source=/dev/null
source "$work/functions.sh"

export INSTALL_DIR="$work" SERVICE_USER=fixture MANAGED_LABEL=crabindex.managed=1
export FLARESOLVERR_IMAGE=browser FLARESOLVERR_CPUS=1 FLARESOLVERR_MEMORY=1536m
export CFFETCH_CPUS=0.5 CFFETCH_MEMORY=256m CONFIG_IS_JSON=0 UI_LANG=en
export BUNDLE_ROOT="$work/bundle" RELEASE_REPO=Sheinices/CrabIndex FROM_SOURCE=0
cfg="$work/init.yaml"
calls="$work/calls"
log="$work/install.log"
bash "$root/scripts/package-cffetch.sh" "$BUNDLE_ROOT"
context="$BUNDLE_ROOT/tools/cffetch"
version="$(<"$context/VERSION")"
image="ghcr.io/sheinices/crabindex-cffetch:$version"
local_image="crabindex-cffetch:$version"
grep -Fq 'image: ghcr.io/sheinices/crabindex-cffetch:latest' "$BUNDLE_ROOT/docker-compose.example.yml"
grep -Fq 'context: ./tools/cffetch' "$BUNDLE_ROOT/docker-compose.example.yml"

ensure_docker() { [[ "$scenario" != no-docker ]]; }
sleep() { :; }
chown() { :; }

docker() {
  printf '%s\n' "$*" >>"$calls"
  case "$1" in
    ps)
      if [[ "$*" == *'name=^/cffetch$'* && "$scenario" == upgrade-* ]]; then
        echo previous
      fi
      ;;
    image)
      [[ "$scenario" == cached && "$3" == "$image" ]] ||
        [[ "$scenario" == local-cache && "$3" == "$local_image" ]]
      ;;
    pull)
      if [[ "$scenario" == fallback || "$scenario" == *build-failed ]]; then
        echo '401 unauthorized' >&2
        return 1
      fi
      echo "Pulled $2"
      ;;
    build)
      [[ "$scenario" != *build-failed && -f "$4/Dockerfile" ]] || return 1
      echo "Built $3"
      ;;
    create)
      if [[ "$*" == *'--shm-size 512m'* ]]; then
        echo browser-id
      elif [[ "$scenario" == denied ]]; then
        echo '401 unauthorized' >&2
        return 125
      else
        echo helper-id
      fi
      ;;
    inspect)
      if [[ "$scenario" == stopped && "$4" == helper-id ]]; then
        echo false
      else
        echo true
      fi
      ;;
    start) [[ "$scenario" != start-failed || "$2" != helper-id ]] ;;
    stop | rename | rm) : ;;
    *) echo "unexpected docker command: $*" >&2; exit 1 ;;
  esac
}

curl() {
  case "$*" in
    *127.0.0.1:8191/)
      [[ "$scenario" != browser-down ]] || return 7
      echo '{"msg":"FlareSolverr is ready!"}'
      ;;
    *127.0.0.1:8192/health)
      if [[ "$scenario" == unhealthy ]]; then
        echo '{"ok":false}'
      elif [[ "$scenario" == upgrade-rollback ]] && ! grep -Fxq 'start previous' "$calls"; then
        return 7
      else
        echo '{"ok": true, "proxy": false}'
      fi
      ;;
    *) echo "unexpected URL: $*" >&2; exit 1 ;;
  esac
}

check_install() {
  scenario="$1"
  export CFFETCH_IMAGE="${4:-}"
  cp "$root/Data/example.yaml" "$cfg"
  : >"$calls"
  install_flaresolverr >"$log" 2>&1
  if [[ "$(yaml_section_get flaresolverr enable "$cfg")" != "$2" ||
        "$(yaml_section_get cffetch enable "$cfg")" != "$3" ]]; then
    echo "wrong service flags in $scenario" >&2
    cat "$log" "$calls" >&2
    exit 1
  fi
  if [[ "$3" == true ]]; then
    grep -Fq 'cffetch is ready' "$log"
    [[ "$(yaml_section_get cffetch url "$cfg")" == http://127.0.0.1:8192/fetch ]]
  elif grep -Fq 'cffetch is ready' "$log"; then
    echo "reported a failed service as ready in $scenario" >&2
    exit 1
  fi
}

never_called() {
  if grep -Eq "$1" "$calls"; then
    echo "unexpected Docker command in $scenario" >&2
    cat "$calls" >&2
    exit 1
  fi
}

check_install fresh true true
grep -Eq '^create .* -e LOG_LEVEL=warning -e LOG_HTML=false .* browser$' "$calls"
[[ "$(grep -c -- '- LOG_LEVEL=warning$' "$BUNDLE_ROOT/docker-compose.example.yml")" -eq 2 ]]
[[ "$(grep -c -- '- LOG_HTML=false$' "$BUNDLE_ROOT/docker-compose.example.yml")" -eq 2 ]]
grep -Fxq "pull $image" "$calls"
grep -Fq "256m $image" "$calls"
never_called '^build '
check_install cached true true
grep -Fq "256m $image" "$calls"
never_called '^(pull|build) '
check_install local-cache true true
grep -Fq "256m $local_image" "$calls"
never_called '^(pull|build) '
FROM_SOURCE=1 check_install from-source true true
grep -Fxq "build -t $local_image $context" "$calls"
never_called '^(image|pull) '
check_install custom true true registry.example.test/custom:1
grep -Fq '256m registry.example.test/custom:1' "$calls"
grep -Fq -- '--label crabindex.cffetch.custom=1' "$calls"
never_called '^(image|pull|build) '

# Issue #3. A registry refusal must not enable a missing service.
check_install fallback true true
grep -Fxq "pull $image" "$calls"
grep -Fq '401 unauthorized' "$log"
grep -Fxq "build -t $local_image $context" "$calls"
grep -Fq "256m $local_image" "$calls"
check_install denied true false registry.example.test/private:1
grep -Fq '401 unauthorized' "$log"
grep -Fq 'FlareSolverr alone' "$log"
never_called '^(image|pull|build) |^start helper-id'
check_install build-failed true false
grep -Fq 'FlareSolverr alone' "$log"
never_called '^start helper-id'
check_install start-failed true false
check_install unhealthy true false
check_install stopped true false
check_install no-docker false false
[[ ! -s "$calls" ]]
check_install browser-down false false
never_called '^(image|pull|build) |^start helper-id'

# Invalid version data must never become Docker arguments.
echo 'unexpected version' >"$context/VERSION"
check_install bad-version true false
never_called '^(image|pull|build) |^start helper-id'
printf '%s\n' "$version" >"$context/VERSION"

# Failure before starting a replacement must never stop a working container.
check_install upgrade-build-failed true true
never_called '^(stop|rm|rename) previous'
check_install upgrade-rollback true true
grep -Fxq 'start previous' "$calls"
grep -Fxq 'rm -f helper-id' "$calls"
never_called '^rm .*previous'
check_install upgrade-success true true
grep -Fxq 'rm previous' "$calls"

cp "$cfg" "$work/saved.yaml"
CONFIG_IS_JSON=1 configure_cf_bypass 0 >"$log" 2>&1
cmp "$cfg" "$work/saved.yaml"
grep -Fq 'init.conf' "$log"

# Run the real container entrypoint under a temporary application root.
app="$work/app"
mkdir -p "$app"/{config,defaults,Data}
sed "s|/app/|$app/|g" "$root/entrypoint.sh" >"$work/entrypoint.sh"
cp "$root/Data/example.yaml" "$app/defaults/init.yaml"
touch "$app/crabindex"
chmod +x "$app/crabindex"
cfg="$app/config/init.yaml"

CRABINDEX_COMPOSE_SERVICES=1 sh "$work/entrypoint.sh" true >"$log"
[[ "$(yaml_section_get cffetch url "$cfg")" == http://cffetch:8192/fetch ]]
[[ "$(yaml_section_get flaresolverr url "$cfg")" == http://host.docker.internal:8191/v1 ]]

# Existing and imported configs can intentionally refer to loopback.
cp "$root/Data/example.yaml" "$cfg"
CRABINDEX_COMPOSE_SERVICES=1 sh "$work/entrypoint.sh" true >"$log"
cmp "$cfg" "$app/defaults/init.yaml"
mv "$cfg" "$app/Data/init.yaml"
CRABINDEX_COMPOSE_SERVICES=1 sh "$work/entrypoint.sh" true >"$log"
cmp "$cfg" "$app/Data/init.yaml"
rm "$cfg" "$app/Data/init.yaml"
CRABINDEX_COMPOSE_SERVICES=0 sh "$work/entrypoint.sh" true >"$log"
cmp "$cfg" "$app/defaults/init.yaml"
