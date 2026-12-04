#!/usr/bin/env bash
# Shell-level checks for the recording harness, run by test-rust.sh and usable
# on its own as a dry check. It never starts the Go panel or opens a port:
# `record-cases.sh` is sourced for its config parser and `run-original.sh` for
# its supervisor, each in a subshell, and the supervised children are small
# bash commands.
set -u

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
run_original="$root/scripts/run-original.sh"
record_cases="$root/scripts/record-cases.sh"
tmp="$(mktemp -d "${TMPDIR:-/tmp}/gonuts-harness-test-XXXXXX")"
trap 'rm -rf "$tmp"' EXIT

checks=0
failures=0

pass() {
  checks=$((checks + 1))
  printf 'ok   %s\n' "$1"
}

fail() {
  checks=$((checks + 1))
  failures=$((failures + 1))
  printf 'FAIL %s\n' "$1" >&2
}

# With .tools/env.sh sourced, w64devkit's `uname` answers Windows_NT instead of
# MINGW*; cygpath is the fallback indicator for a native Windows environment.
is_windows() {
  case "$(uname -s)" in
    MINGW* | MSYS* | CYGWIN* | Windows_NT) return 0 ;;
  esac
  command -v cygpath >/dev/null 2>&1
}

# --- port extraction -------------------------------------------------------

# Sourced in a subshell: the scripts enable strict mode, which must not leak
# into this test runner, and every failure is an expected test outcome here.
saved_port() {
  ( . "$record_cases"; config_port "$1" )
}

expect_port() { # label expected file
  local out
  if out="$(saved_port "$3" 2>"$tmp/err")"; then
    if [ "$out" = "$2" ]; then
      pass "$1"
    else
      fail "$1 (got '$out', want '$2')"
    fi
  else
    fail "$1 (unexpected failure: $(cat "$tmp/err"))"
  fi
}

expect_port_error() { # label file message-needle
  local out
  if out="$(saved_port "$2" 2>"$tmp/err")"; then
    fail "$1 (unexpectedly accepted '$out')"
  elif grep -qF -- "$3" "$tmp/err"; then
    pass "$1"
  else
    fail "$1 (message lacks '$3': $(cat "$tmp/err"))"
  fi
}

expect_port "saved config port" 18888 "$root/app-cases/rust-anything.json"

cat >"$tmp/nested-before.json" <<'EOF'
{
  "proxy": {"port": 9999},
  "http": {"port": 18888}
}
EOF
# The old sed took the first `"port":` anywhere; this one must not.
expect_port "port before http is ignored" 18888 "$tmp/nested-before.json"

cat >"$tmp/scoped.json" <<'EOF'
{
  "http": {
    "note": "} \"port\": 7777",
    "nested": {"port": 6666},
    "fresh": ["a", "b"],
    "port": 18888,
    "ready": "GET /healthz"
  },
  "run": ["bash", "rust/scripts/run-original.sh"]
}
EOF
expect_port "nested, string, and array ports are ignored" 18888 "$tmp/scoped.json"

cat >"$tmp/nested-http.json" <<'EOF'
{"proxy": {"http": {"port": 18888}}}
EOF
expect_port_error "nested http is not the saved server" "$tmp/nested-http.json" \
  'no top-level "http" object'

cat >"$tmp/no-port.json" <<'EOF'
{"http": {"fresh": []}}
EOF
expect_port_error "missing http.port fails" "$tmp/no-port.json" 'no http.port'

cat >"$tmp/dup-top.json" <<'EOF'
{"http": {"port": 18888}, "http": {"port": 18889}}
EOF
expect_port_error "duplicate top-level http fails" "$tmp/dup-top.json" 'more than one top-level'

cat >"$tmp/dup-port.json" <<'EOF'
{"http": {"port": 18888, "port": 18889}}
EOF
expect_port_error "duplicate http.port fails" "$tmp/dup-port.json" 'more than one http.port'

cat >"$tmp/http-array.json" <<'EOF'
{"http": [{"port": 18888}]}
EOF
expect_port_error "non-object http fails" "$tmp/http-array.json" '"http" is not an object'

cat >"$tmp/string-port.json" <<'EOF'
{"http": {"port": "18888"}}
EOF
expect_port_error "quoted port fails" "$tmp/string-port.json" 'not a JSON integer'

cat >"$tmp/float-port.json" <<'EOF'
{"http": {"port": 18888.5}}
EOF
expect_port_error "fractional port fails" "$tmp/float-port.json" 'not a JSON integer'

cat >"$tmp/negative-port.json" <<'EOF'
{"http": {"port": -18888}}
EOF
expect_port_error "negative port fails" "$tmp/negative-port.json" 'not a JSON integer'

cat >"$tmp/zero-port.json" <<'EOF'
{"http": {"port": 0}}
EOF
expect_port_error "zero port fails" "$tmp/zero-port.json" 'outside 1..65535'

cat >"$tmp/large-port.json" <<'EOF'
{"http": {"port": 70000}}
EOF
expect_port_error "port above 65535 fails" "$tmp/large-port.json" 'outside 1..65535'

cat >"$tmp/padded-port.json" <<'EOF'
{"http": {"port": 018888}}
EOF
expect_port_error "leading-zero port fails" "$tmp/padded-port.json" 'leading zero'

# --- supervised exit status ------------------------------------------------

run_supervised() {
  ( . "$run_original"; supervise "$@" ) >/dev/null 2>&1
}

