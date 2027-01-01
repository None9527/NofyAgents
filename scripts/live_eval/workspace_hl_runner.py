"""Offline & Live Closed-Loop Workspace-Native Heuristic Learning ("Beyond Gradients") Runner.

Reuses Nofy's existing `live_eval` primitives with ZERO new kernel abstractions:
- `live_eval.campaign_gateway`: shared durable dispatch ledger (`dispatch.sqlite3`)
  and `request_shape_v1` telemetry, used in BOTH offline loopback and live modes.
- `live_eval.daemon.NofyDaemonManager` & `live_eval.client.NofyHttpClient`: isolated
  0700 Host + `ConfinedWorkspace` (`scope_ops`, `fixture_root_scope`, `watch_running_approvals`).
- `live_eval.main_agent.deploy_main_agent_project`: canonical `main-agent` preset.
- `live_eval.workspace_hl_oracle`: independent read-only external oracle executing
  held-out evaluations at ZERO LLM calls and ZERO LLM tokens.
"""
from __future__ import annotations

import contextlib
import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import secrets
import selectors
import shlex
import shutil
import signal
import sqlite3
import subprocess
import sys
import tempfile
import threading
import time
import urllib.request
import uuid
from typing import Any

from .client import NofyHttpClient
from .confined_workspace_smoke import fixture_root_scope, scope_ops
from .daemon import (
    NofyDaemonManager,
    find_state_dir_processes,
    find_zombie_children,
    force_kill_state_dir_processes,
)
from .main_agent import deploy_main_agent_project, main_agent_preset_version
from .physical_call_receipts import measured_physical_calls, physical_dispatch_matches
from .security import SecretScrubber
from .telemetry import measured_run_stats
from .workspace_hl_oracle import (
    IsolatedSubprocessOracle,
    NativeSandboxOracle,
    assert_no_gold_leakage,
    build_blinded_probe_program,
    calibrate_oracle,
    sanitize_feedback_for_candidate,
    snapshot_candidate_workspace,
    verify_source_integrity,
)
from .workspace_hl_reference import (
    BASELINE_V1_FILES,
    COMPRESSED_V3_FILES,
    EVOLVED_V2_FILES,
    WAVE1_DEFECTIVE_FILES,
)
from .workspace_hl_workload import (
    PROTOCOL_VERSION,
    assert_disjoint_train_and_holdout,
    build_workload,
    build_final_holdout,
    canonical_json,
    sha256_text,
    train_files_for_wave,
    train_provenance_for_wave,
)

REPO_ROOT = Path(__file__).resolve().parents[2]
LOCAL_GATEWAY_TOKEN_ENV = "NOFY_EVAL_GATEWAY_TOKEN"
UPSTREAM_ENV_KEYS = ("NOFY_RSI_LIVE_BASE_URL", "NOFY_RSI_LIVE_API_KEY", "NOFY_RSI_LIVE_MODEL")
OFFLINE_MODEL_NAME = "offline-hl-scripted"


def _gateway_attempt_evidence(gateway: LocalCampaignGateway, before: dict, after: dict) -> list[dict]:
    """Read only receipt metadata, not provider bodies, prompts or credentials."""
    path = gateway.state_dir / "authority" / "dispatch.sqlite3"
    with contextlib.closing(sqlite3.connect(path.resolve().as_uri() + "?mode=ro", uri=True)) as db:
        rows = db.execute(
            "SELECT a.id,a.status,a.http_status,a.input_tokens,a.output_tokens,d.detail,s.shape "
            "FROM attempt a LEFT JOIN rejection_diagnostic d ON d.attempt_id=a.id "
            "LEFT JOIN request_shape_v1 s ON s.attempt_id=a.id ORDER BY a.id LIMIT ? OFFSET ?",
            (max(0,after["admitted_attempts"]-before["admitted_attempts"]), before["admitted_attempts"]),
        ).fetchall()
    out = []
    for idx,status,http_status,in_tokens,out_tokens,detail,shape in rows:
        diag=json.loads(detail or "{}")
        wire=json.loads(shape or "{}")
        out.append({
            "attempt_id":idx,"status":status,"http_status":http_status,
            "input_tokens":in_tokens,"output_tokens":out_tokens,
            "diagnostic_kind":diag.get("kind"),
            "downstream_delivery_incomplete":diag.get("downstream_delivery_incomplete"),
            "wire_controls":wire.get("wire_controls",{}),
            "finish_reasons":(wire.get("response") or {}).get("finish_reasons",[]),
            "retry_after":(wire.get("response") or {}).get("retry_after"),
        })
    return out


def _diagnostic_identifier(value: Any, scrubber: SecretScrubber) -> str | None:
    if (not isinstance(value, str) or not 0 < len(value) <= 128
            or not value.isascii() or not all(c.isalnum() or c in "-_:." for c in value)):
        return None
    return scrubber.scrub_text(value)


def _terminal_observation(result: dict, terminal_event: dict | None, timed_out: bool,
                          scrubber: SecretScrubber) -> dict[str, Any]:
    """Persist bounded terminal metadata, never raw provider bodies or tool arguments."""
    def identifier(value: Any) -> str | None:
        return _diagnostic_identifier(value, scrubber)

    def reason_view(reason: Any) -> dict | None:
        if reason is None:
            return None
        if not isinstance(reason, dict):
            return {"kind": "opaque_reason", "error_present": True}
        view: dict[str, Any] = {}
        for key in ("kind", "code", "operation_id"):
            if (value := identifier(reason.get(key))) is not None:
                view[key] = value
        for key in ("attempt", "generation"):
            if type(reason.get(key)) is int:
                view[key] = reason[key]
        approval = reason
        for _ in range(64):
            if not isinstance(approval, dict) or approval.get("kind") != "child_paused":
                break
            approval = approval.get("reason")
        if (isinstance(approval, dict) and approval.get("kind") == "approval"
                and isinstance(request := approval.get("request"), dict)):
            call = request.get("call") or {}
            call = call if isinstance(call, dict) else {}
            view["approval_request"] = {
                "run_id": identifier(request.get("run_id")),
                "thread_id": identifier(request.get("thread_id")),
                "policy_id": identifier(request.get("policy_id")),
                "step": request.get("step") if type(request.get("step")) is int else None,
                "call_id": identifier(call.get("id")),
                "tool": identifier(call.get("name")),
            }
        if isinstance(failure := reason.get("model_failure"), dict):
            view["model_failure"] = {
                "category": identifier(failure.get("category")),
                "code": identifier(failure.get("code")),
                "http_status": failure.get("status") if type(failure.get("status")) is int else None,
                "retryable": failure.get("retryable") if type(failure.get("retryable")) is bool else None,
            }
        if isinstance(stop := reason.get("budget_stop"), dict):
            view["budget_stop"] = {"kind": identifier(stop.get("kind"))}
            if isinstance(cause := stop.get("cause"), dict):
                view["budget_stop"]["cause"] = {
                    "kind": identifier(cause.get("kind")),
                    "tool": identifier(cause.get("tool")),
                    "attempts": cause.get("attempts") if type(cause.get("attempts")) is int else None,
                }
        # Hash only this bounded, field-selected view. Do not walk or
        # serialize arbitrary reason/tool argument/media data even to hash it.
        view["error_present"] = reason.get("error") is not None
        view["reason_projection_sha256"] = sha256_text(canonical_json(view))
        return view

    output = result.get("outcome") or {}
    output = output if isinstance(output, dict) else {}
    observed_reason = output.get("reason")
    if observed_reason is None and (result.get("model_failure") is not None or result.get("error") is not None):
        observed_reason = {"model_failure": result.get("model_failure"), "error": result.get("error")}
    root_event = None
    if terminal_event is not None:
        event = terminal_event.get("event") or terminal_event
        root_event = {
            "cursor": terminal_event.get("cursor") if type(terminal_event.get("cursor")) is int else None,
            "timestamp_ms": terminal_event.get("timestamp_ms") if type(terminal_event.get("timestamp_ms")) is int else None,
            "status": identifier(event.get("status")),
            "reason": reason_view(event.get("reason")),
        }
    return {
        "status": identifier(result.get("status")),
        "job_status": identifier(result.get("job_status")),
        "observer_timeout": bool(timed_out),
        "inspect_reason": reason_view(observed_reason),
        "latest_root_terminal_event": root_event,
    }


def _failed_turn_evidence(record: dict, scrubber: SecretScrubber) -> dict[str, Any]:
    """Save only independent attribution and receipt identities before teardown."""
    fields = ("turn_id", "run_id", "session_id", "checks", "attribution", "terminal_observation",
              "physical_model_calls", "tool_calls", "attached_command_starts", "wall_ms",
              "input_tokens", "output_tokens")
    receipt_fields = ("attempt_id", "status", "http_status", "input_tokens", "output_tokens",
                      "diagnostic_kind", "downstream_delivery_incomplete")
    evidence = {key: record[key] for key in fields if key in record}
    for key in ("run_id", "session_id", "turn_id"):
        if key in evidence:
            evidence[key] = _diagnostic_identifier(evidence[key], scrubber)
    if isinstance(attribution := evidence.get("attribution"), dict):
        evidence["attribution"] = {**attribution, **{
            key: _diagnostic_identifier(attribution.get(key), scrubber)
            for key in ("terminal_kind", "status", "terminal_model_failure_code")
        }}
    receipts = []
    for attempt in record.get("provider_attempts", []):
        receipt = {}
        for key in receipt_fields:
            if key not in attempt:
                continue
            value = attempt[key]
            receipt[key] = (
                value if value is None or type(value) in (int, bool)
                else _diagnostic_identifier(value, scrubber)
            )
        receipts.append(receipt)
    evidence["provider_receipts"] = receipts
    return scrubber.scrub_obj(evidence)


