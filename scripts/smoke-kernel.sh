#!/usr/bin/env bash
# Start a real kernel (`nofyd`) and drive the `nofy.kernel/v2` 3-step single-track
# flow through the CLI (`project.create -> project.patch -> release.deploy(activate)`
# + `session.send` + `run.wait`), then kill `nofyd` hard (`kill -9`) and restart it
# on the same state directory to verify crash persistence of project, active release,
# and durable session history.
# Needs `cargo build -p nofy-sandbox -p nofy-server -p nofy-cli` first.
set -euo pipefail

root="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
exe=""
case "$(uname -s)" in MINGW* | MSYS* | CYGWIN*) exe=".exe" ;; esac
host="$root/target/debug/nofyd$exe"
cli="$root/target/debug/nofy$exe"
for binary in "$host" "$cli"; do
  [ -f "$binary" ] || { echo "missing $binary; build nofy-server and nofy-cli first" >&2; exit 2; }
done

work="$(mktemp -d)"
pid=""
stub_pid=""
cleanup() {
  [ -z "$pid" ] || kill_hard
  [ -z "$stub_pid" ] || kill "$stub_pid" 2>/dev/null || true
  rm -rf "$work" 2>/dev/null || true
}
trap cleanup EXIT

token="smoke-$$-0123456789abcdef0123456789abcdef"
printf '%s\n' '[{"token_env":"NOFY_SMOKE_TOKEN","scopes":["read","edit","publish","resources","execute"]}]' >"$work/access.json"
: >"$work/none.toml"
url=""
starts=0

# Minimal deterministic loopback OpenAI chat-completions stub for `session.send`.
cat >"$work/model_stub.py" <<'PY'
import http.server, json, sys

port_file = sys.argv[1]

class Handler(http.server.BaseHTTPRequestHandler):
    def log_message(self, fmt, *args):
        pass
    def do_POST(self):
        length = int(self.headers.get("Content-Length", "0"))
        if length:
            self.rfile.read(length)
        chunk = json.dumps({
            "id": "smoke-cmpl-1",
            "object": "chat.completion.chunk",
            "model": "smoke-model",
            "choices": [{
                "index": 0,
                "delta": {"role": "assistant", "content": "smoke-ok"},
                "finish_reason": "stop",
            }],
            "usage": {"prompt_tokens": 2, "completion_tokens": 2, "total_tokens": 4},
        })
        body = f"data: {chunk}\n\ndata: [DONE]\n\n".encode("utf-8")
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

srv = http.server.HTTPServer(("127.0.0.1", 0), Handler)
with open(port_file, "w", encoding="utf-8") as fh:
    fh.write(str(srv.server_port))
srv.serve_forever()
PY

python3 "$work/model_stub.py" "$work/model.port" &
stub_pid=$!
model_port=""
for _ in $(seq 1 50); do
  if [ -s "$work/model.port" ]; then
    model_port="$(cat "$work/model.port")"
    break
  fi
  sleep 0.1
done
if [ -z "$model_port" ]; then
  echo "failed to start local model stub" >&2
  exit 1
fi
model_base_url="http://127.0.0.1:${model_port}/v1/"

start_kernel() {
  starts=$((starts + 1))
  local log="$work/host-$starts.log"
  NOFY_SMOKE_TOKEN="$token" "$host" --listen 127.0.0.1:0 --state-dir "$work/state" \
    --access-file "$work/access.json" --preset-dir "$root/presets" 2>"$log" &
  pid=$!
  url=""
  for _ in $(seq 1 150); do
    url="$(grep -o 'http://[0-9.:]*' "$log" 2>/dev/null | head -1 || true)"
    [ -n "$url" ] && break
    kill -0 "$pid" 2>/dev/null || break
    sleep 0.2
  done
  if [ -z "$url" ]; then
    echo "the kernel did not start on $(uname -s) (start $starts). Its log:" >&2
    cat "$log" >&2
    exit 1
  fi
  echo "kernel listening at $url on $(uname -s) (start $starts)"
}

