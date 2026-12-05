#!/usr/bin/env bash
# Starts the original Go panel for black-box HTTP recording and manual checks.
#
# The command is saved in rust/app-cases/rust-anything.json as the program
# rust-anything runs for `app record` and `app replay`. The harness starts it
# with a fresh working directory, a free port in PORT when no --port is saved,
# and a copy of the `--fresh` snapshot, so this script always points the Go
# server at an isolated state directory. It never reads production data.
#
# The Go binary is built from an LF-clean export of the tracked `panel/` tree,
# never from this checkout's working tree: a Windows `core.autocrlf=true`
# checkout rewrites the embedded HTML/CSS/JS to CRLF, while the deployment
# target is Linux/LF. `git archive` with EOL conversion disabled writes the
# canonical blobs, and the export is cached under the ignored `.tools/` folder.
#
# Environment:
#   PORT                       listen port (rust-anything sets it); 18888 otherwise
#   GONUTS_DATA_DIR            explicit state directory; defaults to the copied
#                              fixture in rust/app-cases/fixtures/panel-data, or a new
#                              .local-panel-data-* directory
#   GONUTS_GO_BIN              explicit go1.27.3 binary; .tools/go/bin/go.exe otherwise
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

# The checkout's git ownership does not match the current user, so every git
# invocation allows this working tree explicitly instead of changing config.
git_panel() {
  git -c safe.directory="$root" -C "$root" "$@"
}

# MSYS/Cygwin expose cygpath even when w64devkit's `uname` comes first in PATH
# and answers Windows_NT instead of MINGW*/MSYS*. Both mean a native Windows
# binary and the taskkill fallback; Linux has neither.
is_windows() {
  case "$(uname -s)" in
    MINGW* | MSYS* | CYGWIN* | Windows_NT) return 0 ;;
  esac
  command -v cygpath >/dev/null 2>&1
}

# `$!` is an MSYS pid; taskkill wants the native Windows pid. /proc/<pid>/winpid
# provides the mapping, with `ps -W` as a fallback for unusual mounts.
winpid_of() {
  local pid="$1" winpid
  winpid="$(cat "/proc/$pid/winpid" 2>/dev/null || true)"
  if [ -z "$winpid" ]; then
    winpid="$(ps -W 2>/dev/null | awk -v pid="$pid" '$1 == pid { print $4; exit }')"
  fi
  printf '%s\n' "$winpid"
}

force_kill() {
  local pid="$1" winpid
  winpid="$(winpid_of "$pid")"
  if [ -n "$winpid" ]; then
    taskkill //F //PID "$winpid" >/dev/null 2>&1
  else
    kill -KILL "$pid" 2>/dev/null
  fi
}

# Runs the server as a supervised child and returns one stable status:
#   - no stop was requested: the child's own exit status, unchanged, so a
#     server crash stays visible to the caller;
#   - TERM/INT/HUP was forwarded: 0 once the child is really gone when it
#     exited cleanly, died from one of the forwarded signals, or had to be
#     force-killed by the Windows taskkill fallback (a native Windows binary
#     cannot receive an MSYS signal). Any other status is still passed through,
#     so a server that crashes while handling the stop request is not hidden.
#
# `wait` returns 128+signal when a trap interrupts it; that value is not a
# child status. The loop retries until a `wait` completes without a new signal,
# so an interrupted wait can never leak 143 into the wrapper's exit status when
# the server itself exits 0. Bash keeps the last status of an asynchronous
# child, so a retry after the child has already exited returns that same status.
supervise() {
  local server_pid stop_requested="" forced_kill="" interrupted="" rc=0 force_pid=""
  "$@" &
  server_pid=$!
  forward_signal() {
    if kill "-$1" "$server_pid" 2>/dev/null; then
      # MSYS can signal MSYS children. A native Windows child may accept the
      # signal successfully yet never exit, so escalate once after a short
      # grace period instead of hanging shutdown forever.
      if is_windows; then
        (
          sleep 1
          if kill -0 "$server_pid" 2>/dev/null; then
            force_kill "$server_pid" || true
          fi
        ) &
        force_pid=$!
      fi
      return 0
    fi
    if is_windows; then
      if force_kill "$server_pid"; then
        forced_kill=1
        return 0
      fi
    fi
    return 1
  }
  on_stop() {
    stop_requested=1
    interrupted=1
    forward_signal "$1" || true
  }
  trap 'on_stop TERM' TERM
  trap 'on_stop INT' INT
  trap 'on_stop HUP' HUP
  while :; do
    interrupted=""
    if wait "$server_pid"; then
      rc=0
    else
      rc=$?
    fi
    if [ -n "$interrupted" ]; then
      continue
    fi
    break
  done
  trap - TERM INT HUP
  if [ -n "$force_pid" ]; then
    kill "$force_pid" 2>/dev/null || true
    wait "$force_pid" 2>/dev/null || true
  fi
  if [ -z "$stop_requested" ]; then
    return "$rc"
  fi
  # 137 is the Windows taskkill escalation; a stop was requested, so every
  # native process that could not handle TERM is still an intentional stop.
  case "$rc" in
    0 | 129 | 130 | 137 | 143) return 0 ;;
  esac
  if [ -n "$forced_kill" ]; then
    return 0
  fi
  return "$rc"
}

