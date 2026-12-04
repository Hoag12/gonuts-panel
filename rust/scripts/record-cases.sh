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

# The recording port lives only in rust/app-cases/rust-anything.json: replay
# starts the original on that saved port, so recording on anything else would
# make Origin, Host, and pairing URLs differ from the recorded cases.
config="rust/app-cases/rust-anything.json"
port="$(sed -n 's/^[[:space:]]*"port":[[:space:]]*\([0-9][0-9]*\).*$/\1/p' "$config" | head -n 1)"
if [ -z "$port" ]; then
  echo "record-cases: no http.port in $config; recording and replay must share one saved port" >&2
  exit 1
fi

# `062-pair-code-create` and `091-community-history` contain now-derived unix
# milliseconds. The built-in `timestamps` normalizer only matches date strings,
# so normalize the integer values themselves. The pattern covers the 2025-01-09
# through 2033 epoch range: the 2025-01-01/02 and 2100 fixture constants stay
# literal, and the wildcard keeps the closing JSON punctuation that merge_line
# otherwise drops next to a value that differs between the two runs.
rust-anything app record . \
  --http \
  --port "$port" \
  --fresh rust/app-cases/fixtures/panel-data \
  --ready "GET /healthz" \
  --no-traps \
  --normalize 'epoch-ms=\b1(?:73[0-46-9]|7[4-9][0-9]|8[0-9]{2}|9[0-9]{2})[0-9]{9}\b' \
  --inputs "$combined" \
  -- bash rust/scripts/run-original.sh