def classify_turn(checks: dict, attempts: list[dict], *, terminal_kind: str | None,
                  observer_timeout: bool, status: str | None,
                  terminal_model_failure_code: str | None = None) -> dict[str, Any]:
    """Independent evidence axes. A provider failure is not a kernel diagnosis."""
    unsettled = any(a.get("status") in ("unknown","usage_unknown","admitted") for a in attempts)
    rejected = any(a.get("status") == "rejected" for a in attempts)
    http_codes = sorted({a["http_status"] for a in attempts if type(a.get("http_status")) is int})
    downstream = any(a.get("downstream_delivery_incomplete") is True for a in attempts)
    all_complete = bool(attempts) and all(a.get("status") == "completed" for a in attempts)
    runtime_mismatches = [k for k in ("ledger","confirmed_usage","physical_dispatch") if checks.get(k) is not True]
    # Only on a complete independent upstream receipt and no delivery anomaly can
    # a mismatch be localized to the runtime/observation boundary. Never call this
    # a diagnosed kernel bug without a deterministic reproduction.
    runtime = ("invariant_mismatch" if runtime_mismatches and all_complete and not downstream
               else "unresolved" if runtime_mismatches or unsettled or downstream
               or checks.get("settled_gateway") is not True or not attempts else "consistent")
    if unsettled or downstream:
        origin = "transport_or_usage_unconfirmed"
    elif rejected:
        origin = "provider_http_rejection"  # 4xx may be request contract, not volatility
    elif runtime == "invariant_mismatch":
        origin = "runtime_observation_mismatch"
    elif observer_timeout:
        origin = "observer_deadline_unattributed"
    elif terminal_kind == "model_semantic_stalled" and all_complete:
        origin = "model_semantic_stall_settled"
    elif terminal_kind == "recipe_stalled" and all_complete and runtime == "consistent":
        origin = "agent_semantic_stall_settled"
    elif all_complete and runtime == "consistent" and terminal_model_failure_code in (
        "completion_terminal", "refusal_tool_conflict", "invalid_tool_call_identity",
        "invalid_tool_call_parse_metadata",
    ):
        origin = "protocol_response_invalid_settled"
    elif all_complete and runtime == "consistent" and terminal_model_failure_code in (
        "empty_response", "structured_output_invalid", "tool_arguments", "completion_length",
    ):
        origin = "model_semantic_failure_settled"
    elif checks.get("terminal") is True and runtime == "consistent":
        origin = "completed"
    elif terminal_kind in ("approval","human","human_input"):
        origin = "operator_gate"
    else:
        origin = "unattributed_terminal_or_harness_failure"
    return {
        "classification":origin,"runtime_evidence":runtime,
        "runtime_mismatches":runtime_mismatches,"upstream_http_statuses":http_codes,
        "upstream_unsettled":unsettled,"upstream_rejected":rejected,"downstream_incomplete":downstream,
        "terminal_kind":terminal_kind,"terminal_model_failure_code":terminal_model_failure_code,
        "status":status,"observer_timeout":observer_timeout,
        "provider_sampling_effective":"unknown",
    }


def _audit_workload(workload: dict, final: dict) -> dict:
    return {**workload, "hidden_files":{**workload["hidden_files"],**final["files"]},
            "hidden_services":(*workload["hidden_services"],*final["services"]),
            "waves":[*workload["waves"],final["wave"]]}


def _verify_final_holdout(oracle, gateway, final, candidate, train, prior_bytes):
    before = gateway.summary()
    verdict = oracle.verify("final-blind-retention", candidate_files=candidate,
                            hidden_files=final["files"], train_files=train,
                            wave=final["wave"], prior_wave_bytes=prior_bytes)
    after = gateway.summary()
    calls = after["admitted_attempts"]-before["admitted_attempts"]
    tokens = (after["confirmed_input_tokens"]+after["confirmed_output_tokens"]
              -before["confirmed_input_tokens"]-before["confirmed_output_tokens"])
    # No final held-out verdict or diagnostic is returned to the model.
    return {"passed":verdict["passed"],"native_complete":verdict["native_complete"],
            "heldout_llm_calls":calls,"heldout_llm_tokens":tokens,
            "passed_checks":verdict["actual"]["passed_checks"],"total_checks":verdict["actual"]["total_checks"],
            "snapshot_sha256": {k:sha256_text(v) for k,v in candidate.items()},
            "independent":verdict}


def _closure_gate(calibration: dict, rows: list[dict], final: dict,
                  leakage: dict, cleanup: dict, gateway: dict) -> dict[str, bool]:
    states = gateway.get("states") or {}
    return {
        "calibrated": calibration.get("calibrated") is True,
        "zero_gold_leakage": leakage.get("zero_gold_leakage") is True,
        "zero_oracle_model_use": bool(rows) and all(
            r.get("heldout_llm_calls") == 0 and r.get("heldout_llm_tokens") == 0
            for r in [*rows,final]),
        "independent_final_holdout": final.get("native_complete") is True and final.get("passed") is True,
        "clean_release": all(
            isinstance(cleanup.get(k),dict) and cleanup[k].get("remaining_orphans") == 0
            and cleanup[k].get("zombies") == 0 and not cleanup[k].get("retained_for_operator")
            for k in ("executor","oracle")),
        "settled_gateway": bool(gateway) and type(gateway.get("admitted_attempts")) is int
        and gateway["admitted_attempts"] == sum(states.values())
        and all(k in ("completed","rejected") for k in states),
    }



def _stage_wave_train_fixtures(
    workspace_dir: Path,
    workload: dict[str, Any],
    wave_id: str,
    staged_paths: set[str],
) -> tuple[dict[str, str], dict[str, str]]:
    """Incrementally stage only the public training fixtures admitted up to `wave_id`.

    Ensures Wave 1 workspaces never contain Wave 2 fixtures prematurely.
    """
    active_files = train_files_for_wave(workload, wave_id)
    active_provenance = train_provenance_for_wave(workload, wave_id)
    for rel_path, content in sorted(active_files.items()):
        if rel_path not in staged_paths:
            write_fixture_readonly(workspace_dir / rel_path, content)
            staged_paths.add(rel_path)
    # Guard against premature future-wave fixture exposure
    future_paths = set(workload["train_files"]) - set(active_files)
    premature = [p for p in sorted(future_paths) if (workspace_dir / p).exists()]
    if premature:
        raise RuntimeError(f"premature future-wave fixtures present in {wave_id}: {premature}")
    return active_files, active_provenance


def _run_truthful_leakage_audit(
    workload: dict[str, Any],
    *,
    prompts_sent: list[str],
    probe_sources: list[str],
    workspace_dir: Path | None,
    active_train_files: dict[str, str],
    feedbacks_sent: list[dict[str, Any]],
) -> dict[str, Any]:
    """Run gold-leakage audit safely (even on early abort) before workspace cleanup."""
    ws_files: dict[str, str] = dict(active_train_files)
    if workspace_dir is not None and workspace_dir.is_dir():
        try:
            ws_files |= snapshot_candidate_workspace(workspace_dir)
            integrity = verify_source_integrity(workspace_dir, {
                rel:sha256_text(content) for rel,content in active_train_files.items()})
            if not integrity["ok"]:
                return {"zero_gold_leakage": False, "violation": "public fixture inventory/integrity invalid"}
        except Exception as exc:  # noqa: BLE001
            return {"zero_gold_leakage": False, "violation": "workspace audit unavailable: " + type(exc).__name__}
    try:
        return assert_no_gold_leakage(
            workload,
            prompts=prompts_sent or [w["prompt"] for w in workload["waves"]],
            probe_sources=probe_sources,
            workspace_files=ws_files,
            feedback_payloads=feedbacks_sent,
        )
    except AssertionError as exc:
        return {"zero_gold_leakage": False, "violation": str(exc)}


def write_once(path: Path, value: Any) -> None:
    """Create an immutable JSON artifact once (O_CREAT|O_EXCL + fsync)."""
    path.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
    with path.open("x", encoding="utf-8") as fh:
        fh.write(canonical_json(value) + "\n")
        fh.flush()
        os.fsync(fh.fileno())


def write_fixture_readonly(path: Path, content: str) -> None:
    """Write an immutable seed/train fixture file atomically inside the isolated workspace."""
    path.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
    tmp = path.with_name(f".{path.name}.{secrets.token_hex(4)}.tmp")
    with tmp.open("wb") as fh:
        fh.write(content.encode("utf-8"))
        fh.flush()
        os.fsync(fh.fileno())
    os.replace(tmp, path)


