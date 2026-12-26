#!/usr/bin/env bash
# Start a real kernel (`nofyd`) and drive the `nofy.kernel` 3-step single-track
# flow through the CLI (`project.create -> project.patch -> release.deploy(activate)`
# + `session.send` + `run.wait`), then kill `nofyd` hard (`kill -9`) and restart it
# on the same state directory to verify crash persistence of project, active release,
# and durable session history.
# Needs `cargo build -p nofy-sandbox -p nofy-server -p nofy-cli` first.
set -euo pipefail

root="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
exe=""
case "$(uname -s)" in MINGW* | MSYS* | CYGWIN*) exe=".exe" ;; esac
target_dir="${CARGO_TARGET_DIR:-$root/target}"
host="$target_dir/debug/nofyd$exe"
cli="$target_dir/debug/nofy$exe"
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
  if kill -0 "$pid" 2>/dev/null; then
    echo "kernel still running after forced termination" >&2
    return 1
  fi
  pid=""
}

export NOFY_ACCESS_TOKEN="$token"
last_out=""

source "$root/scripts/release-assertions.sh"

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

step "describe kernel" run describe
expect_field protocol nofy.kernel
step "read operation schema" build schema --operation release.deploy
expect_field operation release.deploy
step "project.create" build project create smoke --preset main-agent
expect_field project_id smoke
step "project.patch" build project patch smoke --ops "@$work/patch-ops.json"
expect_field inspection.status complete
revision="$(field revision)"
source_digest="$(field source_digest)"
[[ "$source_digest" =~ ^[a-f0-9]{64}$ ]]
step "release.deploy" build release deploy --mode activate --source '{"project_id":"smoke"}'
expect_field system smoke
release="$(field release)"
[[ "$release" =~ ^[a-f0-9]{64}$ ]]
expect_field active.release "$release"
generation="$(field active.generation)"
[[ "$generation" =~ ^[1-9][0-9]*$ ]]
step "session.send" run session send --system smoke --program main --text ping
session_id="$(field session_id)"
run_id="$(field run_id)"
step "run.wait" run run wait "$run_id" --mode settled --timeout-ms 15000
expect_field run_id "$run_id"
expect_field settled true
expect_field status.execution.status completed
expect_field status.execution.output.preview smoke-ok
expect_field status.execution.output.truncated false

kill -0 "$pid"
kill_hard
start_kernel
step "project survives SIGKILL" build project inspect smoke
expect_field project_id smoke
expect_field revision "$revision"
expect_field source_digest "$source_digest"
step "active release survives SIGKILL" build release list --view active --system smoke
expect_field active.release "$release"
expect_field active.generation "$generation"
step "session survives SIGKILL" run session inspect "$session_id"
expect_field session_id "$session_id"
expect_field root_run_id "$run_id"
expect_field release "$release"
expect_field system smoke
step "run outcome survives SIGKILL" run run inspect "$run_id" --view result
expect_field status completed
expect_field outcome.output smoke-ok
echo "control plane smoke test passed"