kill_hard() {
  kill -9 "$pid" 2>/dev/null || true
  for _ in $(seq 1 50); do
    kill -0 "$pid" 2>/dev/null || { pid=""; return; }
    sleep 0.1
  done
  if command -v taskkill >/dev/null 2>&1; then
    local winpid
    winpid="$(ps -p "$pid" 2>/dev/null | awk 'NR==2 {print $4}')"
    [ -z "$winpid" ] || taskkill //F //PID "$winpid" >/dev/null 2>&1 || true
    sleep 1
  fi
  pid=""
}

export NOFY_ACCESS_TOKEN="$token"
failures=0
last_out=""

run_cli() {
  local toolset="$1"
  shift
  "$cli" --toolset "$toolset" --endpoint "$url" --config "$work/none.toml" "$@" 2>&1 || true
}

step() {
  local label="$1" toolset="$2"
  shift 2
  last_out="$(run_cli "$toolset" "$@")"
  if printf '%s' "$last_out" | grep -q '"status":"ok"'; then
    echo "ok    $label"
  else
    echo "FAIL  $label" >&2
    printf '%s\n' "$last_out" | head -c 800 >&2
    echo >&2
    failures=$((failures + 1))
  fi
}

step_has() {
  local label="$1" toolset="$2" needle="$3"
  shift 3
  last_out="$(run_cli "$toolset" "$@")"
  if printf '%s' "$last_out" | grep -q '"status":"ok"' && printf '%s' "$last_out" | grep -q "$needle"; then
    echo "ok    $label"
  else
    echo "FAIL  $label (expected $needle)" >&2
    printf '%s\n' "$last_out" | head -c 800 >&2
    echo >&2
    failures=$((failures + 1))
  fi
}

cat >"$work/patch-ops.json" <<JSON
[
  {
    "op": "configure",
    "settings": {
      "system_name": "smoke",
      "model": "smoke-model",
      "connection": {
        "base_url": "${model_base_url}",
        "models": ["smoke-model"],
        "allow_insecure_http": true
      },
      "workspace_enabled": false,
      "command_enabled": false
    }
  }
]
JSON

start_kernel

step_has "describe v2 kernel" "run" "nofy.kernel/v2" describe
step "read v2 operation schema" "build" schema --operation release.deploy

# 3-step single-track build & deploy flow (using real Omni preset):
# 1. project.create
step_has "1/3 project.create (omni preset)" "build" "smoke" project create smoke --preset omni
# 2. project.patch
step_has "2/3 project.patch (configure)" "build" "complete" project patch smoke --ops "@$work/patch-ops.json"
# 3. release.deploy (mode=activate from project_id)
step_has "3/3 release.deploy(activate)" "build" "generation" release deploy --mode activate --source '{"project_id":"smoke"}'

# Execute a real durable session turn via session.send + run.wait
step "session.send" "run" session send --system smoke --program main --text "ping"
run_id="$(printf '%s' "$last_out" | python3 -c 'import json,sys; d=json.load(sys.stdin); data=d.get("data",{}); print(data.get("run_id") or data.get("run",{}).get("run_id") or "")' 2>/dev/null || true)"
session_id="$(printf '%s' "$last_out" | python3 -c 'import json,sys; d=json.load(sys.stdin); data=d.get("data",{}); print(data.get("session_id") or data.get("session",{}).get("session_id") or "")' 2>/dev/null || true)"
if [ -n "$run_id" ]; then
  step_has "run.wait settled" "run" "smoke-ok" run wait "$run_id" --mode settled --timeout-ms 15000
else
  echo "FAIL  session.send did not return run_id" >&2
  failures=$((failures + 1))
fi

# Hard crash and restart on the same state directory.
kill_hard
start_kernel

step_has "project survives hard kill" "build" "smoke" project list
step_has "active release survives hard kill" "build" "smoke" release list
if [ -n "$session_id" ]; then
  step_has "session survives hard kill" "run" "$session_id" session inspect "$session_id"
else
  step "session list survives hard kill" "run" session list
fi

if [ "$failures" -ne 0 ]; then
  echo "$failures step(s) failed. Kernel log:" >&2
  head -c 2000 "$work/host-$starts.log" >&2
  exit 1
fi
echo "control plane v2 smoke test passed"