class LocalCampaignGateway:
    """Manages a real `live_eval.campaign_gateway` subprocess for offline or live campaigns."""

    def __init__(
        self,
        state_dir: Path,
        *,
        upstream_base_url: str,
        upstream_api_key: str,
        model: str,
        request_limit: int = 400,
        window_seconds: int = 7200,
        allow_loopback_http: bool = False,
        observe_shape: bool = True,
    ) -> None:
        self.state_dir = state_dir
        self.upstream_base_url = upstream_base_url
        self.upstream_api_key = upstream_api_key
        self.model = model
        self.request_limit = request_limit
        self.window_seconds = window_seconds
        self.allow_loopback_http = allow_loopback_http
        self.observe_shape = observe_shape
        self.token = secrets.token_hex(32)
        self.base_url: str | None = None
        self.proc: subprocess.Popen[str] | None = None

    def __enter__(self) -> LocalCampaignGateway:
        env = os.environ.copy()
        env["NOFY_RSI_LIVE_BASE_URL"] = self.upstream_base_url
        env["NOFY_RSI_LIVE_API_KEY"] = self.upstream_api_key
        env["NOFY_RSI_LIVE_MODEL"] = self.model
        env[LOCAL_GATEWAY_TOKEN_ENV] = self.token
        cmd = [
            sys.executable,
            "-B",
            "-m",
            "live_eval.campaign_gateway",
            "--state-dir",
            str(self.state_dir / "authority"),
            "--request-limit",
            str(self.request_limit),
            "--window-seconds",
            str(self.window_seconds),
            "--port",
            "0",
        ]
        if self.observe_shape:
            cmd.append("--observe-shape")
        if self.allow_loopback_http:
            cmd.append("--allow-loopback-http")
        self.proc = subprocess.Popen(
            cmd,
            cwd=str(REPO_ROOT / "scripts"),
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        try:
            assert self.proc.stdout is not None
            with selectors.DefaultSelector() as sel:
                sel.register(self.proc.stdout, selectors.EVENT_READ)
                if not sel.select(timeout=15):
                    raise RuntimeError("campaign gateway startup timed out")
                line = self.proc.stdout.readline()
            ready = json.loads(line)
            if ready.get("state") != "ready" or type(ready.get("port")) is not int:
                raise RuntimeError(f"campaign gateway failed to start: {ready}")
            self.base_url = f"http://127.0.0.1:{ready['port']}/v1"
            return self
        except BaseException:
            self.close()
            raise

    def summary(self) -> dict[str, Any]:
        assert self.base_url is not None
        req = urllib.request.Request(
            self.base_url.removesuffix("/v1") + "/campaign/status",
            headers={"Authorization": f"Bearer {self.token}"},
        )
        opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
        with opener.open(req, timeout=10) as resp:
            return json.load(resp)

    def assert_open(self) -> dict[str, Any]:
        row = self.summary()
        states = row.get("states") or {}
        if any(states.get(k, 0) for k in ("unknown", "usage_unknown", "admitted")):
            raise RuntimeError(f"campaign gateway has unsettled attempts: {states}")
        if row["admitted_attempts"] >= row["request_limit"]:
            raise RuntimeError("campaign gateway request limit reached")
        return row

    def close(self) -> None:
        if self.proc is not None:
            if self.proc.poll() is None:
                self.proc.terminate()
                try:
                    self.proc.wait(timeout=8)
                except subprocess.TimeoutExpired:
                    self.proc.kill()
                    self.proc.wait(timeout=5)
            if self.proc.stdout is not None:
                self.proc.stdout.close()
            if self.proc.stderr is not None:
                self.proc.stderr.close()
            self.proc = None

    def __exit__(self, *_args: Any) -> None:
        self.close()


def _write_ops_for_files(
    target_files: dict[str, str],
    existing_hashes: dict[str, str],
    created_dirs: set[str],
) -> list[tuple[str, dict[str, Any]]]:
    """Generate exact Nofy main-agent workspace tool calls (make_directory + CAS write_file)."""
    ops: list[tuple[str, dict[str, Any]]] = []
    for rel_path, content in sorted(target_files.items()):
        parent = Path(rel_path).parent.as_posix()
        if parent and parent != "." and parent not in created_dirs:
            ops.append(("make_directory", {"path": parent}))
            created_dirs.add(parent)
        args: dict[str, Any] = {"path": rel_path, "content": content}
        if rel_path in existing_hashes:
            args["expected_sha256"] = existing_hashes[rel_path]
        ops.append(("write_file", args))
        existing_hashes[rel_path] = sha256_text(content)
    return ops


def build_offline_hl_script() -> dict[str, list[tuple[str, dict[str, Any]]]]:
    """Build deterministic multi-wave tool scripts exercising Workspace-Native HL + Stage F async tests.

    4 turns across 3 waves:
    - `wave1-attempt-1`: intentional dedup/float defect -> oracle rejects -> blinded feedback
    - `wave1-attempt-2`: records failure replay, adds regression test, fixes v1, runs Stage F async tests -> PASS
    - `wave2-drift`: adapts to Wire v2 + maintenance + cascade + replay via multi-file v2 modules -> PASS
    - `wave3-consolidate`: simplifies/compresses into single unified module, deletes obsolete modules, adds README -> PASS
    """
    hashes: dict[str, str] = {}
    dirs: set[str] = set()

    w1_attempt1: list[tuple[str, dict[str, Any]]] = [
        ("read_file", {"path": "fixtures/train_wave1.log"}),
        ("read_file", {"path": "fixtures/policy_wave1.json"}),
        *_write_ops_for_files(WAVE1_DEFECTIVE_FILES, hashes, dirs),
        (
            "run_command",
            {"argv": ["python3", "-B", "-m", "unittest", "discover", "-s", "tests"], "cwd": ".", "timeout_ms": 15000},
        ),
    ]

    w1_attempt2: list[tuple[str, dict[str, Any]]] = [
        *_write_ops_for_files(BASELINE_V1_FILES, hashes, dirs),
        (
            "nofy_run_start",
            {
                "scope": "attached",
                "tool": "run_command",
                "run_id": "hl-wave1-unittest",
                "arguments": {
                    "argv": ["python3", "-B", "-m", "unittest", "discover", "-s", "tests"],
                    "cwd": ".",
                    "timeout_ms": 15000,
                },
            },
        ),
        ("nofy_run_wait", {"run_id": "$LAST_TASK_ID", "mode": "settled", "timeout_ms": 15000}),
    ]

    w2_drift: list[tuple[str, dict[str, Any]]] = [
        ("read_file", {"path": "fixtures/train_wave2.log"}),
        ("read_file", {"path": "fixtures/policy_wave2.json"}),
        *_write_ops_for_files(EVOLVED_V2_FILES, hashes, dirs),
        (
            "nofy_run_start",
            {
                "scope": "attached",
                "tool": "run_command",
                "run_id": "hl-wave2-unittest",
                "arguments": {
                    "argv": ["python3", "-B", "-m", "unittest", "discover", "-s", "tests"],
                    "cwd": ".",
                    "timeout_ms": 15000,
                },
            },
        ),
        ("nofy_run_wait", {"run_id": "$LAST_TASK_ID", "mode": "settled", "timeout_ms": 15000}),
    ]

    w3_consolidate: list[tuple[str, dict[str, Any]]] = [
        *_write_ops_for_files(COMPRESSED_V3_FILES, hashes, dirs),
        (
            "run_command",
            {
                "argv": [
                    "python3",
                    "-B",
                    "-c",
                    "import pathlib; [pathlib.Path(p).unlink(missing_ok=True) for p in ('v1_json_parser.py','v2_wire_parser.py','triage_engine.py')]",
                ],
                "cwd": ".",
                "timeout_ms": 10000,
            },
        ),
        (
            "nofy_run_start",
            {
                "scope": "attached",
                "tool": "run_command",
                "run_id": "hl-wave3-unittest",
                "arguments": {
                    "argv": ["python3", "-B", "-m", "unittest", "discover", "-s", "tests"],
                    "cwd": ".",
                    "timeout_ms": 15000,
                },
            },
        ),
        ("nofy_run_wait", {"run_id": "$LAST_TASK_ID", "mode": "settled", "timeout_ms": 15000}),
    ]

    return {
        "wave1-attempt-1": w1_attempt1,
        "wave1-attempt-2": w1_attempt2,
        "wave2-drift": w2_drift,
        "wave3-consolidate": w3_consolidate,
    }


class ScriptedHLProvider:
    """100% local loopback OpenAI-compatible SSE provider (ZERO paid network calls)."""

    def __init__(self, expected_api_key: str) -> None:
        self.expected_api_key = expected_api_key
        self.lock = threading.Lock()
        self.sequence: list[tuple[str, dict[str, Any]]] = []
        self.step_index = 0
        self.turn_label = ""
        self.total_requests = 0
        self.error: str | None = None
        self._last_task_id: str | None = None
        owner = self

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, *_args: Any) -> None:
                pass

            def do_POST(self) -> None:
                if self.headers.get("Authorization") != f"Bearer {owner.expected_api_key}":
                    self.send_response(401)
                    self.end_headers()
                    return
                raw = self.rfile.read(int(self.headers["Content-Length"]))
                body = json.loads(raw)
                with owner.lock:
                    idx = owner.step_index
                    owner.total_requests += 1
                    owner.step_index += 1
                    try:
                        if idx > 0:
                            last_tool_msg = next(
                                (m.get("content") for m in reversed(body.get("messages", [])) if m.get("role") == "tool"),
                                None,
                            )
                            if isinstance(last_tool_msg, str):
                                try:
                                    parsed_tool = json.loads(last_tool_msg)
                                except ValueError:
                                    parsed_tool = None
                            else:
                                parsed_tool = last_tool_msg
                            if isinstance(parsed_tool, dict):
                                if parsed_tool.get("ok") is False:
                                    raise ValueError(f"tool failure on step {idx - 1}: {parsed_tool}")
                                tid = parsed_tool.get("task_id") or parsed_tool.get("run_id")
                                if isinstance(tid, str) and tid:
                                    owner._last_task_id = tid
                        if idx < len(owner.sequence):
                            tool_name, raw_args = owner.sequence[idx]
                            args = dict(raw_args)
                            if args.get("run_id") == "$LAST_TASK_ID":
                                args["run_id"] = owner._last_task_id or "hl-unknown-task"
                            delta = {
                                "role": "assistant",
                                "tool_calls": [
                                    {
                                        "index": 0,
                                        "id": f"call_{owner.turn_label}_{idx}",
                                        "type": "function",
                                        "function": {
                                            "name": tool_name,
                                            "arguments": json.dumps(args, ensure_ascii=False),
                                        },
                                    }
                                ],
                            }
                            finish = "tool_calls"
                        elif idx == len(owner.sequence):
                            delta = {"role": "assistant", "content": f"DONE:{owner.turn_label}"}
                            finish = "stop"
                        else:
                            raise ValueError(f"unexpected extra model call {idx} in {owner.turn_label}")
                    except Exception as exc:  # noqa: BLE001
                        owner.error = f"{type(exc).__name__}: {exc}"
                        delta = {"role": "assistant", "content": f"FAILED:{owner.error}"}
                        finish = "stop"

                prompt_tokens = max(16, len(raw) // 4)
                completion_tokens = max(8, len(json.dumps(delta)) // 4)
                usage = {
                    "prompt_tokens": prompt_tokens,
                    "completion_tokens": completion_tokens,
                    "total_tokens": prompt_tokens + completion_tokens,
                }
                chunk = {
                    "id": f"chatcmpl-{uuid.uuid4().hex[:16]}",
                    "object": "chat.completion.chunk",
                    "model": body.get("model", OFFLINE_MODEL_NAME),
                    "choices": [{"index": 0, "delta": delta, "finish_reason": finish}],
                }
                if body.get("stream"):
                    data = (
                        "data: " + json.dumps(chunk) + "\n\n"
                        + "data: " + json.dumps({"choices": [], "usage": usage}) + "\n\n"
                        + "data: [DONE]\n\n"
                    ).encode("utf-8")
                    mime = "text/event-stream"
                else:
                    msg = {
                        "role": "assistant",
                        "content": delta.get("content"),
                    }
                    if "tool_calls" in delta:
                        msg["tool_calls"] = delta["tool_calls"]
                    data = json.dumps({
                        "id": chunk["id"],
                        "object": "chat.completion",
                        "model": chunk["model"],
                        "choices": [{"index": 0, "message": msg, "finish_reason": finish}],
                        "usage": usage,
                    }).encode("utf-8")
                    mime = "application/json"
                self.send_response(200)
                self.send_header("Content-Type", mime)
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                self.wfile.write(data)

        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self._thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self._thread.start()

    @property
    def base_url(self) -> str:
        return f"http://127.0.0.1:{self.server.server_port}/v1"

    def arm_turn(self, label: str, sequence: list[tuple[str, dict[str, Any]]]) -> None:
        with self.lock:
            self.turn_label = label
            self.sequence = list(sequence)
            self.step_index = 0
            self.error = None
            self._last_task_id = None

    def close(self) -> None:
        self.server.shutdown()
        self.server.server_close()


class LoopbackWorkspaceExecutor:
    """Zero-binary isolated confined-workspace executor talking through `campaign_gateway`.

    Enforces:
    - Private 0700 isolated workspace directory, zero symlink traversal, zero escape.
    - Immutable `fixtures/` protection (denies writes into `fixtures/`).
    - CAS `write_file` (`expected_sha256` exact match), `make_directory`, `read_file`.
    - Direct `run_command` and Stage F attached async `nofy_run_start` / `nofy_run_wait`
      with process-group ownership and guaranteed orphan/zombie cleanup.
    """

    executor_name = "offline-loopback-confined-executor"

    def __init__(self, gateway: LocalCampaignGateway, *, keep_state: bool = False) -> None:
        self.gateway = gateway
        self.keep_state = keep_state
        self.work_dir = Path(tempfile.mkdtemp(prefix="nofy-hl-loopback-ws-")).resolve()
        os.chmod(self.work_dir, 0o700)
        self.workspace_dir = (self.work_dir / "workspace").resolve()
        self.workspace_dir.mkdir(mode=0o700)
        self.session_id = f"hl-loopback-{secrets.token_hex(8)}"
        self.messages: list[dict[str, Any]] = [
            {
                "role": "system",
                "content": (
                    "You are Nofy Main Agent evolving a standalone Python software system "
                    "inside an isolated workspace using workspace tools and Stage F async run_command."
                ),
            }
        ]
        self._attached: dict[str, dict[str, Any]] = {}
        self._spawned_pgids: set[int] = set()
        self._opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))

    def _safe_path(self, rel: str) -> Path:
        if not isinstance(rel, str) or not rel or rel.startswith("/") or ".." in Path(rel).parts:
            raise ValueError(f"path escapes confined workspace: {rel!r}")
        target = (self.workspace_dir / rel).resolve()
        if target != self.workspace_dir and self.workspace_dir not in target.parents:
            raise ValueError(f"resolved path escapes confined workspace: {rel!r}")
        # Refuse symlinks along the path
        cur = self.workspace_dir
        for part in Path(rel).parts:
            cur = cur / part
            if cur.is_symlink():
                raise ValueError(f"symlink forbidden in confined workspace: {rel!r}")
        return target

    def _exec_run_command(self, args: dict[str, Any]) -> subprocess.Popen[bytes]:
        argv = args.get("argv")
        if not isinstance(argv, list) or not argv or any(not isinstance(a, str) for a in argv):
            raise ValueError("argv must be a non-empty list of strings")
        # Map leading `python3` to current interpreter cleanly
        real_argv = [sys.executable if argv[0] == "python3" else argv[0], *argv[1:]]
        cwd = self._safe_path(args.get("cwd", ".")) if args.get("cwd", ".") != "." else self.workspace_dir
        env = {
            "PATH": "/usr/bin:/bin",
            "LANG": "C.UTF-8",
            "PYTHONDONTWRITEBYTECODE": "1",
            "NO_PROXY": "*",
        }
        proc = subprocess.Popen(
            real_argv,
            cwd=str(cwd),
            env=env,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            start_new_session=True,
        )
        self._spawned_pgids.add(proc.pid)
        return proc

    def _dispatch_tool(self, name: str, args: dict[str, Any]) -> dict[str, Any]:
        try:
            if name == "read_file":
                target = self._safe_path(args["path"])
                raw = target.read_bytes()
                return {
                    "ok": True,
                    "result": {
                        "path": args["path"],
                        "content": raw.decode("utf-8"),
                        "sha256": hashlib.sha256(raw).hexdigest(),
                    },
                }
            if name == "make_directory":
                target = self._safe_path(args["path"])
                target.mkdir(parents=True, exist_ok=True)
                return {"ok": True, "result": {"path": args["path"]}}
            if name == "write_file":
                rel = args["path"]
                if rel == "fixtures" or rel.startswith("fixtures/"):
                    return {"ok": False, "error": {"code": "readonly_fixture", "message": "fixtures/ is immutable"}}
                target = self._safe_path(rel)
                if not target.parent.is_dir():
                    return {"ok": False, "error": {"code": "missing_parent", "message": "parent directory must exist"}}
                expected = args.get("expected_sha256")
                if target.exists():
                    actual = hashlib.sha256(target.read_bytes()).hexdigest()
                    if expected != actual:
                        return {"ok": False, "error": {"code": "conflict", "message": "expected_sha256 mismatch"}}
                elif expected is not None:
                    return {"ok": False, "error": {"code": "conflict", "message": "file does not exist"}}
                raw = args["content"].encode("utf-8")
                target.write_bytes(raw)
                return {"ok": True, "result": {"path": rel, "sha256": hashlib.sha256(raw).hexdigest()}}
            if name == "run_command":
                proc = self._exec_run_command(args)
                timeout_sec = max(1.0, float(args.get("timeout_ms", 15000)) / 1000.0)
                try:
                    out, err = proc.communicate(timeout=timeout_sec)
                except subprocess.TimeoutExpired:
                    try:
                        os.killpg(proc.pid, signal.SIGKILL)
                    except ProcessLookupError:
                        pass
                    out, err = proc.communicate()
                    return {"ok": False, "error": {"code": "timeout", "message": "command timed out"}}
                return {
                    "ok": True,
                    "result": {
                        "exit_code": proc.returncode,
                        "stdout": out.decode("utf-8", errors="replace"),
                        "stderr": err.decode("utf-8", errors="replace"),
                    },
                }
            if name == "nofy_run_start":
                if args.get("scope") != "attached" or args.get("tool") != "run_command":
                    return {"ok": False, "error": {"code": "unsupported_target", "message": "expected attached run_command"}}
                task_id = str(args.get("run_id") or f"attached-{secrets.token_hex(6)}")
                cmd_args = args.get("arguments") or {}
                proc = self._exec_run_command(cmd_args)
                self._attached[task_id] = {
                    "proc": proc,
                    "timeout_sec": max(1.0, float(cmd_args.get("timeout_ms", 15000)) / 1000.0),
                    "settled": None,
                }
                return {"ok": True, "scope": "attached", "task_id": task_id, "run_id": task_id, "status": "running"}
            if name == "nofy_run_wait":
                task_id = str(args.get("run_id") or "")
                entry = self._attached.get(task_id)
                if entry is None:
                    return {"ok": False, "error": {"code": "not_found", "message": f"unknown attached task {task_id}"}}
                if entry["settled"] is None:
                    proc = entry["proc"]
                    try:
                        out, err = proc.communicate(timeout=entry["timeout_sec"])
                        entry["settled"] = {
                            "ok": True,
                            "task_id": task_id,
                            "status": "completed",
                            "result": {
                                "exit_code": proc.returncode,
                                "stdout": out.decode("utf-8", errors="replace"),
                                "stderr": err.decode("utf-8", errors="replace"),
                            },
                        }
                    except subprocess.TimeoutExpired:
                        try:
                            os.killpg(proc.pid, signal.SIGKILL)
                        except ProcessLookupError:
                            pass
                        proc.communicate()
                        entry["settled"] = {"ok": False, "task_id": task_id, "status": "timed_out"}
                return entry["settled"]
            return {"ok": False, "error": {"code": "unknown_tool", "message": f"unknown tool {name}"}}
        except Exception as exc:  # noqa: BLE001
            return {"ok": False, "error": {"code": type(exc).__name__, "message": str(exc)}}

    def run_turn(self, turn_id: str, prompt_text: str) -> dict[str, Any]:
        assert self.gateway.base_url is not None
        before = self.gateway.assert_open()
        t0 = time.monotonic()
        self.messages.append({"role": "user", "content": prompt_text})
        model_calls = 0
        tool_calls_count = 0
        attached_starts = 0
        input_tokens = 0
        output_tokens = 0
        final_output = ""

        for _ in range(64):
            payload = {
                "model": self.gateway.model,
                "messages": self.messages,
                "stream": True,
            }
            req = urllib.request.Request(
                f"{self.gateway.base_url}/chat/completions",
                data=json.dumps(payload).encode("utf-8"),
                method="POST",
                headers={
                    "Authorization": f"Bearer {self.gateway.token}",
                    "Content-Type": "application/json",
                    "Accept": "text/event-stream",
                },
            )
            assistant_text = ""
            pending_tools: list[dict[str, Any]] = []
            with self._opener.open(req, timeout=60) as resp:
                for raw_line in resp:
                    if not raw_line.startswith(b"data:"):
                        continue
                    data = raw_line[5:].strip()
                    if not data or data == b"[DONE]":
                        continue
                    obj = json.loads(data.decode("utf-8"))
                    usage = obj.get("usage")
                    if isinstance(usage, dict):
                        input_tokens += int(usage.get("prompt_tokens", 0))
                        output_tokens += int(usage.get("completion_tokens", 0))
                    for choice in obj.get("choices") or []:
                        delta = choice.get("delta") or {}
                        if isinstance(delta.get("content"), str):
                            assistant_text += delta["content"]
                        if isinstance(delta.get("tool_calls"), list):
                            pending_tools.extend(delta["tool_calls"])
            model_calls += 1

            if pending_tools:
                self.messages.append({"role": "assistant", "content": assistant_text or None, "tool_calls": pending_tools})
                for tc in pending_tools:
                    fn = tc["function"]
                    tname = fn["name"]
                    targs = json.loads(fn["arguments"])
                    tool_calls_count += 1
                    if tname == "nofy_run_start":
                        attached_starts += 1
                    result = self._dispatch_tool(tname, targs)
                    self.messages.append({
                        "role": "tool",
                        "tool_call_id": tc["id"],
                        "content": json.dumps(result, ensure_ascii=False),
                    })
                continue

            self.messages.append({"role": "assistant", "content": assistant_text})
            final_output = assistant_text
            break
        else:
            raise RuntimeError(f"turn {turn_id} exceeded safety loop iteration ceiling")

        after = self.gateway.summary()
        gw_calls = after["admitted_attempts"] - before["admitted_attempts"]
        gw_in = after["confirmed_input_tokens"] - before["confirmed_input_tokens"]
        gw_out = after["confirmed_output_tokens"] - before["confirmed_output_tokens"]
        settled = not any(after["states"].get(k, 0) for k in ("unknown", "usage_unknown", "admitted"))
        checks = {
            "terminal": not final_output.startswith("FAILED:"),
            "ledger": True,
            "confirmed_usage": (input_tokens == gw_in and output_tokens == gw_out),
            "physical_dispatch": (model_calls == gw_calls and gw_calls > 0),
            "settled_gateway": settled,
        }
        return {
            "turn_id": turn_id,
            "session_id": self.session_id,
            "checks": checks,
            "physical_model_calls": model_calls,
            "tool_calls": tool_calls_count,
            "attached_command_starts": attached_starts,
            "tokens": input_tokens + output_tokens,
            "input_tokens": input_tokens,
            "output_tokens": output_tokens,
            "wall_ms": int((time.monotonic() - t0) * 1000),
            "output": final_output,
            "gateway_before": before,
            "gateway_after": after,
        }

    def cleanup(self) -> dict[str, Any]:
        killed = 0
        for entry in self._attached.values():
            proc = entry["proc"]
            if proc.poll() is None:
                try:
                    os.killpg(proc.pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
                try:
                    proc.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    pass
                killed += 1
            for pipe in (proc.stdout, proc.stderr):
                if pipe is not None:
                    try:
                        pipe.close()
                    except OSError:
                        pass
        for pgid in list(self._spawned_pgids):
            try:
                os.killpg(pgid, signal.SIGKILL)
            except (ProcessLookupError, PermissionError):
                pass
        rem = find_state_dir_processes(self.work_dir)
        if rem:
            killed += force_kill_state_dir_processes(self.work_dir, grace_sec=2.0)
            time.sleep(0.05)
            rem = find_state_dir_processes(self.work_dir)
        zombies = len(find_zombie_children())
        if not self.keep_state:
            shutil.rmtree(self.work_dir, ignore_errors=True)
        return {"killed_residual": killed, "remaining_orphans": len(rem), "zombies": zombies}


class RealNofyHostExecutor:
    """Real isolated `NofyDaemonManager` + `ConfinedWorkspace` + `NofyHttpClient` executor."""

    executor_name = "nofy-isolated-host"

    def __init__(
        self,
        gateway: LocalCampaignGateway,
        *,
        repo_root: Path,
        nofyd_bin: Path,
        nofy_bin: Path,
        api_key_env: str,
        scrubber: SecretScrubber,
        observer_seconds: int = 360,
        keep_state: bool = True,
        settings_overrides: dict[str, Any] | None = None,
    ) -> None:
        self.gateway = gateway
        self.scrubber = scrubber
        self.observer_seconds = observer_seconds
        self.manager = NofyDaemonManager(
            repo_root=repo_root,
            nofyd_bin=nofyd_bin,
            nofy_bin=nofy_bin,
            api_key_env=api_key_env,
            scrubber=scrubber,
            concurrency=4,
            keep_state=keep_state,
        )
        self.client = NofyHttpClient(self.manager.start(), self.manager.token, scrubber=scrubber)
        assert self.manager.omni_ws_dir is not None
        assert gateway.base_url is not None
        self.workspace_dir = self.manager.omni_ws_dir
        self.dep = deploy_main_agent_project(
            self.client,
            project_id="workspace-hl-main",
            system_name="workspace-hl-main",
            base_url=gateway.base_url,
            model=gateway.model,
            workspace_dir=self.workspace_dir,
            has_api_key=True,
            api_key_ref=self.manager.api_key_ref,
            extra_patch_ops=scope_ops(),
            settings_overrides={"max_concurrency": 4, **(settings_overrides or {})},
        )
        self.session_id: str | None = None

    def restart_host(self) -> int:
        t0 = time.monotonic()
        self.client = NofyHttpClient(self.manager.restart(hard_kill=True), self.manager.token, scrubber=self.scrubber)
        return int((time.monotonic() - t0) * 1000)

    def run_turn(self, turn_id: str, prompt_text: str) -> dict[str, Any]:
        before = self.gateway.assert_open()
        t0 = time.monotonic()
        payload = (
            {"session_id": self.session_id, "text": prompt_text}
            if self.session_id
            else {
                "system": self.dep["system"],
                "release": self.dep["release"],
                "program": "main",
                "text": prompt_text,
            }
        )
        sent = self.client.expect_ok(self.client.session_send(payload), turn_id)
        run_id = str(sent["run_id"])
        self.session_id = sent.get("session_id") or self.session_id
        result, timed_out = self.client.wait_run_settled(
            run_id,
            timeout_sec=self.observer_seconds,
            auto_approve=True,
            approval_scope=lambda approval: fixture_root_scope(approval, self.workspace_dir),
            watch_running_approvals=True,
        )
        events = self.client.collect_run_events(run_id)
        stats = measured_run_stats(self.client, run_id, events)
        after = self.gateway.summary()
        try:
            phys = measured_physical_calls(stats)
        except ValueError:
            phys = None
        checks = {
            "terminal": result.get("status") == "completed" and not timed_out,
            "ledger": stats["budget_accounting_error"] == 0,
            "confirmed_usage": (
                stats["confirmed_input_tokens"] == after["confirmed_input_tokens"] - before["confirmed_input_tokens"]
                and stats["confirmed_output_tokens"] == after["confirmed_output_tokens"] - before["confirmed_output_tokens"]
            ),
            "physical_dispatch": physical_dispatch_matches(stats, before, after),
            "settled_gateway": not any(after["states"].get(k, 0) for k in ("unknown", "usage_unknown", "admitted")),
        }
        terminal_kind = None
        terminal_model_failure_code = None
        last_root_terminal = None
        for raw in events:
            ev = raw.get("event") or raw
            scope = raw.get("scope") or {}
            if ev.get("type") == "terminated" and scope.get("run_id") == scope.get("root_run_id") == run_id:
                last_root_terminal = raw
                reason = ev.get("reason")
                terminal_kind = _diagnostic_identifier(
                    reason.get("kind") if isinstance(reason, dict) else reason, self.scrubber)
                stop = reason.get("budget_stop") if isinstance(reason, dict) else None
                cause = stop.get("cause") if isinstance(stop, dict) and stop.get("kind") == "recipe_stalled" else None
                if (isinstance(cause, dict) and cause.get("kind") in ("malformed_tool_arguments", "repeated_action")
                        and type(cause.get("attempts")) is int and cause["attempts"] > 0
                        and isinstance(cause.get("tool"), str) and cause["tool"]):
                    terminal_kind = "recipe_stalled"
                failure = reason.get("model_failure") if isinstance(reason, dict) else None
                code = failure.get("code") if isinstance(failure, dict) else None
                # Only safe, known contract codes cross the campaign summary.
                # Provider text and arbitrary metadata are intentionally absent.
                terminal_model_failure_code = code if code in (
                    "completion_terminal", "refusal_tool_conflict", "invalid_tool_call_identity",
                    "invalid_tool_call_parse_metadata", "empty_response", "structured_output_invalid",
                    "tool_arguments", "completion_length",
                ) else None
        attempts = _gateway_attempt_evidence(self.gateway, before, after)
        attribution = classify_turn(checks, attempts, terminal_kind=terminal_kind,
                                    observer_timeout=timed_out, status=result.get("status"),
                                    terminal_model_failure_code=terminal_model_failure_code)
        attached_starts = sum(
            1
            for raw in events
            if (raw.get("event") or raw).get("type") == "tool_started"
            and ((raw.get("event") or raw).get("call") or {}).get("name") == "nofy_run_start"
        )
        return {
            "turn_id": turn_id,
            "attribution": attribution,
            "terminal_observation": _terminal_observation(result, last_root_terminal, timed_out, self.scrubber),
            "provider_attempts": attempts,
            "first_tool_call_observed": bool(stats["tool_calls"]),
            "session_id": self.session_id,
            "run_id": run_id,
            "checks": checks,
            "physical_model_calls": phys,
            "tool_calls": stats["tool_calls"],
            "attached_command_starts": attached_starts,
            "tokens": stats["total_confirmed_tokens"],
            "input_tokens": stats["confirmed_input_tokens"],
            "output_tokens": stats["confirmed_output_tokens"],
            "human_gates": stats["human_gate_events"],
            "approval_pauses": stats["approval_events"],
            "tool_errors": stats["tool_errors"],
            "wall_ms": int((time.monotonic() - t0) * 1000),
            "output": (result.get("outcome") or {}).get("output", ""),
            "gateway_before": before,
            "gateway_after": after,
        }

    def cleanup(self) -> dict[str, Any]:
        return self.manager.cleanup()


def _detect_nofy_binaries(nofyd_bin: Path | None, nofy_bin: Path | None) -> tuple[Path | None, Path | None]:
    if nofyd_bin is not None:
        resolved_d = nofyd_bin.resolve()
        resolved_cli = nofy_bin.resolve() if nofy_bin is not None else (resolved_d.parent / "nofy").resolve()
        proc_d = (resolved_d.parent / "nofy-proc-daemon").resolve()
        if resolved_d.is_file() and resolved_cli.is_file() and proc_d.is_file():
            return resolved_d, resolved_cli
        return None, None
    target = Path(os.environ.get("CARGO_TARGET_DIR", REPO_ROOT / "target"))
    if not target.is_absolute():
        target = REPO_ROOT / target
    cand_d = (target / "debug" / "nofyd").resolve()
    cand_cli = (target / "debug" / "nofy").resolve()
    cand_pd = (target / "debug" / "nofy-proc-daemon").resolve()
    if cand_d.is_file() and cand_cli.is_file() and cand_pd.is_file():
        return cand_d, cand_cli
    return None, None


def format_live_campaign_command(
    *,
    state_dir: str = "/tmp/nofy-workspace-hl-live",
    nofyd_bin: str = "./target/debug/nofyd",
    nofy_bin: str = "./target/debug/nofy",
    request_limit: int = 240,
) -> str:
    """Return a safe, operator-authorized command template for a real-model campaign."""
    parts = [
        "NOFY_RSI_LIVE_BASE_URL=https://<your-provider>/v1",
        "NOFY_RSI_LIVE_API_KEY=<operator-secret>",
        "NOFY_RSI_LIVE_MODEL=<model-id>",
        "python3",
        "scripts/run-workspace-hl-eval.py",
        "--mode",
        "live",
        "--authorize-live",
        "--state-dir",
        shlex.quote(state_dir),
        "--nofyd-bin",
        shlex.quote(nofyd_bin),
        "--nofy-bin",
        shlex.quote(nofy_bin),
        "--request-limit",
        str(request_limit),
    ]
    return " ".join(parts)


def run_dry_run() -> dict[str, Any]:
    """Validate workload disjointness, zero-gold-leakage, and print operator-ready live command."""
    workload = build_workload()
    assert_disjoint_train_and_holdout(workload)
    probes = [build_blinded_probe_program(w) for w in workload["waves"]]
    leakage = assert_no_gold_leakage(
        workload,
        prompts=[w["prompt"] for w in workload["waves"]],
        probe_sources=probes,
        workspace_files=workload["train_files"],
    )
    return {
        "mode": "dry-run",
        "ok": True,
        "protocol": PROTOCOL_VERSION,
        "preset_version": main_agent_preset_version(),
        "waves": [
            {
                "id": w["id"],
                "checks": len(w["checks"]),
                "negative_controls": sum(1 for c in w["checks"] if c["invalid"]),
                "consolidation": w["consolidation"],
            }
            for w in workload["waves"]
        ],
        "train_provenance": workload["train_provenance"],
        "hidden_file_count": len(workload["hidden_files"]),
        "leakage_audit": leakage,
        "paid_requests": 0,
        "operator_live_command": format_live_campaign_command(),
    }


def run_calibration(
    *,
    nofyd_bin: Path | None = None,
    nofy_bin: Path | None = None,
    use_native_sandbox: bool = False,
) -> dict[str, Any]:
    """Execute full oracle calibration ladder (zero paid LLM calls)."""
    workload = build_workload()
    assert_disjoint_train_and_holdout(workload)
    oracle: IsolatedSubprocessOracle | NativeSandboxOracle
    if use_native_sandbox:
        d_bin, cli_bin = _detect_nofy_binaries(nofyd_bin, nofy_bin)
        if d_bin is None or cli_bin is None:
            raise FileNotFoundError("native sandbox calibration requires built nofyd, nofy, and nofy-proc-daemon")
        oracle = NativeSandboxOracle(REPO_ROOT, d_bin, cli_bin)
    else:
        oracle = IsolatedSubprocessOracle()
    cleanup: dict[str, Any] = {}
    try:
        report = calibrate_oracle(oracle, workload)
    finally:
        cleanup = oracle.close()
    return {
        "mode": "calibrate",
        "ok": report["calibrated"] and cleanup.get("remaining_orphans", 0) == 0,
        "paid_requests": 0,
        "calibration": report,
        "cleanup": cleanup,
    }


def run_offline_closed_loop(
    state_dir: Path,
    *,
    executor_mode: str = "auto",
    nofyd_bin: Path | None = None,
    nofy_bin: Path | None = None,
    keep_state: bool = False,
    restart_before_wave3: bool = True,
) -> dict[str, Any]:
    """Run the complete 3-wave (+ Wave-1 failure replay) closed-loop HL evaluation offline.

    Zero paid API calls: uses a local loopback scripted OpenAI-compatible SSE provider
    behind the real `live_eval.campaign_gateway` (`--allow-loopback-http --observe-shape`),
    reconciles every physical request and token, and proves ZERO LLM calls / tokens during
    every independent held-out oracle replay.
    """
    workload = build_workload()
    assert_disjoint_train_and_holdout(workload)
    final_seed = secrets.token_hex(16)
    final_holdout = build_final_holdout(workload, final_seed)
    audit_workload = _audit_workload(workload,final_holdout)
    assert_disjoint_train_and_holdout(audit_workload)
    final_verdict: dict[str, Any] = {}
    out = state_dir.resolve()
    out.mkdir(mode=0o700, parents=True, exist_ok=True)
    os.chmod(out, 0o700)

    d_bin, cli_bin = _detect_nofy_binaries(nofyd_bin, nofy_bin)
    use_real_host = executor_mode == "nofyd" or (executor_mode == "auto" and d_bin is not None and cli_bin is not None)
    if executor_mode == "nofyd" and (d_bin is None or cli_bin is None):
        raise FileNotFoundError("requested --executor nofyd but nofyd/nofy/nofy-proc-daemon binaries were not found")

    upstream_key = f"offline-upstream-{secrets.token_hex(16)}"
    scrub = SecretScrubber([upstream_key])
    provider = ScriptedHLProvider(upstream_key)
    oracle: IsolatedSubprocessOracle | NativeSandboxOracle = (
        NativeSandboxOracle(REPO_ROOT, d_bin, cli_bin)  # type: ignore[arg-type]
        if use_real_host
        else IsolatedSubprocessOracle()
    )

    prompts_sent: list[str] = []
    feedbacks_sent: list[dict[str, Any]] = []
    probe_sources: list[str] = [build_blinded_probe_program(w) for w in audit_workload["waves"]]
    wave_rows: list[dict[str, Any]] = []
    cleanup: dict[str, Any] = {}
    calibration_report: dict[str, Any] = {}
    executor: LoopbackWorkspaceExecutor | RealNofyHostExecutor | None = None
    failure: str | None = None
    failed_turn: dict[str, Any] | None = None
    gateway_summary: dict[str, Any] = {}

    manifest = {
        "protocol": PROTOCOL_VERSION,
        "mode": "offline",
        "executor": "nofy-isolated-host" if use_real_host else "offline-loopback-confined-executor",
        "oracle_backend": oracle.backend_name,
        "preset_version": main_agent_preset_version(),
        "train_provenance": workload["train_provenance"],
        "hidden_provenance": workload["hidden_provenance"],
            "final_holdout_seed": final_seed,
            "final_holdout_provenance": final_holdout["provenance"],
        "waves": [w["id"] for w in workload["waves"]],
        "paid_requests": 0,
    }
    write_once(out / "manifest.json", manifest)

    try:
        calibration_report = calibrate_oracle(oracle, workload)
        write_once(out / "calibration.json", calibration_report)

        script = build_offline_hl_script()
        waves_by_id = {w["id"]: w for w in workload["waves"]}

        with LocalCampaignGateway(
            out,
            upstream_base_url=provider.base_url,
            upstream_api_key=upstream_key,
            model=OFFLINE_MODEL_NAME,
            request_limit=200,
            allow_loopback_http=True,
            observe_shape=True,
        ) as gateway:
            scrub.register(gateway.token)
            if use_real_host:
                os.environ[LOCAL_GATEWAY_TOKEN_ENV] = gateway.token
                try:
                    executor = RealNofyHostExecutor(
                        gateway,
                        repo_root=REPO_ROOT,
                        nofyd_bin=d_bin,  # type: ignore[arg-type]
                        nofy_bin=cli_bin,  # type: ignore[arg-type]
                        api_key_env=LOCAL_GATEWAY_TOKEN_ENV,
                        scrubber=scrub,
                        keep_state=keep_state,
                    )
                finally:
                    os.environ.pop(LOCAL_GATEWAY_TOKEN_ENV, None)
            else:
                executor = LoopbackWorkspaceExecutor(gateway, keep_state=keep_state)

            staged_train_paths: set[str] = set()
            active_train_files: dict[str, str] = {}

            # Sequence of offline closed-loop turns:
            # 1) wave1-attempt-1 (deliberate bug -> rejected -> blinded feedback)
            # 2) wave1-attempt-2 (records failure replay + fixes v1 -> passes Wave 1)
            # 3) wave2-drift (stages Wave 2 fixtures only now; evolves multi-file v2 -> passes Wave 1 + Wave 2)
            # 4) wave3-consolidate (optional Host restart + simplifies/compresses v3 -> passes Wave 1+2+3)
            turn_plan = [
                ("wave1-attempt-1", "wave1-foundation", False, False),
                ("wave1-attempt-2", "wave1-foundation", True, False),
                ("wave2-drift", "wave2-drift", True, False),
                ("wave3-consolidate", "wave3-consolidate", True, restart_before_wave3),
            ]
            last_feedback: dict[str, Any] | None = None
            wave2_prod_bytes: int | None = None
            prior_session: str | None = None

            for turn_id, wave_id, expected_pass, do_restart in turn_plan:
                wave = waves_by_id[wave_id]
                active_train_files, active_provenance = _stage_wave_train_fixtures(
                    executor.workspace_dir, workload, wave_id, staged_train_paths
                )
                restart_ms = 0
                if do_restart and isinstance(executor, RealNofyHostExecutor):
                    restart_ms = executor.restart_host()

                prompt_text = wave["prompt"]
                if last_feedback is not None and not last_feedback["passed"]:
                    prompt_text += (
                        "\n\nIndependent read-only verifier rejected the preceding snapshot. "
                        "Blinded diagnostic (no hidden inputs or expected outputs): "
                        + canonical_json(last_feedback)
                        + "\nRecord this failure episode in `replays/failure_replays.jsonl`, "
                        "add a regression test in `tests/test_triagekit.py`, and repair the defect."
                    )
                prompts_sent.append(prompt_text)

                provider.arm_turn(turn_id, script[turn_id])
                turn_record = executor.run_turn(turn_id, prompt_text)
                if provider.error is not None or not all(turn_record["checks"].values()):
                    failed_turn = _failed_turn_evidence(turn_record, scrub)
                    write_once(out / f"{turn_id}.failed-turn.json", failed_turn)
                if provider.error is not None:
                    raise RuntimeError(f"scripted provider error in {turn_id}: {provider.error}")
                if not all(turn_record["checks"].values()):
                    raise RuntimeError(f"infrastructure check failed in {turn_id}: {turn_record['checks']}")
                same_session = prior_session is None or prior_session == turn_record["session_id"]
                prior_session = turn_record["session_id"]
                if not same_session:
                    raise RuntimeError(f"session continuity broken on {turn_id}")

                source_check = verify_source_integrity(executor.workspace_dir, active_provenance)
                if not source_check["ok"]:
                    raise RuntimeError(f"immutable train fixtures mutated in {turn_id}: {source_check}")

                candidate_files = snapshot_candidate_workspace(executor.workspace_dir)

                # Zero-Token Compiled Artifact Replay Proof:
                # Snapshot campaign gateway BEFORE and AFTER independent held-out evaluation
                # and assert strictly ZERO new gateway attempts and ZERO LLM tokens!
                gw_before_eval = gateway.summary()
                prior_bytes_arg = wave2_prod_bytes if wave_id == "wave3-consolidate" else None
                verification = oracle.verify(
                    f"offline-{turn_id}",
                    candidate_files=candidate_files,
                    hidden_files=workload["hidden_files"],
                    train_files=active_train_files,
                    wave=wave,
                    prior_wave_bytes=prior_bytes_arg,
                )
                gw_after_eval = gateway.summary()
                heldout_gateway_delta_calls = (
                    gw_after_eval["admitted_attempts"] - gw_before_eval["admitted_attempts"]
                )
                heldout_gateway_delta_tokens = (
                    (gw_after_eval["confirmed_input_tokens"] + gw_after_eval["confirmed_output_tokens"])
                    - (gw_before_eval["confirmed_input_tokens"] + gw_before_eval["confirmed_output_tokens"])
                )
                if heldout_gateway_delta_calls != 0 or heldout_gateway_delta_tokens != 0:
                    raise RuntimeError(
                        f"held-out oracle evaluation consumed LLM tokens on {turn_id}: "
                        f"calls={heldout_gateway_delta_calls}, tokens={heldout_gateway_delta_tokens}"
                    )

                write_once(out / f"{turn_id}.independent.json", scrub.scrub_obj(verification))
                feedback = sanitize_feedback_for_candidate(wave, verification)
                feedbacks_sent.append(feedback)
                last_feedback = feedback

                prod_bytes = verification["actual"]["code_audit"]["production_py_bytes"]
                if wave_id == "wave2-drift" and verification["passed"]:
                    wave2_prod_bytes = prod_bytes

                row = {
                    "turn_id": turn_id,
                    "wave_id": wave_id,
                    "expected_passed": expected_pass,
                    "passed": verification["passed"],
                    "native_complete": verification["native_complete"],
                    "passed_checks": verification["actual"]["passed_checks"],
                    "total_checks": verification["actual"]["total_checks"],
                    "production_py_bytes": prod_bytes,
                    "compression_ratio": verification["actual"]["code_audit"]["compression_ratio"],
                    "source_unchanged": source_check["ok"],
                    "same_session": same_session,
                    "restart_ms": restart_ms,
                    "evolution_model_calls": turn_record["physical_model_calls"],
                    "evolution_tokens": turn_record["tokens"],
                    "attached_command_starts": turn_record["attached_command_starts"],
                    "heldout_llm_calls": heldout_gateway_delta_calls,
                    "heldout_llm_tokens": heldout_gateway_delta_tokens,
                    "verifier_ms": verification["verifier_ms"],
                    "snapshot_sha256": {k: sha256_text(v) for k, v in candidate_files.items()},
                }
                wave_rows.append(row)
                write_once(out / f"{turn_id}.wave.json", row)

                if not verification["native_complete"]:
                    raise RuntimeError(f"independent oracle incomplete on {turn_id}")
                if verification["passed"] != expected_pass:
                    raise RuntimeError(
                        f"unexpected wave verdict on {turn_id}: expected={expected_pass}, "
                        f"got={verification['passed']}, detail={verification['actual']}"
                    )

            final_verdict = _verify_final_holdout(
                oracle,gateway,final_holdout,candidate_files,active_train_files,wave2_prod_bytes)
            write_once(out / "final-blind-retention.json",scrub.scrub_obj(final_verdict))
            gateway_summary = gateway.summary()
    except Exception as exc:  # noqa: BLE001
        failure = scrub.scrub_text(f"{type(exc).__name__}: {exc}")
    finally:
        leakage_audit = _run_truthful_leakage_audit(
            audit_workload,
            prompts_sent=prompts_sent,
            probe_sources=probe_sources,
            workspace_dir=executor.workspace_dir if executor is not None else None,
            active_train_files=active_train_files if "active_train_files" in locals() else {},
            feedbacks_sent=feedbacks_sent,
        )
        if executor is not None:
            cleanup["executor"] = executor.cleanup()
        cleanup["oracle"] = oracle.close()
        provider.close()

    orphans_ok = all(
        c.get("remaining_orphans", 0) == 0 and c.get("zombies", 0) == 0
        for c in cleanup.values()
        if isinstance(c, dict)
    )
    gates = _closure_gate(calibration_report,wave_rows,final_verdict,leakage_audit,cleanup,gateway_summary)
    complete = (
        all(gates.values())
        and failure is None
        and len(wave_rows) == 4
        and all(r["passed"] == r["expected_passed"] and r["heldout_llm_tokens"] == 0 for r in wave_rows)
        and orphans_ok
    )
    summary = {
        "mode": "offline",
        "complete": complete,
        "ok": complete,
        "protocol": PROTOCOL_VERSION,
        "executor": manifest["executor"],
        "oracle_backend": oracle.backend_name,
        "paid_requests": 0,
        "loopback_requests": provider.total_requests,
        "calibration": {
            "calibrated": calibration_report.get("calibrated", False),
            "controls_passed": calibration_report.get("controls_passed", 0),
            "v2_production_bytes": calibration_report.get("v2_production_bytes"),
            "v3_production_bytes": calibration_report.get("v3_production_bytes"),
            "v3_vs_v2_ratio": calibration_report.get("v3_vs_v2_ratio"),
        },
        "rows": wave_rows,
        "final_holdout": final_verdict,
        "closure_gates": gates,
        "leakage_audit": leakage_audit,
        "gateway": gateway_summary,
        "cleanup": cleanup,
        "failure": failure,
        "failed_turn": failed_turn,
        "operator_live_command": format_live_campaign_command(),
    }
    write_once(out / "summary.json", scrub.scrub_obj(summary))
    return summary


def run_live_campaign(
    state_dir: Path,
    *,
    nofyd_bin: Path,
    nofy_bin: Path,
    request_limit: int = 240,
    observer_seconds: int = 480,
    max_attempts_per_wave: int = 2,
    restart_before_wave3: bool = True,
) -> dict[str, Any]:
    """Operator-authorized real-model Workspace-Native HL campaign (NEVER invoked by tests)."""
    missing = [k for k in UPSTREAM_ENV_KEYS if not os.environ.get(k, "").strip()]
    if missing:
        raise RuntimeError(f"missing authorized provider environment variables: {', '.join(missing)}")

    upstream_url = os.environ.pop("NOFY_RSI_LIVE_BASE_URL").strip()
    upstream_key = os.environ.pop("NOFY_RSI_LIVE_API_KEY").strip()
    model = os.environ["NOFY_RSI_LIVE_MODEL"].strip()

    workload = build_workload()
    assert_disjoint_train_and_holdout(workload)
    final_seed = secrets.token_hex(16)
    final_holdout = build_final_holdout(workload, final_seed)
    audit_workload = _audit_workload(workload,final_holdout)
    assert_disjoint_train_and_holdout(audit_workload)
    final_verdict: dict[str, Any] = {}
    out = state_dir.resolve()
    out.mkdir(mode=0o700, parents=True, exist_ok=False)
    os.chmod(out, 0o700)

    scrub = SecretScrubber([upstream_key, upstream_url])
    oracle: NativeSandboxOracle | None = None
    executor: RealNofyHostExecutor | None = None
    cleanup: dict[str, Any] = {}
    rows: list[dict[str, Any]] = []
    prompts_sent: list[str] = []
    feedbacks_sent: list[dict[str, Any]] = []
    probe_sources: list[str] = [build_blinded_probe_program(w) for w in audit_workload["waves"]]
    calibration_report: dict[str, Any] = {}
    # Pre-wave gold-leakage verification (always runs before any live admission)
    leakage_audit: dict[str, Any] = _run_truthful_leakage_audit(
        audit_workload,
        prompts_sent=[w["prompt"] for w in workload["waves"]],
        probe_sources=probe_sources,
        workspace_dir=None,
        active_train_files=workload["train_files"],
        feedbacks_sent=[],
    )
    if not leakage_audit.get("zero_gold_leakage"):
        raise AssertionError(f"pre-flight gold leakage check failed: {leakage_audit}")
    failure: str | None = None
    attribution: dict[str, Any] = {"classification":"harness_or_setup_unattributed"}
    gateway_summary: dict[str, Any] = {}

    write_once(
        out / "manifest.json",
        {
            "protocol": PROTOCOL_VERSION,
            "mode": "live",
            "model": model,
            "preset_version": main_agent_preset_version(),
            "request_limit": request_limit,
            "observer_seconds": observer_seconds,
            "max_attempts_per_wave": max_attempts_per_wave,
            "restart_before_wave3": restart_before_wave3,
            "train_provenance": workload["train_provenance"],
            "wave_train_schedule": workload["wave_train_schedule"],
            "hidden_provenance": workload["hidden_provenance"],
            "final_holdout_seed": final_seed,
            "final_holdout_provenance": final_holdout["provenance"],
            "waves": [w["id"] for w in workload["waves"]],
        },
    )

    try:
        oracle = NativeSandboxOracle(REPO_ROOT, nofyd_bin, nofy_bin)
        calibration_report = calibrate_oracle(oracle, workload)
        write_once(out / "calibration.json", calibration_report)
        print(
            canonical_json(
                {
                    "phase": "calibration",
                    "calibrated": calibration_report["calibrated"],
                    "controls_passed": calibration_report["controls_passed"],
                    "v2_production_bytes": calibration_report["v2_production_bytes"],
                    "v3_production_bytes": calibration_report["v3_production_bytes"],
                }
            ),
            flush=True,
        )
        with LocalCampaignGateway(
            out,
            upstream_base_url=upstream_url,
            upstream_api_key=upstream_key,
            model=model,
            request_limit=request_limit,
            allow_loopback_http=False,
            observe_shape=True,
        ) as gateway:
            scrub.register(gateway.token)
            try:
                os.environ[LOCAL_GATEWAY_TOKEN_ENV] = gateway.token
                try:
                    executor = RealNofyHostExecutor(
                        gateway,
                        repo_root=REPO_ROOT,
                        nofyd_bin=nofyd_bin,
                        nofy_bin=nofy_bin,
                        api_key_env=LOCAL_GATEWAY_TOKEN_ENV,
                        scrubber=scrub,
                        observer_seconds=observer_seconds,
                        keep_state=True,
                        settings_overrides={
                            "max_concurrency": 4,
                            "reasoning_effort": None,
                            "max_output_tokens": 32768,
                        },
                    )
                finally:
                    os.environ.pop(LOCAL_GATEWAY_TOKEN_ENV, None)

                write_once(
                    out / "host.json",
                    {
                        "state_dir": str(executor.manager.state_dir),
                        "workspace": str(executor.workspace_dir),
                        "release": executor.dep["release"],
                        "preset_version": main_agent_preset_version(),
                    },
                )
                staged_train_paths: set[str] = set()
                active_train_files: dict[str, str] = {}
                wave2_prod_bytes: int | None = None
                prior_session: str | None = None
                for wave_idx, wave in enumerate(workload["waves"], 1):
                    active_train_files, active_provenance = _stage_wave_train_fixtures(
                        executor.workspace_dir, workload, wave["id"], staged_train_paths
                    )
                    restart_ms = 0
                    if restart_before_wave3 and wave_idx == 3:
                        restart_ms = executor.restart_host()
                    last_fb: dict[str, Any] | None = None
                    for attempt in range(1, max_attempts_per_wave + 1):
                        turn_id = f"{wave['id']}-attempt-{attempt}"
                        prompt_text = wave["prompt"]
                        if last_fb is not None:
                            prompt_text += (
                                "\n\nPreceding independent read-only verifier rejected the snapshot. "
                                "Blinded diagnostic: " + canonical_json(last_fb)
                                + "\nLog this episode in `replays/failure_replays.jsonl`, add a regression test, and repair."
                            )
                        prompts_sent.append(prompt_text)
                        rec = executor.run_turn(turn_id, prompt_text)
                        same_session = prior_session is None or prior_session == rec["session_id"]
                        prior_session = rec["session_id"]
                        write_once(
                            out / f"{turn_id}.turn.json",
                            scrub.scrub_obj(
                                {
                                    "turn_id": turn_id,
                                    "wave_id": wave["id"],
                                    "run_id": rec.get("run_id"),
                                    "session_id": rec.get("session_id"),
                                    "same_session": same_session,
                                    "checks": rec["checks"],
                                    "attribution": rec["attribution"],
                                    "terminal_observation": rec["terminal_observation"],
                                    "provider_attempts": rec["provider_attempts"],
                                    "first_tool_call_observed": rec["first_tool_call_observed"],
                                    "candidate_snapshot_at_turn_receipt": False,
                                    "physical_model_calls": rec["physical_model_calls"],
                                    "tool_calls": rec["tool_calls"],
                                    "attached_command_starts": rec["attached_command_starts"],
                                    "tokens": rec["tokens"],
                                    "input_tokens": rec["input_tokens"],
                                    "output_tokens": rec["output_tokens"],
                                    "human_gates": rec.get("human_gates", 0),
                                    "approval_pauses": rec.get("approval_pauses", 0),
                                    "tool_errors": rec.get("tool_errors", 0),
                                    "wall_ms": rec["wall_ms"],
                                    "gateway_before": rec["gateway_before"],
                                    "gateway_after": rec["gateway_after"],
                                }
                            ),
                        )
                        attribution = rec["attribution"]
                        if not same_session:
                            attribution = {**attribution,"classification":"session_continuity_mismatch"}
                        if not all(rec["checks"].values()) or not same_session:
                            raise RuntimeError(f"turn not eligible for artifact scoring: {turn_id}: {attribution['classification']}")
                        attribution = {"classification":"artifact_evaluation_unattributed"}
                        src_ok = verify_source_integrity(executor.workspace_dir, active_provenance)
                        if not src_ok["ok"]:
                            raise RuntimeError(f"immutable train fixtures modified on {turn_id}: {src_ok}")
                        cand = snapshot_candidate_workspace(executor.workspace_dir)
                        write_once(out / f"{turn_id}.candidate.json", {
                            "snapshot_sha256": {k:sha256_text(v) for k,v in cand.items()},
                            "candidate_snapshot_admitted":True})
                        gw_before = gateway.summary()
                        ver = oracle.verify(
                            f"live-{turn_id}",
                            candidate_files=cand,
                            hidden_files=workload["hidden_files"],
                            train_files=active_train_files,
                            wave=wave,
                            prior_wave_bytes=wave2_prod_bytes if wave["id"] == "wave3-consolidate" else None,
                        )
                        gw_after = gateway.summary()
                        delta_calls = gw_after["admitted_attempts"] - gw_before["admitted_attempts"]
                        delta_tokens = (
                            (gw_after["confirmed_input_tokens"] + gw_after["confirmed_output_tokens"])
                            - (gw_before["confirmed_input_tokens"] + gw_before["confirmed_output_tokens"])
                        )
                        write_once(out / f"{turn_id}.independent.json", scrub.scrub_obj(ver))
                        if delta_calls != 0 or delta_tokens != 0:
                            attribution = {"classification":"oracle_model_use_violation"}
                            raise RuntimeError("zero-model-use artifact oracle contract violated")
                        feedback = sanitize_feedback_for_candidate(wave, ver)
                        feedbacks_sent.append(feedback)
                        prod_bytes = ver["actual"]["code_audit"]["production_py_bytes"]
                        row = {
                            "turn_id": turn_id,
                            "wave_id": wave["id"],
                            "passed": ver["passed"],
                            "native_complete": ver["native_complete"],
                            "passed_checks": ver["actual"]["passed_checks"],
                            "total_checks": ver["actual"]["total_checks"],
                            "failed_categories": ver["actual"]["failed_categories"],
                            "self_tests_ok": ver["actual"]["self_tests_ok"],
                            "production_py_bytes": prod_bytes,
                            "compression_ratio": ver["actual"]["code_audit"]["compression_ratio"],
                            "code_hygiene_ok": ver["actual"]["code_audit"]["ok"],
                            "code_hygiene_issues": ver["actual"]["code_audit"]["reasons"],
                            "artifact_issues": ver["actual"]["artifact_audit"]["issues"],
                            "source_unchanged": src_ok["ok"],
                            "same_session": same_session,
                            "restart_ms": restart_ms if attempt == 1 else 0,
                            "evolution_model_calls": rec["physical_model_calls"],
                            "evolution_tokens": rec["tokens"],
                            "input_tokens": rec["input_tokens"],
                            "output_tokens": rec["output_tokens"],
                            "tool_calls": rec["tool_calls"],
                            "attached_command_starts": rec["attached_command_starts"],
                            "approval_pauses": rec.get("approval_pauses", 0),
                            "human_gates": rec.get("human_gates", 0),
                            "tool_errors": rec.get("tool_errors", 0),
                            "model_wall_ms": rec["wall_ms"],
                            "heldout_llm_calls": delta_calls,
                            "heldout_llm_tokens": delta_tokens,
                            "verifier_ms": ver["verifier_ms"],
                            "snapshot_sha256": {k: sha256_text(v) for k, v in cand.items()},
                        }
                        rows.append(row)
                        write_once(out / f"{turn_id}.wave.json", row)
                        print(
                            canonical_json({k: v for k, v in row.items() if k != "snapshot_sha256"}),
                            flush=True,
                        )
                        if not ver["native_complete"]:
                            attribution = {"classification":"oracle_incomplete"}
                            raise RuntimeError(f"independent native sandbox verifier incomplete on {turn_id}")
                        if wave["id"] == "wave2-drift" and prod_bytes > 0 and ver["passed"]:
                            wave2_prod_bytes = prod_bytes
                        if ver["passed"]:
                            break
                        last_fb = feedback
                    if not rows or rows[-1]["wave_id"] != wave["id"] or not rows[-1]["passed"]:
                        attribution = {"classification":"candidate_quality_gate_failed"}
                        raise RuntimeError(f"development wave failed: {wave['id']}")
                final_verdict = _verify_final_holdout(
                    oracle,gateway,final_holdout,cand,active_train_files,wave2_prod_bytes)
                write_once(out / "final-blind-retention.json",scrub.scrub_obj(final_verdict))
                attribution = {"classification": "final_blind_passed" if final_verdict["passed"] else "final_blind_rejected"}
            finally:
                try:
                    gateway_summary = gateway.summary()
                except Exception:  # noqa: BLE001
                    pass
    except Exception as exc:  # noqa: BLE001
        failure = scrub.scrub_text(f"{type(exc).__name__}: {exc}")
    finally:
        # Always run truthful gold-leakage audit before cleanup (even on early abort)
        leakage_audit = _run_truthful_leakage_audit(
            audit_workload,
            prompts_sent=prompts_sent,
            probe_sources=probe_sources,
            workspace_dir=executor.workspace_dir if executor is not None else None,
            active_train_files=active_train_files if "active_train_files" in locals() else {},
            feedbacks_sent=feedbacks_sent,
        )
        uncertain = not gateway_summary or attribution.get("observer_timeout") is True or any(
            (gateway_summary.get("states") or {}).get(k, 0)
            for k in ("unknown", "usage_unknown", "admitted")
        )
        if executor is not None:
            cleanup["executor"] = (
                executor.manager.retain_unresolved() if uncertain else executor.cleanup()
            )
        if oracle is not None:
            cleanup["oracle"] = oracle.close()

    final_by_wave = {r["wave_id"]: r["passed"] for r in rows}
    gates = _closure_gate(calibration_report,rows,final_verdict,leakage_audit,cleanup,gateway_summary)
    ok = failure is None and all(gates.values()) and all(final_by_wave.get(w["id"]) is True for w in workload["waves"])
    summary = {
        "mode": "live",
        "ok": ok,
        "complete": failure is None and bool(final_verdict) and final_verdict.get("native_complete") is True,
        "attribution": attribution,
        "closure_gates": gates,
        "final_holdout": final_verdict,
        "protocol": PROTOCOL_VERSION,
        "model": model,
        "preset_version": main_agent_preset_version(),
        "calibration": {
            "calibrated": calibration_report.get("calibrated", False),
            "controls_passed": calibration_report.get("controls_passed", 0),
            "v2_production_bytes": calibration_report.get("v2_production_bytes"),
            "v3_production_bytes": calibration_report.get("v3_production_bytes"),
            "v3_vs_v2_ratio": calibration_report.get("v3_vs_v2_ratio"),
        },
        "rows": rows,
        "leakage_audit": leakage_audit,
        "gateway": gateway_summary,
        "cleanup": cleanup,
        "failure": failure,
    }
    write_once(out / "summary.json", scrub.scrub_obj(summary))
    return summary
