"""Offline, real Host/native execution control; no paid model calls."""
from __future__ import annotations

import argparse
import json
import threading
import time
import uuid
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

from .client import NofyHttpClient
from .daemon import NofyDaemonManager
from .main_agent import deploy_main_agent_project
from .security import SecretScrubber


def scope_ops():
    # Keep the existing required effect-approval selection. Replace only
    # its approval delegate in the explicitly isolated test deployment.
    return [
        {"op": "upsert_module", "module_id": "workspace-boundary-approval",
         "factory": "policy.tool_rules", "dependencies": {"approval": "approval"},
         "config": {"default": "ask", "rules": [
             {"id": "native-confined-command", "action": "ask",
              "tools": ["run_command"], "confined_workspace": True}]}},
        {"op": "upsert_module", "module_id": "effect-approval",
         "factory": "policy.on_tools", "dependencies": {"policy": "workspace-boundary-approval"},
         "config": {"tools": ["write_file", "edit_file", "make_directory", "run_command"]}},
    ]


def fixture_root_scope(approval, workspace):
    """Only the independently identified, isolated fixture can get a root grant."""
    offer = approval.get("scope_offer") or {}
    match = offer.get("match") or {}
    identity = match.get("boundary_identity")
    if (approval.get("call", {}).get("name") == "run_command"
            and match.get("match") == "confined_workspace"
            and match.get("workspace") == str(workspace)
            and isinstance(identity, str) and len(identity) == 64
            and all(c in "0123456789abcdef" for c in identity)
            and "root" in offer.get("scopes", [])):
        return "root"
    return "once"


