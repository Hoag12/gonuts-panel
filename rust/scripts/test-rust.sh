#!/usr/bin/env bash
# Runs every Rust gate for the panel workspace. CI and the migration design
# require all three to pass; a failure here fails the wave.
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
if [ -f "$root/../.tools/env.sh" ]; then
  # shellcheck disable=SC1091
  . "$root/../.tools/env.sh"
fi
cd "$root/app"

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
