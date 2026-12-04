#!/usr/bin/env bash
# Re-records the original Go panel's HTTP behavior.
#
# rust-anything accepts one --inputs file, while the cases are kept grouped by
# area under rust/app-cases/inputs/; this script concatenates them in name
# order (the order the recorder sends requests in) and runs the original with
# the committed deterministic fixture. The recording itself lands in
# rust/app-cases/http/ and is what `rust-anything app replay .` checks.
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$root/.."

combined="rust/app-cases/.combined-inputs.jsonl"
trap 'rm -f "$combined"' EXIT
cat rust/app-cases/inputs/*.jsonl >"$combined"

rust-anything app record . \
  --http \
  --port 18888 \
  --fresh rust/app-cases/fixtures/panel-data \
  --ready "GET /healthz" \
  --no-traps \
  --inputs "$combined" \
  -- bash rust/scripts/run-original.sh
