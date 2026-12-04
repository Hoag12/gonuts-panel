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
