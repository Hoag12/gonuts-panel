#!/usr/bin/env bash
# Starts the original Go panel for black-box HTTP recording and manual checks.
#
# The command is saved in rust/app-cases/rust-anything.json as the program
# rust-anything runs for `app record` and `app replay`. The harness starts it
# with a fresh working directory, a free port in PORT when no --port is saved,
# and a copy of the `--fresh` snapshot, so this script always points the Go
# server at an isolated state directory. It never reads production data.
#
# Environment:
#   PORT                       listen port (rust-anything sets it); 18888 otherwise
#   GONUTS_DATA_DIR            explicit state directory; defaults to the copied
#                              fixture in rust/app-cases/fixtures/panel-data, or a new
#                              .local-panel-data-* directory
#   GONUTS_GO_BIN              Go executable; .tools/go/bin/go.exe otherwise
#   GONUTS_LOCAL_PASSWORD      test password for /auth/local; fixed default
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"

# Git Bash reports POSIX paths; the Go binary is a native Windows program and
# cannot resolve them.
win_path() {
  if command -v cygpath >/dev/null 2>&1; then
    cygpath -w "$1"
  else
    printf '%s' "$1"
  fi
}

go_bin="${GONUTS_GO_BIN:-$root/.tools/go/bin/go.exe}"
if [ ! -x "$go_bin" ]; then
  go_bin="go"
fi

port="${PORT:-${GONUTS_PORT:-18888}}"

bin_dir="$root/rust/target/original"
server_bin="$bin_dir/gonuts-panel"
case "$(uname -s)" in
  MINGW* | MSYS* | CYGWIN*) server_bin="$server_bin.exe" ;;
esac

# rust-anything copies every --fresh path into the working directory of each
# server start. When this script runs from such a copy, use the seeded fixture
# there so the known session, pairing code, and credential hashes are what the
# recorded requests exercise. Every other invocation gets its own throwaway
# copy, so the committed fixture is never mutated.
if [ -n "${GONUTS_DATA_DIR:-}" ]; then
  data_dir="$GONUTS_DATA_DIR"
elif [ -f "$PWD/rust/app-cases/fixtures/panel-data/state.json" ] &&
  [ "$(cd "$PWD" && pwd -P)" != "$(cd "$root" && pwd -P)" ]; then
  data_dir="$(win_path "$PWD/rust/app-cases/fixtures/panel-data")"
else
  data_dir_posix="$(mktemp -d "$root/.local-panel-data-XXXXXX")"
  trap 'rm -rf "$data_dir_posix"' EXIT
  if [ -f "$root/rust/app-cases/fixtures/panel-data/state.json" ]; then
    cp -R "$root/rust/app-cases/fixtures/panel-data/." "$data_dir_posix/"
  fi
  data_dir="$(win_path "$data_dir_posix")"
fi

export GONUTS_ADDR="127.0.0.1:$port"
export GONUTS_PUBLIC_BASE_URL="http://127.0.0.1:$port"
export GONUTS_DATA_DIR="$data_dir"
# Loopback dev auth is what makes the seeded session and the auth-shell cases
# reproducible; production never runs with it.
export GONUTS_DEV_LOGIN=1
export GONUTS_LOCAL_USER="local"
export GONUTS_LOCAL_PASSWORD="${GONUTS_LOCAL_PASSWORD:-gonuts-local-test}"
export GONUTS_COOKIE_SECURE=0
# Any other GONUTS_* setting in the caller's environment would change the
# recorded behavior; clear the ones this harness does not pin explicitly.
unset GONUTS_LOCAL_PASSWORD_HASH GONUTS_AUTH_DISABLED GONUTS_ALLOW_UNAUTH_LAN \
  GONUTS_EXTRA_ORIGINS GONUTS_HIDE_LOCAL_LOGIN GONUTS_PANEL_CACHE_BYTES \
  GONUTS_TRUST_PROXY GONUTS_REMOTE_STATE_URL GONUTS_DISCORD_CLIENT_ID \
  GONUTS_DISCORD_CLIENT_SECRET GONUTS_DISCORD_API_BASE GONUTS_OAUTH_AUTHORIZE_URL

mkdir -p "$bin_dir"
# -buildvcs=false keeps the build working on checkouts whose git ownership does
# not match the current user (the recording harness never needs the stamp).
(cd "$root/panel" && "$go_bin" build -buildvcs=false -o "$server_bin" ./cmd/gonuts-panel)
exec "$server_bin"
