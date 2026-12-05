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

# Prints the integer value of the `port` member of the top-level `http` object
# in the saved JSON. This is deliberately a scoped scanner instead of a
# first-match regex: a `"port":` inside `run`, `normalizers`, a nested object,
# or a string must never become the recording port. It understands JSON
# strings/escapes and object nesting, requires exactly one top-level `http`
# object and exactly one `http.port`, and rejects anything but a plain
# non-negative integer. Diagnostics go to stdout so the caller can print them;
# the exit status is non-zero on every failure.
read_http_port() {
  local file="$1"
  awk -v file="$file" '
    function skip_ws(s, i, n,   c) {
      while (i <= n) {
        c = substr(s, i, 1)
        if (c == " " || c == "\t" || c == "\n" || c == "\r") i++
        else break
      }
      return i
    }

    # s[i] is a quote; sets STR to the string body and returns the index of
    # the closing quote (0 when the input ends inside the string).
    function parse_string(s, i, n,   c, esc, out) {
      out = ""; esc = 0
      for (i = i + 1; i <= n; i++) {
        c = substr(s, i, 1)
        if (esc) { out = out c; esc = 0 }
        else if (c == "\\") esc = 1
        else if (c == "\"") { STR = out; return i }
        else out = out c
      }
      return 0
    }

    # Index of the first value byte of the member `name` of the object being
    # scanned: 0 when absent, -1 when duplicated or malformed. Only string
    # tokens immediately followed by `:` at object depth 1 are keys, so values,
    # array elements, and nested-object members are not mistaken for members.
    function find_key(s, n, name,   i, c, depth, end, j, count, found) {
      i = 1; depth = 0; count = 0; found = 0
      while (i <= n) {
        c = substr(s, i, 1)
        if (c == "\"") {
          end = parse_string(s, i, n)
          if (end == 0) return -1
          if (depth == 1) {
            j = skip_ws(s, end + 1, n)
            if (j <= n && substr(s, j, 1) == ":") {
              if (STR == name) { count++; found = skip_ws(s, j + 1, n) }
            }
          }
          i = end + 1
          continue
        }
        if (c == "{") depth++
        else if (c == "}") depth--
        i++
      }
      if (count == 0) return 0
      if (count > 1) return -1
      return found
    }

    # Index of the `}` matching the `{` at `start`, skipping string contents.
    function object_end(s, start, n,   i, c, depth, in_string, esc) {
      depth = 0; in_string = 0; esc = 0
      for (i = start; i <= n; i++) {
        c = substr(s, i, 1)
        if (in_string) {
          if (esc) esc = 0
          else if (c == "\\") esc = 1
          else if (c == "\"") in_string = 0
          continue
        }
        if (c == "\"") in_string = 1
        else if (c == "{") depth++
        else if (c == "}") { depth--; if (depth == 0) return i }
      }
      return 0
    }

    { buf = buf $0 "\n" }

    END {
      n = length(buf)
      http = find_key(buf, n, "http")
      if (http == 0) {
        print "no top-level \"http\" object"
        exit 2
      }
      if (http == -1) {
        print "more than one top-level \"http\" object (or an unterminated string)"
        exit 3
      }
      if (substr(buf, http, 1) != "{") {
        print "\"http\" is not an object"
        exit 4
      }
      end = object_end(buf, http, n)
      if (end == 0) {
        print "the \"http\" object is not closed"
        exit 5
      }
      obj = substr(buf, http, end - http + 1)
      port = find_key(obj, length(obj), "port")
      if (port == 0) {
        print "no http.port"
        exit 6
      }
      if (port == -1) {
        print "more than one http.port (or an unterminated string)"
        exit 7
      }
      first = port
      while (port <= length(obj)) {
        c = substr(obj, port, 1)
        if (c < "0" || c > "9") break
        port++
      }
      if (port == first) {
        print "http.port is not a JSON integer"
        exit 8
      }
      if (port <= length(obj)) {
        c = substr(obj, port, 1)
        if (c != " " && c != "\t" && c != "\n" && c != "\r" && c != "," && c != "}") {
          print "http.port is not a JSON integer"
          exit 9
        }
      }
      print substr(obj, first, port - first)
    }
  ' "$file"
}

# Prints the validated recording port from the saved JSON, or a clear message
# on stderr and a non-zero status. This is the only place the port is read.
config_port() {
  local file="$1" port problem
  port="$(read_http_port "$file")" || {
    problem="${port:-unreadable JSON}"
    printf 'record-cases: cannot use the saved recording port in %s: %s\n' \
      "$file" "$problem" >&2
    return 1
  }
  case "$port" in
    '' | *[!0-9]*)
      printf 'record-cases: http.port in %s is not a decimal integer: %s\n' \
        "$file" "$port" >&2
      return 1
      ;;
  esac
  if [ "${#port}" -gt 1 ] && [ "${port#0}" != "$port" ]; then
    printf 'record-cases: http.port in %s has a leading zero: %s\n' "$file" "$port" >&2
    return 1
  fi
  if [ "$port" -lt 1 ] || [ "$port" -gt 65535 ]; then
    printf 'record-cases: http.port in %s is outside 1..65535: %s\n' "$file" "$port" >&2
    return 1
  fi
  printf '%s\n' "$port"
}

main() {
  cd "$root/.."

  combined="rust/app-cases/.combined-inputs.jsonl"
  trap 'rm -f "$combined"' EXIT
  cat rust/app-cases/inputs/*.jsonl >"$combined"

  # The recording port lives only in rust/app-cases/rust-anything.json: replay
  # starts the original on that saved port, so recording on anything else would
  # make Origin, Host, and pairing URLs differ from the recorded cases.
  config="rust/app-cases/rust-anything.json"
  port="$(config_port "$config")" || exit 1

  # Build the Go reference before rust-anything's startup deadline starts.
  bash rust/scripts/run-original.sh --build-only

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
}

if [ "${BASH_SOURCE[0]}" = "$0" ]; then
  main "$@"
fi