main() {
  go_bin="${GONUTS_GO_BIN:-$root/.tools/go/bin/go.exe}"
  if [ ! -f "$go_bin" ]; then
    echo "run-original: Go 1.27.3 is required at $go_bin, but it does not exist" >&2
    echo "run-original: install the local toolchain (see .tools/setup-toolchains.sh) or set GONUTS_GO_BIN explicitly" >&2
    exit 1
  fi
  go_version="$("$go_bin" version 2>/dev/null || true)"
  case "$go_version" in
    *"go1.27.3 "* | *"go1.27.3") ;;
    *)
      echo "run-original: $go_bin reports '${go_version:-no version output}', but the recording baseline requires go1.27.3" >&2
      echo "run-original: refusing to run; the harness never falls back to an unpinned Go from PATH" >&2
      exit 1
      ;;
  esac

  port="${PORT:-${GONUTS_PORT:-18888}}"

  bin_dir="$root/rust/target/original"
  # Cache by the panel tree, not the branch head: Rust-only commits must not
  # force a cold Go build inside rust-anything's 60-second startup window.
  panel_rev="$(git_panel rev-parse HEAD:panel)"
  server_bin="$bin_dir/gonuts-panel-$panel_rev"
  if is_windows; then server_bin="$server_bin.exe"; fi

  # Build the original from an export of the committed `panel/` tree. The EOL
  # overrides keep `git archive` from applying this machine's `core.autocrlf`;
  # the archived blobs are LF, which is what a Linux checkout serves.
  export_root="$root/.tools"
  src_dir="$export_root/original-panel-src-$panel_rev"
  if [ ! -f "$src_dir/.ready" ]; then
    mkdir -p "$export_root"
    tmp_dir="$(mktemp -d "$export_root/original-panel-tmp-XXXXXX")"
    trap 'rm -rf "$tmp_dir"' EXIT
    git_panel -c core.autocrlf=false -c core.eol=lf archive HEAD panel |
      tar -x -C "$tmp_dir"
    # A CRLF export would silently re-record CRLF bodies; fail before building.
    # (tr, not grep: this PATH's BusyBox and MSYS text mode both hide a lone CR.)
    crlf_files="$(find "$tmp_dir/panel/web" -type f \
      \( -name '*.html' -o -name '*.css' -o -name '*.js' -o -name '*.json' \) \
      -print | while IFS= read -r f; do
      if [ -n "$(tr -cd '\r' <"$f")" ]; then printf '%s\n' "$f"; fi
    done)"
    if [ -n "$crlf_files" ]; then
      echo "run-original: the panel export under $tmp_dir contains CRLF:" >&2
      printf '%s\n' "$crlf_files" >&2
      exit 1
    fi
    touch "$tmp_dir/.ready"
    # Drop a leftover from an interrupted export, then publish the new one.
    if [ -d "$src_dir" ] && [ ! -f "$src_dir/.ready" ]; then
      rm -rf "$src_dir"
    fi
    if [ -d "$src_dir" ]; then
      rm -rf "$tmp_dir"
    else
      mv -T "$tmp_dir" "$src_dir" 2>/dev/null || rm -rf "$tmp_dir"
      [ -f "$src_dir/.ready" ] || {
        echo "run-original: could not populate $src_dir" >&2
        exit 1
      }
    fi
    trap - EXIT
  fi

  mkdir -p "$bin_dir"
  if [ ! -f "$server_bin" ]; then
    # -buildvcs=false keeps the build working on checkouts whose git ownership
    # does not match the current user (the recording harness never needs the
    # stamp).
    (
      cd "$src_dir/panel"
      "$go_bin" build -buildvcs=false -o "$server_bin" ./cmd/gonuts-panel
    )
  fi
  if [ "${1:-}" = "--build-only" ]; then
    exit 0
  fi

  # rust-anything copies every --fresh path into the working directory of each
  # server start. When this script runs from such a copy, use the seeded fixture
  # there so the known session, pairing code, and credential hashes are what the
  # recorded requests exercise. Every other invocation gets its own throwaway
  # copy, so the committed fixture is never mutated.
  cleanup_dir=""
  cleanup() {
    if [ -n "$cleanup_dir" ]; then
      rm -rf "$cleanup_dir"
    fi
  }
  trap cleanup EXIT

  if [ -n "${GONUTS_DATA_DIR:-}" ]; then
    data_dir="$GONUTS_DATA_DIR"
  elif [ -f "$PWD/rust/app-cases/fixtures/panel-data/state.json" ] &&
    [ "$(cd "$PWD" && pwd -P)" != "$(cd "$root" && pwd -P)" ]; then
    data_dir="$(win_path "$PWD/rust/app-cases/fixtures/panel-data")"
  else
    cleanup_dir="$(mktemp -d "$root/.local-panel-data-XXXXXX")"
    if [ -f "$root/rust/app-cases/fixtures/panel-data/state.json" ]; then
      cp -R "$root/rust/app-cases/fixtures/panel-data/." "$cleanup_dir/"
    fi
    data_dir="$(win_path "$cleanup_dir")"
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

  # The server runs as a child instead of exec: the EXIT trap above removes the
  # throwaway .local-panel-data-* directory, which exec would skip. supervise
  # forwards termination signals and passes a stable status back.
  main_status=0
  supervise "$server_bin" || main_status=$?
  exit "$main_status"
}

if [ "${BASH_SOURCE[0]}" = "$0" ]; then
  main "$@"
fi
