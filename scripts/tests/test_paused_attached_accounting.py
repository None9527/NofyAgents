"""Replay recorded Qwen evidence at a real nofyd's pause/cancel boundary."""
from collections import Counter
import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import sys
import threading
import time
import unittest
from uuid import uuid4

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "scripts"))
from live_eval.client import NofyHttpClient
from live_eval.daemon import NofyDaemonManager
from live_eval.main_agent import deploy_main_agent_project
from live_eval.telemetry import measured_run_stats


class PausedAccounting(unittest.TestCase):
    def until(self, observe, timeout=15):
        end = time.monotonic() + timeout
        last = None
        while time.monotonic() < end:
            last = observe()
            if last:
                return last
            time.sleep(0.05)
        self.fail(f"Expected {observe.__name__} within {timeout} seconds, got {last!r}")

    def test_two_attached_receipts_recover_or_cancel_without_redispatch(self):
        daemon = Path(os.environ.get("CARGO_TARGET_DIR", ROOT / "target")) / "debug/nofyd"
        if not daemon.is_file():
            self.skipTest("build nofyd before running the HTTP integration test")
        replies = json.loads((Path(__file__).parent / "fixtures/attached-model-responses.json").read_text())
        with NofyDaemonManager(repo_root=ROOT, nofyd_bin=daemon, concurrency=4) as manager:
            client = NofyHttpClient(manager.url, manager.token)
            for cancel in (False, True):
                with self.subTest(cancel=cancel):
                    self.exercise(manager, client, replies, cancel)

    def exercise(self, manager, client, replies, cancel):
        started = threading.Event()
        stopped = threading.Event()
        requests = Counter()
        turn = 0

        def tool(index, call_id, name, arguments):
            return {"index": index, "id": call_id, "type": "function",
                    "function": {"name": name, "arguments": json.dumps(arguments)}}

        class Boundary(BaseHTTPRequestHandler):
            def log_message(self, *args):
                pass

            def do_POST(self):
                nonlocal turn
                body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
                first = next(m["content"] for m in body["messages"] if m["role"] == "user")
                if first != "pause accounting":
                    worker = next(name for name in replies if "BOUND_CHILD_" + name in first)
                    requests[worker] += 1
                    if len(requests) == 2:
                        started.set()
                    stopped.wait(30)
                    return
                turn += 1
                finish = "tool_calls"
                if turn == 1:
                    delta = {"tool_calls": [tool(i, "launch-" + name, "nofy_run_start",
                             {"scope": "attached", "tool": "task", "run_id": "worker-" + name,
                              "arguments": {"skill": "delegate", "args": "BOUND_CHILD_" + name +
                                            " reply with exactly " + name + " and no tools."}})
                             for i, name in enumerate(replies)]}
                elif turn == 2 and started.wait(10):
                    delta = {"tool_calls": [tool(0, "edit", "edit_file",
                             {"path": "approval.txt", "expected_sha256": hashlib.sha256(b"before\n").hexdigest(),
                              "edits": [{"old_text": "before", "new_text": "after", "expected_count": 1}]})]}
                else:
                    delta, finish = {"content": "done"}, "stop"
                events = []
                for item, reason in [(dict(role="assistant", **delta), None), ({}, finish)]:
                    chunk = {"id": "controlled-parent", "object": "chat.completion.chunk", "created": 1,
                             "model": "controlled-parent", "choices": [{"index": 0, "delta": item, "finish_reason": reason}]}
                    if reason:
                        # A real completed parent request has an independent positive
                        # usage receipt. Zero is deliberately not a native accounting
                        # proof; this fixture isolates two *child* unknown liabilities.
                        chunk["usage"] = {"prompt_tokens": 4, "completion_tokens": 2, "total_tokens": 6}
                    events.append("data: " + json.dumps(chunk) + "\n\n")
                response = ("".join(events) + "data: [DONE]\n\n").encode()
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream")
                self.send_header("Content-Length", str(len(response)))
                self.end_headers()
                self.wfile.write(response)

        with ThreadingHTTPServer(("127.0.0.1", 0), Boundary) as relay:
            threading.Thread(target=relay.serve_forever, daemon=True).start()
            try:
                workspace = manager.omni_ws_dir
                target = workspace / "approval.txt"
                target.write_text("before\n")
                name = "pause-" + uuid4().hex[:8]
                dep = deploy_main_agent_project(client, project_id=name, system_name=name, model="controlled-parent",
                    workspace_dir=workspace, base_url=f"http://127.0.0.1:{relay.server_port}/v1",
                    # This deterministic fixture explicitly declares its simulated
                    # physical endpoint maxima; a context-window preference is
                    # not an admission guarantee.
                    settings_overrides={"max_concurrency": 4, "endpoint_limits": {
                        "max_input_tokens": 262144, "max_output_tokens": 12288}})
                run = client.expect_ok(client.session_send({"system": name, "release": dep["release"],
                    "program": "main", "text": "pause accounting"}), "send")["run_id"]
                def recovery():
                    return client.run_inspect(run, view="recovery").body
                def pending():
                    r = recovery()
                    return r if r.get("approvals") and len(r["reconciliation"]["models"]) == 2 else None
                def ledger():
                    events = client.collect_run_events(run)
                    return measured_run_stats(client, run, events)["budget_reconciliation"]
                def status():
                    return (client.run_inspect(run).body.get("execution") or {}).get("status")
                def control(action, key, **fields):
                    return client.expect_ok(client.run_control(run, dict(action=action, idempotency_key=run + "-" + key,
                                                                         **fields)), action)
                paused = self.until(pending)
                initial = ledger()
                self.assertEqual((initial["pending_weight"], len(initial["pending"])), (548874, 4))
                if cancel:
                    control("cancel", "stop")
                    self.until(lambda: status() == "cancelled")
                    self.assertEqual(ledger()["pending_weight"], 548874)
                children = {}
                for event in client.collect_run_events(run):
                    scope = event["scope"]
                    if scope.get("parent_run_id") == run and scope.get("node_id"):
                        children[scope["run_id"]] = scope["node_id"].removeprefix("launch-")
                for i, item in enumerate(paused["reconciliation"]["models"]):
                    worker = children[item["ticket"]["request"]["run_id"]]
                    fields = {"reconcile_kind": "model", "receipt": {"ticket": item["ticket"],
                              "result": {"kind": "completed", "response": replies[worker]}}}
                    for _ in range(2):
                        control("reconcile", "evidence-" + worker, **fields)
                    if cancel:
                        self.until(lambda: ledger()["pending_weight"] == (1-i) * 274437)
                if not cancel:
                    control("approve", "allow", approval_id=paused["approvals"][0]["approval_id"],
                            allow=True, continue_run=True, scope="once")
                self.until(lambda: status() == ("cancelled" if cancel else "completed") and ledger()["difference"] == 0)
                summary = ledger()
                ids = {p["id"] for p in initial["pending"]}
                models = [m for m in summary["models"] if m["id"] in ids]
                self.assertEqual(len(models), 2)
                self.assertEqual(sorted(m["recovery"] for m in models),
                                 sorted([r["input_tokens"], r["output_tokens"]] for r in replies.values()))
                for m in models:
                    self.assertEqual(m["reserve"], (262144, 12288))
                    self.assertEqual(m["charged"], tuple(m["recovery"]))
                    self.assertEqual(m["charged"], m["provider"])
                    self.assertEqual(m["outcome"], "stopped" if cancel else "completed")
                    self.assertEqual(len(m["events"]), 0 if cancel else 1)
                self.assertEqual(target.read_text(), "before\n" if cancel else "after\n")
                self.assertEqual(requests, {"A": 1, "B": 1})
            finally:
                stopped.set()
                relay.shutdown()
