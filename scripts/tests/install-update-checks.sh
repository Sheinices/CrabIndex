#!/usr/bin/env bash
# Run only the update probes. No real service, crontab, socket or container is used.
set -euo pipefail

installer="$(dirname "$0")/../install.sh"
functions_file="$(mktemp)"
trap 'rm -f "$functions_file"' EXIT

sed -n '
  /^port_in_use() {/,/^}/p
  /^enable_cron_service() {/,/^}/p
  /^current_crontab_is_sync() {/,/^}/p
  /^run_managed_container() {/,/^}/p
' "$installer" >"$functions_file"
# shellcheck source=/dev/null
source "$functions_file"

# A match before a large amount of output must still succeed with pipefail.
ss() {
  printf 'LISTEN 0 128 127.0.0.1:9117 0.0.0.0:*\n'
  awk 'BEGIN { for (i = 0; i < 20000; i++) print "LISTEN 0 128 [::]:9999 [::]:*" }'
}
netstat() {
  printf 'header\nsecond header\ntcp 0 0 127.0.0.1.9118 0.0.0.0:* LISTEN\n'
}
port_in_use 9117
if port_in_use 117; then
  echo 'matched a port suffix' >&2
  exit 1
fi

# Hide the host ss executable for the fallback branch, including on Linux CI.
(
  unset -f ss
  command() {
    if [[ "$*" == "-v ss" ]]; then
      return 1
    fi
    builtin command "$@"
  }
  port_in_use 9118
)

export SERVICE_USER=crabindex DB_SYNC_MARKER='# crabindex-db: sync'
crontab() {
  printf '%s\n' "$DB_SYNC_MARKER"
  awk 'BEGIN { for (i = 0; i < 20000; i++) print "# job description" }'
  return "${tab_exit:-0}"
}
current_crontab_is_sync
if tab_exit=1 current_crontab_is_sync; then
  echo 'accepted a failed crontab command' >&2
  exit 1
fi

enabled=""
systemctl() {
  case "$1" in
    list-unit-files)
      if [[ "$2" == "crond.service" ]]; then
        printf 'crond.service enabled\n'
      fi
      ;;
    enable) enabled="$3" ;;
    *) exit 1 ;;
  esac
}
enable_cron_service
[[ "$enabled" == "crond" ]]

# A name collision must leave a container created by the operator alone.
export MANAGED_LABEL=managed
docker() {
  if [[ "$1" != "ps" ]]; then
    echo "unexpected docker action: $1" >&2
    exit 1
  fi
  printf 'other-container\n'
}
managed_container_exists() { return 1; }
container_ready() { [[ "$2" == other-container ]]; }
warn() { :; }
t() { echo "$2"; }
run_managed_container test-name ignored