def command(filename):
    code = "from pathlib import Path; Path(" + repr(filename) + ").write_text('verified')"
    return ("run_command", {"argv": ["python3", "-c", code], "cwd": ".", "timeout_ms": 10000})


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    for key in ("root", "nofyd-bin", "nofy-bin", "output"):
        parser.add_argument("--" + key, type=Path, required=True)
    args = parser.parse_args(argv)
    state = {"sequence": [], "index": 0, "requests": 0, "error": None}
    lock = threading.Lock()

    class Provider(BaseHTTPRequestHandler):
        def log_message(self, *_):
            pass

        def do_POST(self):
            raw = self.rfile.read(int(self.headers["Content-Length"]))
            body = json.loads(raw)
            with lock:
                index = state["index"]
                state["requests"] += 1
                state["index"] += 1
                try:
                    if index:
                        last = next(m["content"] for m in reversed(body["messages"]) if m["role"] == "tool")
                        if isinstance(last, str):
                            last = json.loads(last)
                        if isinstance(last, dict) and last.get("ok") is False:
                            raise ValueError("tool returned error")
                    sequence = state["sequence"]
                    if index < len(sequence):
                        tool, arguments = sequence[index]
                        delta = {"role": "assistant", "tool_calls": [
                            {"index": 0, "id": "call_" + str(index), "type": "function",
                             "function": {"name": tool, "arguments": json.dumps(arguments)}}]}
                        stop = "tool_calls"
                    elif index == len(sequence):
                        delta = {"role": "assistant", "content": "DONE"}
                        stop = "stop"
                    else:
                        raise ValueError("unexpected model request")
                except Exception as exc:
                    state["error"] = type(exc).__name__ + ": " + str(exc)
                    delta = {"role": "assistant", "content": "FAILED"}
                    stop = "stop"
            wire = {"id": str(uuid.uuid4()), "choices": [{"index": 0, "delta": delta, "finish_reason": stop}]}
            usage = {"choices": [], "usage": {"prompt_tokens": max(1, len(raw)//4), "completion_tokens": 10}}
            data = ("data: " + json.dumps(wire) + "\n\ndata: " + json.dumps(usage) + "\n\ndata: [DONE]\n\n").encode()
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)

    provider = ThreadingHTTPServer(("127.0.0.1", 0), Provider)
    threading.Thread(target=provider.serve_forever, daemon=True).start()
    scrub = SecretScrubber()
    manager = NofyDaemonManager(repo_root=args.root, nofyd_bin=args.nofyd_bin, nofy_bin=args.nofy_bin,
                                scrubber=scrub, concurrency=1, keep_state=True)
    rows = []
    cleanup = {}
    try:
        client = NofyHttpClient(manager.start(), manager.token, scrubber=scrub)

        def deploy(name, scoped):
            return deploy_main_agent_project(
                client, project_id=name, system_name=name, model="offline-workspace-probe",
                workspace_dir=manager.omni_ws_dir, base_url=f"http://127.0.0.1:{provider.server_port}/v1",
                extra_patch_ops=scope_ops() if scoped else None,
                settings_overrides={"max_concurrency": 1})

        def run(dep, label, scoped, restart=False, session=None, count=3):
            nonlocal client
            files = [f"{label}-{i}.txt" for i in range(count)]
            sequence = [command(x) for x in files]
            if restart:
                sequence.insert(1, ("write_file", {"path": f"{label}-barrier.txt", "content": "barrier"}))
            with lock:
                state.update(sequence=sequence, index=0, error=None)
            payload = {"session_id": session, "text": "Run the isolated native approval verification."} if session else {
                "system": dep["system"], "release": dep["release"], "program": "main",
                "text": "Run the isolated native approval verification."}
            sent = client.expect_ok(client.session_send(payload), label)
            run_id = str(sent["run_id"])
            approvals = []
            did_restart = False
            deadline = time.monotonic() + 180
            while time.monotonic() < deadline:
                result, timeout = client.wait_run_settled(run_id, timeout_sec=min(30, max(1, deadline-time.monotonic())))
                if timeout:
                    continue
                if result["status"] != "paused":
                    break
                recovery = client.expect_ok(client.run_inspect(run_id, view="recovery"), "approval recovery")
                assert not recovery.get("human_gates")
                pending = recovery["approvals"]
                if not pending:
                    # The durable decision can settle ahead of the paused
                    # projection while the continuation worker is starting.
                    time.sleep(0.05)
                    continue
                assert len(pending) == 1, pending
                request = pending[0]
                aid = request["approval_id"]
                name = request["call"]["name"]
                if any(x["approval_id"] == aid for x in approvals):
                    time.sleep(0.05)
                    continue
                if restart and not did_restart and name == "write_file":
                    client = NofyHttpClient(manager.restart(hard_kill=True), manager.token, scrubber=scrub)
                    recovered = client.expect_ok(client.run_inspect(run_id, view="recovery"), "restart recovery")
                    assert recovered["approvals"][0]["approval_id"] == aid
                    request = recovered["approvals"][0]
                    did_restart = True
                scope = "once"
                offer = request["scope_offer"]
                if scoped and name == "run_command":
                    assert offer["match"]["match"] == "confined_workspace", offer
                    assert "root" in offer["scopes"], offer
                    assert offer["match"]["workspace"] == str(manager.omni_ws_dir), offer
                    scope = "root"
                client.expect_ok(client.run_control(run_id, {"action": "approve", "approval_id": aid,
                     "allow": True, "scope": scope, "continue_run": True, "idempotency_key": f"smoke-{aid}"}), "allow")
                approvals.append({"approval_id": aid, "tool": name, "scope": scope, "boundary": offer.get("match", {}).get("boundary_identity")})
                # Wait until this approval leaves recovery; a new pending
                # approval or a terminal run is a different observation.
                for _ in range(200):
                    check = client.run_inspect(run_id, view="recovery")
                    if check.status == 200 and all(a["approval_id"] != aid for a in check.body.get("approvals", [])):
                        break
                    time.sleep(0.05)
            else:
                raise TimeoutError("scope proof smoke exceeded observer interval")
            assert result["status"] == "completed", result
            assert (result.get("outcome") or {}).get("output") == "DONE", result
            assert state["error"] is None, state["error"]
            assert state["index"] == len(sequence)+1, state
            for path in files:
                assert (manager.omni_ws_dir/path).read_text() == "verified", path
            if restart:
                assert did_restart and (manager.omni_ws_dir/f"{label}-barrier.txt").read_text() == "barrier"
            expected = (1 if scoped else count) + int(restart)
            assert len(approvals) == expected, approvals
            row = {"label": label, "passed": True, "commands": count, "approvals": approvals,
                   "restarted": did_restart, "model_requests": len(sequence)+1}
            rows.append(row)
            print(json.dumps(row), flush=True)
            return sent["session_id"]

        baseline = deploy("c8-baseline", False)
        run(baseline, "baseline", False, restart=True)
        candidate = deploy("c8-candidate", True)
        session = run(candidate, "candidate", True, restart=True)
        run(candidate, "new-root", True, session=session, count=1)
    finally:
        cleanup = manager.cleanup()
        provider.shutdown()
        provider.server_close()
        args.output.write_text(json.dumps({"passed": len(rows) == 3, "rows": rows,
            "loopback_requests": state["requests"], "paid_requests": 0, "cleanup": cleanup}, indent=2))


if __name__ == "__main__":
    main()
