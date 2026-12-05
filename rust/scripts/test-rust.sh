#!/usr/bin/env bash
# Runs every Rust gate for the panel workspace. CI and the migration design
# require them all to pass; a failure here fails the wave.
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
if [ -f "$root/../.tools/env.sh" ]; then
  # shellcheck disable=SC1091
  . "$root/../.tools/env.sh"
fi

# The compiler is pinned in rust-toolchain.toml. A resolver that lands on a
# different release means these gates passed on a compiler the migration was
# never recorded with, so fail instead of reporting a false green.
pinned="$(sed -n 's/^[[:space:]]*channel[[:space:]]*=[[:space:]]*"\([^"]*\)".*/\1/p' "$root/rust-toolchain.toml" | head -n 1)"
case "$pinned" in
  [0-9]*) ;;
  *)
    printf 'test-rust: rust/rust-toolchain.toml must pin an exact compiler release, found %s\n' \
      "${pinned:-nothing}" >&2
    exit 1
    ;;
esac
pinned_version="${pinned%%-*}"

cd "$root/app"
if ! command -v cargo >/dev/null 2>&1 || ! command -v rustc >/dev/null 2>&1; then
  printf 'test-rust: cargo/rustc are not on PATH; run `source .tools/env.sh` first\n' >&2
  exit 1
fi
resolved="$(rustc -vV)"
resolved_version="$(printf '%s\n' "$resolved" | sed -n 's/^release: //p')"
if [ "$resolved_version" != "$pinned_version" ]; then
  host="$(printf '%s\n' "$resolved" | sed -n 's/^host: //p')"
  printf 'test-rust: cargo resolved rustc %s (%s), but rust/rust-toolchain.toml pins %s\n' \
    "${resolved_version:-unknown}" "${host:-unknown host}" "$pinned_version" >&2
  printf 'test-rust: install and activate the pinned toolchain with:\n' >&2
  printf '  rustup toolchain install %s-%s --component rustfmt --component clippy\n' \
    "$pinned_version" "${host:-<host>}" >&2
  printf '  rustup override set %s-%s\n' "$pinned_version" "${host:-<host>}" >&2
  exit 1
fi

# The harness scripts carry shell-level checks of their own: the saved-port
# parser and the supervisor's exit-status policy run without starting the
# server or opening a port, so the lifecycle rules are gated with the Rust code.
bash "$root/scripts/test-harness.sh"

cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test

# rust-anything's merge_line drops punctuation next to the last value that
# differs between its two recording runs. The `epoch-ms` normalizer keeps the
# two now-dependent JSON bodies well-formed; a recording that loses that
# normalizer (or its date range) must fail here instead of silently accepting
# a body with a swallowed closing brace.
check_recorded_body() {
  file="$root/app-cases/http/$1.body"
  if [ ! -f "$file" ]; then
    printf 'recorded body missing: %s\n' "$file" >&2
    exit 1
  fi
  actual="$(cat "$file")"
  if [ "$actual" != "$2" ]; then
    printf 'recorded body %s lost its normalized JSON shape:\n  expected: %s\n  actual:   %s\n' \
      "$1" "$2" "$actual" >&2
    exit 1
  fi
}

check_recorded_body 062-pair-code-create \
  '{"code":"[..]","expiresAt":[..]}'
check_recorded_body 091-community-history \
  '{"asOf":[..],"capped":false,"generatedAt":[..],"kind":"completed_sales","next":null,"regionScope":"net-donut","rows":[],"schema":1,"windowStart":[..]}'

# rust-anything waits only 60 seconds for the server. Build the Go reference
# before replay so a fresh panel revision cannot spend that window compiling.
bash "$root/scripts/run-original.sh" --build-only

# The recorded behavior is a gate of its own: a wave cannot pass unless the
# original still answers all saved cases. Replay starts the original through
# rust/scripts/run-original.sh and must report 69/69 with exit status 0.
if ! command -v rust-anything >/dev/null 2>&1; then
  printf 'test-rust: the recorded replay gate needs rust-anything (5.x) on PATH, but it is not installed\n' >&2
  printf 'test-rust: run `source .tools/env.sh` or install rust-anything before running this script\n' >&2
  exit 1
fi
(
  cd "$root/.."
  rust-anything app replay .
)
