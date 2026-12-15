#!/usr/bin/env bash
# Exercise the installer without running its main entry point or changing host users.
set -euo pipefail

installer="$(dirname "$0")/../install.sh"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

sed -n '/^migrate_docker_group() {/,/^}/p; /^write_unit() {/,/^}/p' "$installer" >"$work/functions.sh"
# shellcheck source=/dev/null
source "$work/functions.sh"
export INSTALL_DIR=/opt/crabindex SERVICE_USER=crabindex MODE=update
export UNIT_FILE="$work/crabindex.service" WITH_DOCKER_STATS=0
socket_group=docker

info() { :; }
warn() { :; }
t() { echo "$2"; }
die() {
  echo "$*" >&2
  exit 1
}
docker_socket_group() { echo "$socket_group"; }
id() { echo "crabindex docker unrelated"; }
usermod() { die "unexpected usermod $*"; }
gpasswd() {
  [[ "${fail_removal:-0}" == 0 ]] || return 1
  echo "$*" >>"$work/removed"
}

legacy_unit() {
  cat >"$UNIT_FILE" <<EOF
[Unit]
Description=CrabIndex torrent aggregator
[Service]
User=$SERVICE_USER
ExecStart=$INSTALL_DIR/crabindex
SupplementaryGroups=$1
EOF
}

assert_disabled() {
  grep -Fxq 'InaccessiblePaths=-/var/run/docker.sock' "$UNIT_FILE"
  if grep -q '^SupplementaryGroups=' "$UNIT_FILE"; then
    die 'unexpected supplementary group'
  fi
}

# Do not touch unrelated memberships or custom service users.
MODE=install
legacy_unit docker
migrate_docker_group
write_unit
assert_disabled
MODE=update
legacy_unit unrelated
migrate_docker_group
SERVICE_USER=custom
legacy_unit docker
migrate_docker_group
write_unit
assert_disabled
[[ ! -e "$work/removed" ]]

# A Docker daemon can be down during an upgrade.
SERVICE_USER=crabindex
socket_group=""
legacy_unit docker
if (fail_removal=1; migrate_docker_group) 2>"$work/error"; then
  die 'continued the upgrade after failing to remove a legacy group'
fi
grep -Fq 'retry the update' "$work/error"
migrate_docker_group
write_unit
assert_disabled
[[ "$(cat "$work/removed")" == '-d crabindex docker' ]]

# Without a usable group even an explicit opt-in must not grant root.
WITH_DOCKER_STATS=1
for socket_group in "" root UNKNOWN "docker extra"; do
  write_unit
  assert_disabled
done

# An explicit grant applies only to the new unit, and is reversible on update.
socket_group=docker
write_unit
grep -Fxq 'SupplementaryGroups=docker' "$UNIT_FILE"
if grep -q '^InaccessiblePaths=' "$UNIT_FILE"; then
  die 'the socket is inaccessible despite explicit opt-in'
fi
WITH_DOCKER_STATS=0
migrate_docker_group
write_unit
assert_disabled
[[ "$(cat "$work/removed")" == '-d crabindex docker' ]]

# On the Linux CI runner verify both generated units without starting a service.
if command -v systemd-analyze >/dev/null 2>&1; then
  INSTALL_DIR="$work"
  ln -s /bin/true "$INSTALL_DIR/crabindex"
  for WITH_DOCKER_STATS in 0 1; do
    write_unit
    systemd-analyze verify "$UNIT_FILE"
  done
fi