expect_status() { # label expected actual
  if [ "$3" -eq "$2" ]; then
    pass "$1"
  else
    fail "$1 (got $3, want $2)"
  fi
}

expect_simple_status() { # label expected command...
  local label="$1" expected="$2" rc=0
  shift 2
  run_supervised "$@" || rc=$?
  expect_status "$label" "$expected" "$rc"
}

expect_simple_status "clean child exits 0" 0 bash -c 'exit 0'
expect_simple_status "crashing child status is passed through" 7 bash -c 'exit 7'
expect_simple_status "delayed crash status is passed through" 9 bash -c 'sleep 0.2; exit 9'

cat >"$tmp/graceful0.sh" <<'EOF'
trap 'exit 0' TERM
: >"$1"
while :; do sleep 0.05; done
EOF
cat >"$tmp/graceful42.sh" <<'EOF'
trap 'exit 42' TERM
: >"$1"
while :; do sleep 0.05; done
EOF
cat >"$tmp/plain.sh" <<'EOF'
: >"$1"
exec sleep 30
EOF

wait_for_marker() { # file, max tenths
  local i=0
  while [ ! -f "$1" ]; do
    i=$((i + 1))
    [ "$i" -gt "$2" ] && return 1
    sleep 0.1
  done
  return 0
}

expect_signal_status() { # label expected signal child-script
  local label="$1" expected="$2" sig="$3" script="$4" marker="$tmp/marker-$RANDOM"
  local wrapper watchdog rc=0 started=0
  rm -f "$marker"
  ( . "$run_original"; supervise bash "$script" "$marker" ) >/dev/null 2>&1 &
  wrapper=$!
  ( sleep 10; kill -KILL "$wrapper" 2>/dev/null ) &
  watchdog=$!
  if wait_for_marker "$marker" 50; then
    started=1
    kill -"$sig" "$wrapper" 2>/dev/null || true
    if wait "$wrapper"; then rc=0; else rc=$?; fi
  else
    fail "$label (child did not start)"
    kill -KILL "$wrapper" 2>/dev/null || true
    wait "$wrapper" 2>/dev/null || true
  fi
  kill "$watchdog" 2>/dev/null || true
  wait "$watchdog" 2>/dev/null || true
  [ "$started" -eq 1 ] && expect_status "$label" "$expected" "$rc"
}

# The regression this guards: an interrupted `wait` returns 143, and the old
# loop kept that value even after the server exited 0. The graceful child
# mimics the Go server's TERM handler. INT is not exercised here: a
# non-interactive shell starts background jobs with SIGINT ignored, so the
# wrapper itself cannot receive it; it uses the same handler as TERM and HUP.
expect_signal_status "TERM stops a graceful child with status 0" 0 TERM "$tmp/graceful0.sh"
expect_signal_status "HUP stops a graceful child with status 0" 0 HUP "$tmp/graceful0.sh"
# A child that dies from the forwarded signal is an intentional stop, not a
# crash, but a child that fails while stopping still reports its own status.
expect_signal_status "TERM death from the forwarded signal is an intentional stop" 0 TERM "$tmp/plain.sh"
expect_signal_status "failure while stopping is not masked" 42 TERM "$tmp/graceful42.sh"

# The wrapper's main uses the same `status` name around `supervise`. Guard the
# composition: an interrupted wait must not leak 143 into the variable main
# exits with after the supervisor decided the stop was clean.
marker="$tmp/marker-leak-$RANDOM"
out="$tmp/leak.out"
rm -f "$marker" "$out"
(
  . "$run_original"
  status=0
  supervise bash "$tmp/graceful0.sh" "$marker" || status=$?
  printf '%s\n' "$status" >"$out"
) >/dev/null 2>&1 &
wrapper=$!
( sleep 10; kill -KILL "$wrapper" 2>/dev/null ) &
watchdog=$!
if wait_for_marker "$marker" 50; then
  kill -TERM "$wrapper" 2>/dev/null || true
  wait "$wrapper" 2>/dev/null || true
  expect_status "supervisor does not leak an interrupted wait status" 0 "$(cat "$out" 2>/dev/null || printf 99)"
else
  fail "supervisor does not leak an interrupted wait status (child did not start)"
  kill -KILL "$wrapper" 2>/dev/null || true
  wait "$wrapper" 2>/dev/null || true
fi
kill "$watchdog" 2>/dev/null || true
wait "$watchdog" 2>/dev/null || true

# Windows cannot deliver an MSYS signal to a native binary, so the supervisor
# falls back to taskkill //F. That forced stop must still report 0. The
# w64devkit BusyBox `sleep.exe` is a real native process; Git Bash's `sleep` is
# an MSYS process and would be signalled normally.
native_sleep="$root/../.tools/w64devkit/w64devkit/bin/sleep.exe"
if is_windows && [ -x "$native_sleep" ]; then
  ( . "$run_original"; supervise "$native_sleep" 30 ) >/dev/null 2>&1 &
  wrapper=$!
  ( sleep 10; kill -KILL "$wrapper" 2>/dev/null ) &
  watchdog=$!
  sleep 1
  kill -TERM "$wrapper" 2>/dev/null || true
  if wait "$wrapper"; then rc=0; else rc=$?; fi
  kill "$watchdog" 2>/dev/null || true
  wait "$watchdog" 2>/dev/null || true
  expect_status "native taskkill fallback is an intentional stop" 0 "$rc"
fi

printf 'test-harness: %d checks, %d failed\n' "$checks" "$failures"
[ "$failures" -eq 0 ]
