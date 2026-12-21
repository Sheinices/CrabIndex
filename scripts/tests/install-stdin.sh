#!/usr/bin/env bash
# Issue #4: run the installer in check mode, both from a file and via a pipe.
set -euo pipefail

installer="$(dirname "$0")/../install.sh"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
export INSTALL_DIR="$work/install" LC_ALL=C
unset CRABINDEX_LANG CRABINDEX_DB

cp "$installer" "$work/install.sh"
cd "$work"

# A piped installer must ignore a stray binary in the working directory.
mkdir release
touch crabindex release/crabindex
cat >>install.sh <<'EOF'
release_asset_url() { printf '%s' "$PWD/release"; }
resolve_bundle
printf 'bundle=%s\n' "$BUNDLE_ROOT"
EOF

bash install.sh --check --yes >file.log
grep -Fxq "bundle=$PWD" file.log

if ! cat install.sh | bash -s -- --check --yes >pipe.log 2>pipe.err || [[ -s pipe.err ]]; then
  cat pipe.err >&2
  exit 1
fi
grep -Fxq "bundle=$PWD/release" pipe.log

cat install.sh | bash -s -- --check --yes --bundle "$PWD" >explicit.log
grep -Fxq "bundle=$PWD" explicit.log

# Use util-linux script for a real controlling terminal on the Linux runner.
if [[ "$(uname -s)" != Linux ]]; then
  exit 0
fi

# Catch the sudo-rs hang even on runners with classic sudo. No root required.
cat >interactive.sh <<'EOF'
read() {
  if [[ -t 0 && "$BASH_SUBSHELL" -ne 0 ]]; then
    echo 'Attempt to read the terminal from a subshell' >&2
    exit 1
  fi
  builtin read "$@"
}
EOF
cat install.sh >>interactive.sh
cat >>interactive.sh <<'EOF'
port_in_use() { [[ "$1" == 9117 ]]; }
weak_system() { return 1; }

resolve_listen_port
[[ "$LISTEN_PORT" == 9119 && "$PORT_WRITE" == 1 ]]

choose_admin_path ""
[[ "$ADMIN_PATH" == /my-panel ]]

CONFIG_CREATED=1
decide_db_source
[[ "$DB_MODE" == parse && "$CRONTAB_DB_MODE" == parse ]]

confirm 'Continue?'
echo 'prompts complete'
EOF

# Retry invalid language, busy port and reserved admin path before continuing.
printf '%s\n' 0 1 9117 9119 2 api my-panel 2 y |
  timeout 10s script -qec 'cat interactive.sh | bash -s -- --check' /dev/null >tty.log || {
    cat tty.log >&2
    exit 1
  }
grep -Fq 'Проверка системы:' tty.log
grep -Fq 'prompts complete' tty.log
