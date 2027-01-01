"""Shared campaign gateway session & measured task-execution helpers for `live_eval`."""
from __future__ import annotations

import contextlib
import hashlib
import json
import os
from pathlib import Path
import secrets
import selectors
import sqlite3
import subprocess
import sys
import time
import urllib.request
from typing import Any

from .fixture_helpers import canonical, write_once
from .physical_call_receipts import measured_physical_calls, physical_dispatch_matches
from .telemetry import measured_run_stats

REPO_ROOT = Path(__file__).resolve().parents[2]
LOCAL_KEY_ENV = "NOFY_EVAL_GATEWAY_TOKEN"
UPSTREAM_NAMES = ("NOFY_RSI_LIVE_BASE_URL", "NOFY_RSI_LIVE_API_KEY")
REQUEST_LIMIT = 1500
WINDOW_SECONDS = 21600


class GatewaySession:
    """Dedicated `live_eval.campaign_gateway` subprocess with durable SQLite dispatch authority."""

    def __init__(
        self,
        state: Path,
        *,
        request_limit: int = REQUEST_LIMIT,
        window_seconds: int = WINDOW_SECONDS,
        observe_context: bool = False,
        observe_shape: bool = False,
        port: int = 0,
        allow_loopback_http: bool = False,
        upstream_base_url: str | None = None,
        upstream_api_key: str | None = None,
        model: str | None = None,
        strip_parent_upstream_env: bool = True,
    ) -> None:
        self.state = state
        self.request_limit = request_limit
        self.window_seconds = window_seconds
        self.port = port
        self.observe_context = observe_context
        self.observe_shape = observe_shape
        self.allow_loopback_http = allow_loopback_http
        self._explicit_upstream_base_url = upstream_base_url
        self._explicit_upstream_api_key = upstream_api_key
        self._strip_parent_upstream_env = strip_parent_upstream_env
        self.model = model if model is not None else os.environ["NOFY_RSI_LIVE_MODEL"]
        self.token = secrets.token_hex(32)
        self.base_url: str | None = None
        self.proc: subprocess.Popen[str] | None = None

    def __enter__(self) -> GatewaySession:
        env = os.environ.copy()
        if self._explicit_upstream_base_url is not None and self._explicit_upstream_api_key is not None:
            env["NOFY_RSI_LIVE_BASE_URL"] = self._explicit_upstream_base_url
            env["NOFY_RSI_LIVE_API_KEY"] = self._explicit_upstream_api_key
            env["NOFY_RSI_LIVE_MODEL"] = self.model
        else:
            for name in UPSTREAM_NAMES:
                if not os.environ.get(name):
                    raise RuntimeError("missing authorized provider environment")
            if self._strip_parent_upstream_env:
                # Only the dedicated gateway process gets the original credentials.
                for name in UPSTREAM_NAMES:
                    os.environ.pop(name, None)
        env[LOCAL_KEY_ENV] = self.token
        if self._explicit_upstream_base_url is None:
            os.environ[LOCAL_KEY_ENV] = self.token
        try:
            cmd = [
                sys.executable,
                "-B",
                "-m",
                "live_eval.campaign_gateway",
                "--state-dir",
                str(self.state / "authority"),
                "--request-limit",
                str(self.request_limit),
                "--window-seconds",
                str(self.window_seconds),
                "--port",
                str(self.port),
            ]
            if self.observe_context:
                cmd.append("--observe-context")
            if self.observe_shape:
                cmd.append("--observe-shape")
            if self.allow_loopback_http:
                cmd.append("--allow-loopback-http")
            self.proc = subprocess.Popen(
                cmd,
                cwd=REPO_ROOT / "scripts",
                env=env,
                stdout=subprocess.PIPE,
                stderr=subprocess.DEVNULL,
                text=True,
            )
            assert self.proc.stdout is not None
            with selectors.DefaultSelector() as sel:
                sel.register(self.proc.stdout, selectors.EVENT_READ)
                if not sel.select(timeout=15):
                    raise RuntimeError("campaign gateway startup timed out")
                ready = json.loads(self.proc.stdout.readline())
            if ready.get("state") != "ready" or type(ready.get("port")) is not int:
                raise RuntimeError("campaign gateway did not start")
            self.base_url = f"http://127.0.0.1:{ready['port']}/v1"
            return self
        except BaseException:
            self.close()
            raise
        finally:
            for name in UPSTREAM_NAMES:
                env.pop(name, None)

    def summary(self) -> dict[str, Any]:
        assert self.base_url is not None
        req = urllib.request.Request(
            self.base_url.removesuffix("/v1") + "/campaign/status",
            headers={"Authorization": "Bearer " + self.token},
        )
        # The gateway is explicitly loopback, never use a system proxy.
        opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
        with opener.open(req, timeout=10) as resp:
            return json.load(resp)

    def context_receipts(self, before: dict[str, Any], after: dict[str, Any]) -> list[dict[str, Any]]:
        if not self.observe_context:
            raise RuntimeError("campaign has no actual provider context observer")
        lo, hi = before["admitted_attempts"], after["admitted_attempts"]
        # Read by exact durable attempt ID interval; verify coverage and
        # settled state instead of assuming a context match reached provider.
        db_path = self.state / "authority" / "dispatch.sqlite3"
        with contextlib.closing(sqlite3.connect(db_path.as_uri() + "?mode=ro", uri=True)) as db:
            rows = db.execute(
                "SELECT a.id,a.status,a.request_digest,c.matches,a.admitted,a.finished "
                "FROM attempt a JOIN context_receipt_v1 c ON a.id=c.attempt_id "
                "WHERE a.id>? AND a.id<=? ORDER BY a.id",
                (lo, hi),
            ).fetchall()
        if [r[0] for r in rows] != list(range(lo + 1, hi + 1)):
            raise RuntimeError("incomplete context receipt interval")
        if any(r[1] not in ("completed", "rejected") or r[5] is None for r in rows):
            raise RuntimeError("context receipt has unsettled provider outcome")
        return [
            {
                "id": r[0],
                "status": r[1],
                "request_digest": r[2],
                "matches": json.loads(r[3]),
                "admitted_ms": int(r[4] * 1000),
                "finished_ms": int(r[5] * 1000),
            }
            for r in rows
        ]

    def assert_open(self) -> dict[str, Any]:
        row = self.summary()
        states = row["states"]
        if states.get("unknown", 0) or states.get("usage_unknown", 0) or states.get("admitted", 0):
            raise RuntimeError("campaign has unsettled or uncertain dispatch evidence")
        if row["admitted_attempts"] >= row["request_limit"]:
            raise RuntimeError("campaign request limit reached")
        if row["deadline"] is not None and time.time() >= row["deadline"]:
            raise RuntimeError("campaign deadline reached")
        return row

    def close(self) -> None:
        if self.proc and self.proc.poll() is None:
            self.proc.terminate()
            try:
                self.proc.wait(timeout=10)
            except subprocess.TimeoutExpired:
                self.proc.kill()
                self.proc.wait()
        if self.proc and self.proc.stdout:
            self.proc.stdout.close()
        if self._explicit_upstream_base_url is None:
            os.environ.pop(LOCAL_KEY_ENV, None)

    def __exit__(self, *_args: Any) -> None:
        self.close()


