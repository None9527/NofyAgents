#!/usr/bin/env bash

# Cargo exits successfully for an empty filter. Require a passing result for
# every named release check, including when tests are renamed or ignored.
run_http_tests() {
  local filter="$1" result expected
  shift
  local -a options=()
  if [[ "$filter" != *::* ]]; then options=(--exact); fi
  result="$(cargo test --locked -p nofy-agent-host --features rhai-extensions --test http "$filter" -- "${options[@]}")" || {
    printf '%s\n' "$result" >&2
    return 1
  }
  printf '%s\n' "$result"
  for expected in "$@"; do
    if ! grep -Fx "test $expected ... ok" <<<"$result" >/dev/null; then
      echo "release check did not run and pass: $expected" >&2
      return 1
    fi
  done
}

step() {
  local label="$1" toolset="$2"
  shift 2
  if ! last_out="$("$cli" --toolset "$toolset" --endpoint "$url" --config "$work/none.toml" "$@")"; then
    echo "FAIL  $label (CLI exit)" >&2
    return 1
  fi
  python3 -c 'import json,sys
d=json.load(sys.stdin)
if d.get("protocol") != "nofy.kernel" or d.get("status") != "ok" or not isinstance(d.get("data"), dict):
    sys.exit("invalid CLI envelope")' <<<"$last_out" || return 1
  echo "ok    $label"
}

field() {
  python3 -c 'import json,sys
v=json.load(sys.stdin)["data"]
for key in sys.argv[1].split("."):
    v=v[key]
if v is None or isinstance(v, (dict,list)) or v == "":
    sys.exit("missing scalar: " + sys.argv[1])
print(json.dumps(v) if isinstance(v,bool) else v)' "$1" <<<"$last_out"
}

expect_field() {
  local value
  value="$(field "$1")" || return 1
  if [[ "$value" != "$2" ]]; then
    echo "FAIL  $1 expected $2, got $value" >&2
    return 1
  fi
}