def phase_dir(state: Path, name: str, manifest: dict[str, Any]) -> Path:
    out = state / name
    out.mkdir(mode=0o700)
    write_once(out / "manifest.json", manifest)
    write_once(
        out / "admission.json",
        {
            "manifest_sha256": hashlib.sha256(canonical(manifest).encode()).hexdigest(),
            "started_at": time.time(),
        },
    )
    return out


def task_result(
    client: Any,
    gateway: GatewaySession,
    manifest_case: dict[str, Any],
    deploy: dict[str, Any],
    out: Path,
    scrubber: Any,
    *,
    session_id: str | None = None,
) -> dict[str, Any]:
    before = gateway.assert_open()
    t0 = time.monotonic()
    cid = manifest_case["id"]
    # Persist the intent before admitting work; a crashed phase cannot silently rerun.
    write_once(
        out / (cid + ".intent.json"),
        {"case": cid, "release": deploy["release"], "gateway_before": before},
    )
    payload = (
        {"session_id": session_id, "text": manifest_case["prompt"]}
        if session_id
        else {
            "system": deploy["system"],
            "release": deploy["release"],
            "program": "main",
            "text": manifest_case["prompt"],
        }
    )
    if "approval_mode" in manifest_case:
        # An isolated operator-selected mode is distinct from a model asking
        # to approve its own child command. Never infer this from the prompt.
        payload["approval_mode"] = manifest_case["approval_mode"]
    sent = client.expect_ok(client.session_send(payload), cid)
    rid = str(sent["run_id"])
    write_once(out / (cid + ".run.json"), {"run_id": rid, "session_id": sent.get("session_id")})
    return finish_task_result(
        client,
        gateway,
        manifest_case,
        deploy,
        out,
        scrubber,
        rid=rid,
        session_id=sent.get("session_id"),
        before=before,
        t0=t0,
    )


def finish_task_result(
    client: Any,
    gateway: GatewaySession,
    manifest_case: dict[str, Any],
    deploy: dict[str, Any],
    out: Path,
    scrubber: Any,
    *,
    rid: str,
    session_id: str | None,
    before: dict[str, Any],
    t0: float,
    wall_prefix_ms: int = 0,
) -> dict[str, Any]:
    """Read a newly submitted or already-admitted isolated run exactly once."""
    cid = manifest_case["id"]
    kwargs: dict[str, Any] = {}
    if manifest_case.get("confined_approval_workspace"):
        from .confined_workspace_smoke import fixture_root_scope

        kwargs["approval_scope"] = lambda approval: fixture_root_scope(
            approval, manifest_case["confined_approval_workspace"]
        )
    if manifest_case.get("watch_running_approvals"):
        kwargs["watch_running_approvals"] = True
    result, timed_out = client.wait_run_settled(
        rid,
        timeout_sec=manifest_case.get("timeout_sec", 300),
        auto_approve=manifest_case.get("approval_policy") == "auto_approve_effects",
        **kwargs,
    )
    events = client.collect_run_events(rid)
    stats = measured_run_stats(client, rid, events)
    after = gateway.summary()
    observed = (result.get("outcome") or {}).get("output", "")
    expected = manifest_case["expected"]
    match = False
    if isinstance(expected, dict):
        try:
            match = json.loads(observed) == expected
        except (ValueError, TypeError):
            pass
    elif isinstance(observed, str):
        match = observed.strip() == expected
    mode = manifest_case.get("mode")
    # Logical model_started events omit context samples and internal repair
    # attempts. Compare the exact reconciled native physical ledger against
    # the independent gateway; missing or unreconciled data must fail.
    try:
        physical_calls = measured_physical_calls(stats)
    except ValueError:
        physical_calls = None
    checks = {
        "goal": match,
        "terminal": result.get("status") == "completed" and not timed_out,
        "ledger": stats["budget_accounting_error"] == 0,
        "confirmed_usage": (
            stats["confirmed_input_tokens"]
            == after["confirmed_input_tokens"] - before["confirmed_input_tokens"]
            and stats["confirmed_output_tokens"]
            == after["confirmed_output_tokens"] - before["confirmed_output_tokens"]
        ),
        "physical_dispatch": physical_dispatch_matches(stats, before, after),
        "settled_gateway": not any(
            after["states"].get(s, 0) for s in ("unknown", "usage_unknown", "admitted")
        ),
    }
    if mode == "direct":
        checks["direct_no_tool"] = (
            stats["tool_calls"] == 0 and stats["model_calls"] == 1 and physical_calls == 1
        )
    if mode == "tool":
        checks["observed_read"] = "read_file" in stats["successful_tools"]
    if mode == "delegate":
        checks["two_child_runs"] = len(stats["subagent_run_ids"]) >= 2
    record = {
        "case": cid,
        "passed": all(checks.values()),
        "checks": checks,
        "physical_model_calls": physical_calls,
        "wall_ms": wall_prefix_ms + int(1000 * (time.monotonic() - t0)),
        "result": result,
        "stats": stats,
        "release": deploy["release"],
        "events": events,
        "session_id": session_id,
        "gateway_before": before,
        "gateway_after": after,
    }
    write_once(out / (cid + ".result.json"), scrubber.scrub_obj(record))
    print(
        canonical(
            {
                "case": cid,
                "passed": record["passed"],
                "checks": checks,
                "logical_model_calls": stats["model_calls"],
                "physical_model_calls": physical_calls,
                "tokens": stats["total_confirmed_tokens"],
                "status": result.get("status"),
            }
        ),
        flush=True,
    )
    return record
