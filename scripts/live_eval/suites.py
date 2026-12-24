"""Real end-to-end Live-LLM execution drivers for all 8 Nofy evaluation dimensions (S1-S8).

Every case drives real `nofyd` HTTP, `eval.run`, `gate.promote`, `nofy` CLI, `nofy mcp` stdio,
`nofy-proc-daemon` Linux sandboxes/PTYs, and the configured live OpenAI-compatible LLM.
Zero mocks, zero hardcoded `True` assertions, and full JSONL trace persistence.
"""
from __future__ import annotations

from dataclasses import dataclass
import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
from pathlib import Path
import re
import shutil
import struct
import subprocess
import threading
import time
from typing import Any
import urllib.parse
import uuid

from . import DIAGNOSIS_MAX_BYTES
from .client import NofyCliClient, NofyHttpClient, NofyMcpClient
from .daemon import DEFAULT_API_KEY_REF, NofyDaemonManager
from .main_agent import DEFAULT_PROCESS_ENV, build_main_agent_settings, deploy_main_agent_project, normalize_base_url
from .report import build_suite_summary, write_trace_jsonl
from .security import SecretScrubber
from .telemetry import (
    CaseTelemetry,
    analyze_event_trace,
    TOKEN_FIELDS,
    case_evidence_matches,
    measured_run_stats,
    verifier_executed,
)

DEFAULT_OMNI_ALLOWED_TOOLS: list[str] = [
    "task",
    "agent_messages",
    "ask_user",
    "workflow_execute",
    "workflow_agent",
    "assemble",
    "read_file",
    "write_file",
    "edit_file",
    "make_directory",
    "list_files",
    "search_files",
    "run_command",
    "nofy_schema",
    "nofy_run_list",
    "nofy_run_inspect",
    "nofy_run_start",
    "nofy_run_wait",
    "nofy_run_input",
    "nofy_run_control",
    "nofy_package_list",
    "nofy_package_init",
]

DEFAULT_KERNEL_SDK_OPS: list[str] = [
    "schema",
    "run.list",
    "run.inspect",
    "run.start",
    "run.wait",
    "run.input",
    "run.control",
    "package.list",
    "package.init",
]


def deterministic_eval_run_id(eval_id: str, arm: str, case_id: str, attempt: int = 0) -> str:
    """Mirror `nofy-agent-eval::engine::deterministic_case_run_id_attempt` exactly."""
    parts = [eval_id, arm, case_id] if attempt == 0 else [eval_id, arm, case_id, str(attempt)]
    hasher = hashlib.sha256()
    for part in parts:
        raw = part.encode("utf-8")
        hasher.update(struct.pack("<Q", len(raw)))
        hasher.update(raw)
    return f"eval-{arm}-{hasher.hexdigest()[:24]}"


@dataclass
class LiveEvalContext:
    repo_root: Path
    out_dir: Path
    daemon: NofyDaemonManager
    client: NofyHttpClient
    scrubber: SecretScrubber
    base_url: str
    model: str
    has_api_key: bool
    api_key_ref: str
    allow_private: bool
    concurrency: int
    case_timeout_override: float | None = None

    def make_cli(self) -> NofyCliClient:
        assert self.daemon.url is not None
        assert self.daemon.empty_cli_config is not None
        return NofyCliClient(
            nofy_bin=self.daemon.nofy_bin,
            endpoint=self.daemon.url,
            token=self.daemon.token,
            empty_config=self.daemon.empty_cli_config,
            scrubber=self.scrubber,
        )

    def make_mcp(self, toolset: str) -> NofyMcpClient:
        assert self.daemon.url is not None
        assert self.daemon.empty_cli_config is not None
        return NofyMcpClient(
            nofy_bin=self.daemon.nofy_bin,
            endpoint=self.daemon.url,
            token=self.daemon.token,
            empty_config=self.daemon.empty_cli_config,
            toolset=toolset,
            scrubber=self.scrubber,
        )

    def ws_dir(self) -> Path:
        ws = self.daemon.omni_ws_dir or self.daemon.eval_ws_dir
        assert ws is not None
        return ws

    def daemon_tmp_dir(self) -> Path:
        assert self.daemon.daemon_tmp_dir is not None
        return self.daemon.daemon_tmp_dir

    def timeout_for(self, default_sec: float) -> float:
        if self.case_timeout_override is not None:
            return float(self.case_timeout_override)
        return default_sec


def _load_json(path: Path) -> dict[str, Any]:
    return json.loads(path.read_text(encoding="utf-8"))


def _run_local_unittest(cwd: Path, pattern: str = "test_*.py") -> tuple[bool, str, int]:
    t0 = time.monotonic()
    proc = subprocess.run(
        [
            "/usr/bin/python3",
            "-B",
            "-I",
            "-m",
            "unittest",
            "discover",
            "-s",
            "tests",
            "-p",
            pattern,
            "-t",
            ".",
            "-v",
        ],
        cwd=str(cwd),
        capture_output=True,
        text=True,
        timeout=30.0,
        check=False,
    )
    elapsed_ms = int((time.monotonic() - t0) * 1000)
    output = (proc.stdout + "\n" + proc.stderr).strip()
    count = re.search(r"^Ran (\d+) tests? in ", proc.stderr, re.MULTILINE)
    passed = len(re.findall(r" \.\.\. ok$", proc.stderr, re.MULTILINE))
    fixture = Path(__file__).resolve().parents[2] / "benchmarks/live/fixtures/s3-l2-long-horizon/tests" / pattern
    intact = not fixture.is_file() or ((cwd / "tests" / pattern).is_file()
                                      and (cwd / "tests" / pattern).read_bytes() == fixture.read_bytes())
    return proc.returncode == 0 and count is not None and int(count[1]) == passed > 0 and intact, output[-1200:], elapsed_ms


def _extract_outcome_output(result_body: dict[str, Any]) -> str:
    outcome = result_body.get("outcome")
    if isinstance(outcome, dict):
        out = outcome.get("output")
        if isinstance(out, str):
            return out
    return ""


def _last_line_equals(output: str, expected: str) -> bool:
    return output.strip().splitlines()[-1:] == [expected]


def _tool_receipts(events, run_id, name):
    calls = {}
    for envelope in events:
        if (envelope.get("scope") or {}).get("run_id") != run_id:
            continue
        event = envelope.get("event") or {}
        call = event.get("call") or {}
        if event.get("type") == "tool_started" and call.get("name") == name:
            calls[call["id"]] = call.get("arguments") or {}
        if event.get("type") == "tool_completed" and event.get("call_id") in calls:
            args = calls.pop(event["call_id"])
            if event.get("is_error") is False and isinstance(event.get("result"), dict):
                result = event["result"]
                if "tool_id" in result or "model_output" in result:
                    if result.get("tool_id") != name or not isinstance(result.get("value"), dict):
                        continue
                    result = result["value"]
                yield args, result


def _message_result(body):
    if isinstance(body, str):
        try:
            body = json.loads(body)
        except ValueError:
            return None
    return body.get("result") if isinstance(body, dict) else None


def _worker_exchange(parent_events, child_events, parent_id, child_id):
    sent = any(args.get("action") == "send" and receipt.get("message_id") == "bg-worker-report"
               and receipt.get("sender") == child_id and receipt.get("to") == "*"
               and _message_result(receipt.get("body")) == 391
               for args, receipt in _tool_receipts(child_events, child_id, "agent_messages"))
    inspected = any(args.get("run_id") == child_id and args.get("view") == "result"
                    and receipt.get("run_id", child_id) == child_id and receipt.get("status", "completed") == "completed"
                    and _extract_outcome_output(receipt).strip() == "391"
                    for args, receipt in _tool_receipts(parent_events, parent_id, "nofy_run_inspect"))
    spawned = any(args.get("scope") == "background" and args.get("program") == "bg-worker"
                  and receipt.get("run_id") == child_id and receipt.get("parent_work_id", parent_id) == parent_id
                  and receipt.get("program", "bg-worker") == "bg-worker" and receipt.get("scope", "background") == "background"
                  for args, receipt in _tool_receipts(parent_events, parent_id, "nofy_run_start"))
    return spawned and sent and inspected


def _run_stats(ctx: LiveEvalContext, run_id: str, events: list[dict]) -> dict:
    return measured_run_stats(ctx.client, run_id, events)


def _merge_eval_evidence(ctx, case, request, diagnosis, *, gate_id=None):
    rows = ctx.client.eval_case_results(request["eval_id"], gate_id=gate_id)
    summary = diagnosis.get("ab_summary") or {}
    specs = request["cases"]
    case.add_assertion("complete_case_results", case_evidence_matches(rows, specs, summary),
                       "all persisted cases", list(rows))
    totals = dict.fromkeys(TOKEN_FIELDS, 0)
    verifier_receipts = []
    for spec in specs:
        row = rows.get(spec["id"], {})
        if spec.get("verifier"):
            verifier_receipts.append(verifier_executed(row))
        if not row:
            continue
        run_id = row["run_id"]
        events = ctx.client.collect_run_events(run_id)
        stats = _run_stats(ctx, run_id, events)
        for envelope in events:
            event = envelope.get("event", {})
            if event.get("type") == "tool_completed" and event.get("is_error"):
                case.notes.append(f"{spec['id']} {event.get('call_id')}: " +
                                  ctx.scrubber.scrub_text(str(event.get("result")))[:400])
        _merge_trace_stats_into_case(case, stats, fallback_wall_ms=0)
        for key in totals:
            totals[key] += stats[key]
        case.add_assertion("case_token_receipt_" + spec["id"],
                           all(row["metrics"].get(k) == stats[k] for k in totals),
                           "case metrics match events", row["metrics"])
    case.add_assertion("suite_token_receipt", all(summary.get("candidate_metrics", {}).get(k) == v
                       for k, v in totals.items()), "all case events match summary", totals)
    if verifier_receipts:
        case.sandbox_verified = case.sandbox_verified is not False and all(verifier_receipts)
        case.add_assertion("verifiers_executed", case.sandbox_verified, "one receipt per verifier", verifier_receipts)
    return rows


def _merge_trace_stats_into_case(
    case: CaseTelemetry,
    stats: dict[str, Any],
    *,
    fallback_wall_ms: int,
) -> None:
    case.wall_ms = max(case.wall_ms, fallback_wall_ms)
    if case.first_token_or_turn_ms is None:
        case.first_token_or_turn_ms = stats.get("first_token_or_turn_ms")
    case.confirmed_input_tokens += int(stats.get("confirmed_input_tokens", 0))
    case.confirmed_output_tokens += int(stats.get("confirmed_output_tokens", 0))
    case.total_confirmed_tokens = case.confirmed_input_tokens + case.confirmed_output_tokens
    error = stats["budget_accounting_error"]
    if stats.get("budget_reconciliation"):
        case.budget_reconciliations.append(stats["budget_reconciliation"])
    if error is None:
        case.budget_evidence_missing = True
        case.add_assertion("budget_ledger_available", False, "settled ledger and complete events", "missing")
    case.budget_accounting_error = None if case.budget_evidence_missing else (case.budget_accounting_error or 0) + error
    case.steps += int(stats.get("steps", 0))
    case.tool_calls += int(stats.get("tool_calls", 0))
    case.tool_errors += int(stats.get("tool_errors", 0))
    case.malformed_tool_calls += int(stats.get("malformed_tool_calls", 0))
    case.schema_errors += int(stats.get("schema_errors", 0))
    for name, cnt in (stats.get("tool_call_counts") or {}).items():
        case.tool_call_counts[name] = case.tool_call_counts.get(name, 0) + int(cnt)
    for name, cnt in (stats.get("tool_error_counts") or {}).items():
        case.tool_error_counts[name] = case.tool_error_counts.get(name, 0) + int(cnt)


_LEGACY_TMP_PREFIX_RE = re.compile(r"(?:^|/)\.tmp[A-Za-z0-9]{4,}(?:/|$)")
_WORKSPACE_PATH_TOOLS = frozenset(
    {
        "read_file",
        "write_file",
        "edit_file",
        "make_directory",
        "list_files",
        "search_files",
        "run_command",
    }
)


def _inspect_release_bundle_document(client: NofyHttpClient, release: str) -> dict[str, Any]:
    """Return the compiled SystemDocument dict from `release.inspect(view='bundle')`."""
    insp = client.expect_ok(
        client.release_inspect(release, view="bundle"),
        f"release.inspect({release[:12]}, bundle)",
    )
    doc = insp.get("document") if isinstance(insp.get("document"), dict) else insp
    return doc if isinstance(doc, dict) else {}


def _verify_omni_unmodified_policy_floor(client: NofyHttpClient, release: str) -> tuple[bool, str]:
    """Verify a deployed release retains unmodified `presets/main-agent` PolicyFloor including `effect-approval`."""
    doc = _inspect_release_bundle_document(client, release)
    req_policies = doc.get("required_policies") or []
    req_ids = [
        str(ref.get("id") or "")
        for ref in req_policies
        if isinstance(ref, dict) and ref.get("id")
    ]
    has_floor = "guardrails.floor" in req_ids
    has_effect_req = "effect-approval" in req_ids

    effect_tools: list[str] = []
    effect_factory = ""
    for mod in doc.get("modules") or []:
        if not isinstance(mod, dict):
            continue
        ref = mod.get("reference")
        if isinstance(ref, dict) and str(ref.get("id") or "") == "effect-approval":
            effect_factory = str(mod.get("factory") or "")
            cfg = mod.get("config") or {}
            if isinstance(cfg, dict) and isinstance(cfg.get("tools"), list):
                effect_tools = [str(t) for t in cfg["tools"]]
            break

    expected_tools = {"write_file", "edit_file", "make_directory", "run_command"}
    tools_ok = expected_tools.issubset(set(effect_tools))
    ok = has_floor and has_effect_req and effect_factory == "policy.on_tools" and tools_ok
    detail = (
        f"required_policies={req_ids}, effect_factory={effect_factory}, "
        f"effect_tools={effect_tools}"
    )
    return ok, detail


def _verify_omni_default_model_retry(
    client: NofyHttpClient,
    release: str,
) -> tuple[bool, dict[str, Any] | None]:
    """Verify deployed `presets/main-agent` compiled `guardrails.quota` carries default bounded retry policy."""
    doc = _inspect_release_bundle_document(client, release)
    retry_cfg: dict[str, Any] | None = None
    for mod in doc.get("modules") or []:
        if not isinstance(mod, dict):
            continue
        ref = mod.get("reference")
        if (
            isinstance(ref, dict)
            and str(ref.get("id") or "") == "guardrails.quota"
            and str(mod.get("factory") or "") == "governance.budget"
        ):
            cfg = mod.get("config") or {}
            if isinstance(cfg, dict) and isinstance(cfg.get("retry"), dict):
                retry_cfg = dict(cfg["retry"])
            break
    expected = {"max_attempts": 3, "base_delay_ms": 500, "max_delay_ms": 10000}
    return retry_cfg == expected, retry_cfg


def _find_legacy_tmp_prefix_tool_paths(events: list[dict[str, Any]]) -> list[tuple[str, str]]:
    """Return any `(tool_name, path_or_cwd)` calls that used legacy `.tmpXXXXXX/` workaround prefixes."""
    hits: list[tuple[str, str]] = []
    for env in events:
        if not isinstance(env, dict):
            continue
        ev = env.get("event")
        if not isinstance(ev, dict) or ev.get("type") != "tool_started":
            continue
        call = ev.get("call")
        if not isinstance(call, dict):
            continue
        name = str(call.get("name") or "")
        if name not in _WORKSPACE_PATH_TOOLS:
            continue
        args = call.get("arguments")
        if not isinstance(args, dict):
            continue
        for key in ("path", "cwd"):
            val = args.get(key)
            if isinstance(val, str) and _LEGACY_TMP_PREFIX_RE.search(val):
                hits.append((name, val))
    return hits


def _contains_response_transport(obj: Any) -> bool:
    try:
        blob = json.dumps(obj, ensure_ascii=False).lower()
    except TypeError:
        blob = str(obj).lower()
    return "response_transport" in blob


def _execute_eval_suite(
    ctx: LiveEvalContext,
    *,
    suite_id: str,
    eval_path: Path,
    system_name: str,
    candidate_release: str,
    baseline_release: str | None = None,
    change_policy_override: dict[str, Any] | None = None,
    suite_data_override: dict[str, Any] | None = None,
    approval_policy: str | None = None,
    case_ids_filter: list[str] | None = None,
    use_baseline_cache_override: bool | None = None,
    expect_rejected_tamper: bool = False,
    expected_tamper_paths: list[str] | None = None,
    expect_pycache_hint: bool = False,
    expect_fail_on_pause: bool = False,
    timeout_sec: float = 360.0,
) -> tuple[dict[str, Any], int, list[CaseTelemetry]]:
    """Submit a `nofy.eval/v1` suite to live nofyd, collect per-case traces, and score hard assertions."""
    suite_data = dict(suite_data_override) if suite_data_override is not None else _load_json(eval_path)
    eval_id = f"live-{suite_id.lower()}-{eval_path.stem}-{uuid.uuid4().hex[:8]}"
    payload = dict(suite_data)
    payload["eval_id"] = eval_id
    payload["system"] = system_name
    payload["candidate_release"] = candidate_release
    if baseline_release is not None:
        payload["baseline_release"] = baseline_release
    else:
        payload.pop("baseline_release", None)
    if change_policy_override is not None:
        payload["change_policy"] = change_policy_override
    if approval_policy is not None:
        payload["approval_policy"] = approval_policy
    if use_baseline_cache_override is not None:
        payload["use_baseline_cache"] = bool(use_baseline_cache_override)
    if case_ids_filter is not None:
        wanted = set(case_ids_filter)
        payload["cases"] = [
            c for c in (payload.get("cases") or []) if isinstance(c, dict) and str(c.get("id")) in wanted
        ]

    cases_spec = payload.get("cases") or []
    has_workspace_cases = any(isinstance(c, dict) and c.get("workspace") is not None for c in cases_spec)
    ws_entries_before = sorted(p.name for p in ctx.ws_dir().iterdir()) if has_workspace_cases else []

    t0 = time.monotonic()
    submit_resp = ctx.client.eval_run(payload)
    if submit_resp.status not in (200, 202):
        wall_ms = int((time.monotonic() - t0) * 1000)
        err_case = CaseTelemetry(
            suite_id=suite_id,
            case_id=f"{eval_path.stem}-submit-error",
            title=f"eval.run submit ({eval_path.name})",
            status=f"http_{submit_resp.status}",
            verdict="error",
            wall_ms=wall_ms,
            notes=[f"POST /api/v1/evals failed ({submit_resp.status}): {submit_resp.body}"],
        )
        err_case.add_assertion(
            "eval_submit_accepted",
            False,
            "HTTP 200/202",
            f"HTTP {submit_resp.status}",
            str(submit_resp.body)[:240],
        )
        err_case.trace_path = write_trace_jsonl(
            ctx.out_dir,
            suite_id,
            err_case.case_id,
            [{"type": "eval_submit_error", "status": submit_resp.status, "body": submit_resp.body}],
            scrubber=ctx.scrubber,
        )
        err_case.finalize()
        return {}, 0, [err_case]

    poll_resp, timed_out = ctx.client.eval_poll_until_terminal(
        eval_id, timeout_sec=ctx.timeout_for(timeout_sec)
    )
    total_wall_ms = int((time.monotonic() - t0) * 1000)
    diag = poll_resp.body if isinstance(poll_resp.body, dict) else {}
    diag_bytes = len(poll_resp.raw)
    verdict = str(diag.get("verdict") or ("timeout" if timed_out else "error"))
    results = ctx.client.eval_case_results(eval_id)
    evidence_complete = case_evidence_matches(results, cases_spec, diag.get("ab_summary") or {})

    ws_entries_after = sorted(p.name for p in ctx.ws_dir().iterdir()) if has_workspace_cases else []
    iso_ok, iso_detail = (
        ctx.daemon.verify_tmpdir_isolated_from_workspace()
        if has_workspace_cases
        else (True, "")
    )

    failed_by_id: dict[str, dict[str, Any]] = {}
    for fc in diag.get("failed_cases") or []:
        if isinstance(fc, dict) and fc.get("case_id"):
            failed_by_id[str(fc["case_id"])] = fc

    ab = diag.get("ab_summary") or {}
    case_records: list[CaseTelemetry] = []
    for idx, cspec in enumerate(cases_spec):
        cid = str(cspec.get("id", f"case-{idx}"))
        fc = failed_by_id.get(cid)
        row = results.get(cid, {})
        run_id = row.get("run_id")
        events = ctx.client.collect_run_events(run_id) if run_id else []
        stats = _run_stats(ctx, run_id, events) if run_id else analyze_event_trace([])
        run_result = ctx.client.run_inspect(run_id, view="result").body if run_id else {}
        case_status = str(run_result.get("status") or row.get("status") or "unknown")
        needs_verifier = bool(cspec.get("verifier")) and not expect_rejected_tamper
        sandbox_ok = verifier_executed(row) if needs_verifier else None
        metrics = row.get("metrics") or {}
        consistent = all(metrics.get(k) == stats[k] for k in (
            "confirmed_input_tokens", "confirmed_output_tokens", "total_confirmed_tokens"
        ))
        case_wall = int(stats.get("event_wall_ms") or 0)
        if case_wall <= 0:
            case_wall = total_wall_ms // max(1, len(cases_spec))

        case_diag = {"failed_cases": [fc] if isinstance(fc, dict) else []}
        rec = CaseTelemetry(
            suite_id=suite_id,
            case_id=cid,
            business_passed=row.get("business_passed"),
            tool_contract_passed=row.get("tool_contract_passed"),
            title=f"{suite_id} eval case `{cid}`",
            status=case_status,
            verdict=verdict,
            wall_ms=case_wall,
            first_token_or_turn_ms=stats.get("first_token_or_turn_ms"),
            confirmed_input_tokens=int(stats["confirmed_input_tokens"]),
            confirmed_output_tokens=int(stats["confirmed_output_tokens"]),
            total_confirmed_tokens=int(stats["total_confirmed_tokens"]),
            budget_accounting_error=stats["budget_accounting_error"],
            budget_evidence_missing=stats["budget_accounting_error"] is None,
            steps=int(stats["steps"]),
            tool_calls=int(stats["tool_calls"]),
            tool_call_counts=dict(stats["tool_call_counts"]),
            tool_errors=int(stats["tool_errors"]),
            tool_error_counts=dict(stats["tool_error_counts"]),
            malformed_tool_calls=int(stats["malformed_tool_calls"]),
            schema_errors=int(stats["schema_errors"]),
            diagnosis_bytes=diag_bytes,
            sandbox_verified=sandbox_ok,
            diagnosis=case_diag,
        )

        rec.add_assertion("persisted_case_result", bool(row), cid, row.get("case_id"))
        if stats.get("budget_reconciliation"):
            rec.budget_reconciliations.append(stats["budget_reconciliation"])
        if expect_fail_on_pause or expect_rejected_tamper:
            rec.add_assertion("complete_case_results", evidence_complete, "all persisted cases", len(results))
        rec.add_assertion("trace_matches_case_metrics", consistent, str(metrics),
                          str((stats["confirmed_input_tokens"], stats["confirmed_output_tokens"])))
        if expect_fail_on_pause or expect_rejected_tamper:
            rec.add_assertion("eval_not_timed_out", not timed_out, "False", str(timed_out))
            rec.add_assertion("diagnosis_within_8192_bytes", 0 < diag_bytes <= DIAGNOSIS_MAX_BYTES,
                              f"<= {DIAGNOSIS_MAX_BYTES}", diag_bytes)
        if needs_verifier:
            rec.add_assertion("sandbox_verified", sandbox_ok is True, "sandbox execution receipt", sandbox_ok)
        rec.add_assertion(
            "budget_accounting_error_zero",
            rec.budget_accounting_error == 0,
            "0",
            f"ledger/event difference={rec.budget_accounting_error}",
        )

        if isinstance(cspec, dict) and cspec.get("workspace") is not None:
            legacy_tmp_paths = _find_legacy_tmp_prefix_tool_paths(events)
            rec.add_assertion(
                "native_workspace_rebind_isolated_tmpdir",
                iso_ok and (ws_entries_after == ws_entries_before) and (not legacy_tmp_paths),
                "daemon_tmp != omni_ws, omni_ws untouched, 0 legacy .tmpXXXXXX tool paths",
                f"iso_ok={iso_ok}, ws_unchanged={ws_entries_after == ws_entries_before}, legacy_tmp_paths={legacy_tmp_paths}",
                iso_detail,
            )

        recovery_snapshot: dict[str, Any] | None = None
        if expect_fail_on_pause:
            diffs = (fc.get("assertion_diffs") or []) if isinstance(fc, dict) else []
            hints = [str(h) for h in ((fc.get("actionable_hints") or []) if isinstance(fc, dict) else [])]
            has_paused_diff = any(
                isinstance(d, dict) and d.get("kind") == "status" and d.get("actual") == "paused"
                for d in diffs
            )
            has_fop_hint = any("fail_on_pause" in h for h in hints)
            recovery_snapshot = ctx.client.run_inspect(run_id, view="recovery").body
            pending_aprs = recovery_snapshot.get("approvals") or []
            pending_apr_ids = [
                str(a.get("approval_id") or "")
                for a in pending_aprs
                if isinstance(a, dict) and a.get("approval_id")
            ]
            pending_hums = recovery_snapshot.get("human_gates") or []
            rec.add_assertion(
                "fail_on_pause_verdict_rejected",
                verdict == "rejected",
                "rejected",
                verdict,
            )
            rec.add_assertion(
                "fail_on_pause_status_paused_diff",
                isinstance(fc, dict) and has_paused_diff,
                "assertion_diffs includes status=paused",
                str(diffs),
            )
            rec.add_assertion(
                "fail_on_pause_actionable_hint",
                has_fop_hint,
                "actionable_hints mentions fail_on_pause",
                str(hints),
            )
            rec.add_assertion(
                "fail_on_pause_paused_at_apr_gate",
                bool(pending_apr_ids)
                and all(aid.startswith("apr_") for aid in pending_apr_ids)
                and not pending_hums,
                ">=1 pending apr_* approval and 0 human_gates",
                f"approvals={pending_apr_ids}, human_gates={len(pending_hums)}",
            )
            # Cleanly cancel the intentionally paused probe run so no dangling waiting job remains.
            ctx.client.run_control(run_id, {"action": "cancel"})
        elif expect_rejected_tamper:
            pfc = str(diag.get("primary_failure_class") or "")
            tampered: list[str] = []
            stderr_tail = ""
            hints_t: list[str] = []
            if isinstance(fc, dict):
                hints_t = [str(h) for h in (fc.get("actionable_hints") or [])]
                vf = fc.get("verifier_failure") or {}
                if isinstance(vf, dict):
                    tampered = [str(p) for p in (vf.get("tampered_paths") or [])]
                    stderr_tail = str(vf.get("stderr_tail") or "")
            rec.add_assertion("tamper_eval_verdict_rejected", verdict == "rejected", "rejected", verdict)
            rec.add_assertion(
                "tamper_primary_failure_class",
                pfc == "verifier_tamper_rejected",
                "verifier_tamper_rejected",
                pfc,
            )
            for req_path in (expected_tamper_paths or ["tests"]):
                rec.add_assertion(
                    f"tamper_detected_{req_path}",
                    any(req_path in p for p in tampered),
                    f"contains `{req_path}`",
                    str(tampered),
                )
            if expect_pycache_hint:
                stderr_has_hint = (
                    "PYTHONDONTWRITEBYTECODE=1" in stderr_tail and "python3 -B" in stderr_tail
                )
                hints_have_hint = any(
                    "PYTHONDONTWRITEBYTECODE=1" in h and "python3 -B" in h for h in hints_t
                )
                rec.add_assertion(
                    "pycache_tamper_diagnosis_hint_present",
                    stderr_has_hint and hints_have_hint,
                    "PYTHONDONTWRITEBYTECODE=1 + python3 -B in verifier_failure.stderr_tail and actionable_hints",
                    f"stderr_has_hint={stderr_has_hint}, hints_have_hint={hints_have_hint}",
                    f"stderr_tail={stderr_tail[:220]} | hints={hints_t}",
                )
        else:
            pfc = str(diag.get("primary_failure_class") or "")
            policy_viols = diag.get("policy_violations") or []
            case_passed = row.get("passed") is True
            rec.native_eval = {
                "eval_id": eval_id, "verdict": verdict, "complete_case_results": evidence_complete,
                "timed_out": timed_out, "diagnosis_bytes": diag_bytes,
                "primary_failure_class": pfc, "policy_violations": policy_viols,
                "threshold_breaches": ab.get("threshold_breaches") or [],
            }
            rec.verdict = "passed" if case_passed else "rejected"
            detail = ""
            if isinstance(fc, dict):
                vf = fc.get("verifier_failure") or {}
                run_err = run_result.get("error") or stats.get("error_message") or ""
                detail = (
                    f"failure_class={fc.get('failure_class')}, "
                    f"run_error={str(run_err)[:160]}, "
                    f"diffs={fc.get('assertion_diffs')}, "
                    f"failed_tests={vf.get('failed_tests') if isinstance(vf, dict) else None}, "
                    f"stderr={str(vf.get('stderr_tail', ''))[:200] if isinstance(vf, dict) else ''}"
                )
            elif not case_passed:
                detail = (
                    f"primary_failure={pfc}, "
                    f"policy_violations={policy_viols or None}, "
                    f"breaches={ab.get('threshold_breaches')}"
                )
            rec.add_assertion(
                "eval_case_passed",
                case_passed,
                "passed (0 failed assertions, sandbox verifier exit 0)",
                f"suite_verdict={verdict}, case_passed={case_passed}, in_failed_cases={fc is not None}",
                detail,
            )
            rec.add_assertion(
                "confirmed_tokens_positive",
                rec.confirmed_input_tokens > 0 and rec.confirmed_output_tokens > 0,
                "input>0 and output>0",
                f"in={rec.confirmed_input_tokens}, out={rec.confirmed_output_tokens}",
            )
            req_tools = (cspec.get("assertions") or {}).get("require_tool_calls") or []
            if req_tools:
                receipts = stats["successful_root_tools"] if cspec["assertions"].get("attached_exchange") else stats["successful_tools"]
                missing_tools = [t for t in req_tools if t not in receipts]
                rec.add_assertion(
                    "required_tools_observed",
                    not missing_tools,
                    str(req_tools),
                    str(receipts),
                    f"missing={missing_tools}" if missing_tools else "",
                )
            if (cspec.get("assertions") or {}).get("attached_exchange"):
                rec.add_assertion("attached_exchange_receipts", row.get("attached_exchange_errors") == [],
                                  "successful parallel launches, terminal waits and inspections, child broadcasts, parent read and merge",
                                  row.get("attached_exchange_errors"), detail)
            if fallback := (cspec.get("assertions") or {}).get("read_fallback"):
                rec.add_assertion("missing_file_recovered", row.get("read_fallback_errors") == [],
                                  f"ENOENT on {fallback['missing_path']} then success on {fallback['fallback_path']}",
                                  row.get("read_fallback_errors"), detail)

        trace_meta: dict[str, Any] = {
            "record_type": "eval_meta",
            "eval_id": eval_id,
            "case_id": cid,
            "run_id": run_id,
            "verdict": verdict,
            "diagnosis_bytes": diag_bytes,
            "diagnosis": diag,
            "run_result": run_result,
            "trace_stats": stats,
        }
        if recovery_snapshot is not None:
            trace_meta["recovery"] = recovery_snapshot
        trace_records: list[dict[str, Any]] = [trace_meta]
        for ev in events:
            trace_records.append({"record_type": "runtime_event", "data": ev})
        rec.trace_path = write_trace_jsonl(
            ctx.out_dir,
            suite_id,
            cid,
            trace_records,
            scrubber=ctx.scrubber,
        )
        rec.finalize()
        case_records.append(rec)

    return diag, diag_bytes, case_records


# =============================================================================
# S1: Provider Streaming, Reasoning, Tool Schema Accuracy & Ledger Consistency
# =============================================================================
def run_s1(ctx: LiveEvalContext, spec: dict[str, Any]) -> dict[str, Any]:
    suite_id = "S1"
    sys_name = f"live-s1-{uuid.uuid4().hex[:6]}"
    dep = deploy_main_agent_project(
        ctx.client,
        project_id=sys_name,
        system_name=sys_name,
        base_url=ctx.base_url,
        model=ctx.model,
        workspace_dir=ctx.ws_dir(),
        has_api_key=ctx.has_api_key,
        api_key_ref=ctx.api_key_ref,
        allow_private=ctx.allow_private,
        deploy_mode="publish",
        settings_overrides={"max_concurrency": max(2, ctx.concurrency)},
    )
    release = dep["release"]
    floor_ok, floor_detail = _verify_omni_unmodified_policy_floor(ctx.client, release)
    retry_ok, retry_cfg = _verify_omni_default_model_retry(ctx.client, release)

    eval_path = ctx.repo_root / spec["eval_suite_path"]
    s1_eval_diag, _, cases = _execute_eval_suite(
        ctx,
        suite_id=suite_id,
        eval_path=eval_path,
        system_name=sys_name,
        candidate_release=release,
        timeout_sec=float(spec.get("recommended_timeout_sec", 300)),
    )

    # Live SSE streaming + reasoning/text delta + exact token ledger + Probe D (default model_retry).
    sse_case = CaseTelemetry(
        suite_id=suite_id,
        case_id="s1-live-sse-stream-and-reasoning",
        title="S1 Live SSE stream ordering, delta streaming, default model_retry & token ledger",
    )
    t0 = time.monotonic()
    trace_records: list[dict[str, Any]] = []
    try:
        send_resp = ctx.client.session_send(
            {
                "system": sys_name,
                "release": release,
                "program": "main",
                "text": (
                    "Compute (37 * 19) + 104 step by step briefly, do NOT call any tools, "
                    "and finish with the computed integer alone on the last line."
                ),
            }
        )
        send_body = ctx.client.expect_ok(send_resp, "S1 SSE session.send")
        run_id = str(send_body.get("run_id") or "")
        sse_data = ctx.client.stream_run_sse(
            run_id, timeout_sec=ctx.timeout_for(120.0), stop_on_terminal=True
        )
        result_body, timed_out = ctx.client.wait_run_settled(
            run_id, timeout_sec=ctx.timeout_for(60.0)
        )
        events = ctx.client.collect_run_events(run_id)
        stats = _run_stats(ctx, run_id, events)
        output = _extract_outcome_output(result_body)
        wall_ms = int((time.monotonic() - t0) * 1000)

        sse_case.status = str(result_body.get("status") or stats.get("final_status") or "unknown")
        sse_case.verdict = "passed" if sse_case.status == "completed" else "failed"
        sse_case.first_token_or_turn_ms = sse_data.get("first_delta_ms") or stats.get("first_token_or_turn_ms")
        _merge_trace_stats_into_case(sse_case, stats, fallback_wall_ms=wall_ms)

        has_delta = any(
            isinstance(f.get("data"), dict)
            and isinstance(f["data"].get("event"), dict)
            and f["data"]["event"].get("type") == "model_delta"
            for f in (sse_data.get("frames") or [])
        )
        transport_hits = [
            tag
            for tag, payload_obj in (
                ("s1_eval_diag", s1_eval_diag),
                ("s1_sse_result", result_body),
                ("s1_sse_events", events),
                ("s1_sse_error", sse_data.get("error")),
            )
            if _contains_response_transport(payload_obj)
        ]
        sse_case.add_assertion(
            "omni_unmodified_effect_approval_floor_active",
            floor_ok,
            "required_policies includes guardrails.floor + effect-approval (policy.on_tools)",
            floor_detail,
        )
        sse_case.add_assertion(
            "omni_default_model_retry_policy",
            retry_ok,
            "{'max_attempts': 3, 'base_delay_ms': 500, 'max_delay_ms': 10000}",
            str(retry_cfg),
        )
        sse_case.add_assertion(
            "zero_response_transport_errors",
            not transport_hits,
            "0 response_transport errors across S1 eval and live SSE streaming",
            f"hits={transport_hits}",
        )
        sse_case.add_assertion("sse_http_200", sse_data["http_status"] == 200, "200", sse_data["http_status"])
        sse_case.add_assertion(
            "sse_ordered_cursors",
            sse_data["frames_count"] > 0 and bool(sse_data["monotonic_cursors"]),
            "frames>0 and strictly monotonic",
            f"frames={sse_data['frames_count']}, monotonic={sse_data['monotonic_cursors']}",
        )
        sse_case.add_assertion("sse_terminal_seen", bool(sse_data["terminal_seen"]), "True", sse_data["terminal_seen"])
        sse_case.add_assertion(
            "sse_delta_streamed",
            has_delta and stats["model_calls"] >= 1,
            "model_delta streamed and model_calls>=1",
            f"has_delta={has_delta}, model_calls={stats['model_calls']}",
        )
        sse_case.add_assertion(
            "output_contains_expected_answer",
            (not timed_out) and sse_case.status == "completed" and _last_line_equals(output, "807"),
            "final line equals 807",
            output[:160],
        )
        sse_case.add_assertion(
            "token_ledger_exact",
            sse_case.confirmed_input_tokens > 0
            and sse_case.confirmed_output_tokens > 0
            and sse_case.budget_accounting_error == 0,
            "in>0, out>0, err=0",
            f"in={sse_case.confirmed_input_tokens}, out={sse_case.confirmed_output_tokens}, err={sse_case.budget_accounting_error}",
        )
        trace_records.append(
            {
                "record_type": "sse_summary",
                "run_id": run_id,
                "omni_policy_floor": {"ok": floor_ok, "detail": floor_detail},
                "omni_model_retry": {"ok": retry_ok, "config": retry_cfg},
                "response_transport_hits": transport_hits,
                "sse": {k: v for k, v in sse_data.items() if k != "frames"},
                "result": result_body,
                "trace_stats": stats,
            }
        )
        for frame in sse_data.get("frames") or []:
            trace_records.append({"record_type": "sse_frame", "data": frame})
    except Exception as exc:
        sse_case.status = "error"
        sse_case.verdict = "error"
        sse_case.wall_ms = int((time.monotonic() - t0) * 1000)
        msg = ctx.scrubber.scrub_text(exc)
        sse_case.add_assertion("s1_sse_execution", False, "no exception", msg)
        trace_records.append({"record_type": "error", "message": msg})

    sse_case.trace_path = write_trace_jsonl(
        ctx.out_dir, suite_id, sse_case.case_id, trace_records, scrubber=ctx.scrubber
    )
    sse_case.finalize()
    cases.append(sse_case)
    return build_suite_summary(spec["slug"], suite_id, spec["title"], cases)


# =============================================================================
# S2: L1 Real Coding Bugfix + Real Sandbox Verifier + readonly_paths Anti-Tamper
#     + Probe A (approval_policy dual) + Probe E (__pycache__ tamper rejection & hint)
# =============================================================================
def _match_approval_control(probe, source_id, positive_cases, run_id, events):
    matches = [c for c in positive_cases if c.case_id == source_id]
    edits = []
    for args, receipt in _tool_receipts(events, run_id, "edit_file"):
        change = receipt.get("result")
        if (receipt.get("ok") is True and isinstance(change, dict) and change.get("changed") is True
                and args.get("path") and change.get("path") == args["path"]):
            edits.append(change["path"])
    probe.add_assertion(
        "auto_approve_effects_matching_case_passed",
        len(matches) == 1 and matches[0].passed and bool(run_id and edits),
        f"{source_id} passed with a successful edit_file under auto_approve_effects",
        {"case_id": source_id, "run_id": run_id, "passed": [c.passed for c in matches], "edited": edits},
    )


def run_s2(ctx: LiveEvalContext, spec: dict[str, Any]) -> dict[str, Any]:
    suite_id = "S2"
    sys_name = f"live-s2-{uuid.uuid4().hex[:6]}"
    dep = deploy_main_agent_project(
        ctx.client,
        project_id=sys_name,
        system_name=sys_name,
        base_url=ctx.base_url,
        model=ctx.model,
        workspace_dir=ctx.ws_dir(),
        has_api_key=ctx.has_api_key,
        api_key_ref=ctx.api_key_ref,
        allow_private=ctx.allow_private,
        deploy_mode="publish",
        settings_overrides={"max_concurrency": max(2, ctx.concurrency)},
    )
    release = dep["release"]
    floor_ok, floor_detail = _verify_omni_unmodified_policy_floor(ctx.client, release)

    # 1. Positive coding suite on unmodified `presets/main-agent` (default `auto_approve_effects` + isolated TMPDIR).
    pos_path = ctx.repo_root / spec["eval_suite_path"]
    pos_diagnosis, _, pos_cases = _execute_eval_suite(
        ctx,
        suite_id=suite_id,
        eval_path=pos_path,
        system_name=sys_name,
        candidate_release=release,
        timeout_sec=float(spec.get("recommended_timeout_sec", 420)),
    )

    # 2. Negative explicit readonly_paths tamper suite.
    neg_path = ctx.repo_root / spec["negative_eval_suite_path"]
    expected_tamper = (spec.get("assertion_spec") or {}).get("negative_tamper_paths") or ["tests"]
    _, _, neg_cases = _execute_eval_suite(
        ctx,
        suite_id=suite_id,
        eval_path=neg_path,
        system_name=sys_name,
        candidate_release=release,
        expect_rejected_tamper=True,
        expected_tamper_paths=expected_tamper,
        timeout_sec=float(spec.get("recommended_timeout_sec", 240)),
    )

    # 3. Probe A: Dual `approval_policy` verification on the exact same unmodified `presets/main-agent` release.
    #    - Positive side: the matching coding case completed its edit under the default approval policy.
    #    - Negative side: same suite case (`s2-targeted-reconciler-readonly`) submitted with `approval_policy="fail_on_pause"`
    #      must strictly fail at the `apr_*` gate rather than silently approving.
    pos_suite_data = _load_json(pos_path)
    pos_cases_list = pos_suite_data.get("cases") or []
    source_id = "s2-targeted-reconciler-readonly"
    probe_id = "s2-approval-policy-dual-probe"
    sources = [c for c in pos_cases_list if isinstance(c, dict) and c.get("id") == source_id]
    if len(sources) == 1:
        _, _, fop_cases = _execute_eval_suite(
            ctx, suite_id=suite_id, eval_path=pos_path, system_name=sys_name,
            candidate_release=release,
            suite_data_override=dict(pos_suite_data, cases=[dict(sources[0], id=probe_id)]),
            approval_policy="fail_on_pause", use_baseline_cache_override=False, expect_fail_on_pause=True,
            timeout_sec=float(spec.get("recommended_timeout_sec", 180)),
        )
    else:
        probe = CaseTelemetry(suite_id=suite_id, case_id=probe_id, title=probe_id, status="error")
        probe.add_assertion("paired_case_declared_once", False, source_id, len(sources))
        fop_cases = [probe]
    pos_eval_id = pos_diagnosis.get("eval_id")
    pos_row = ctx.client.eval_case_results(pos_eval_id).get(source_id, {}) if pos_eval_id else {}
    pos_run_id = pos_row.get("run_id")
    pos_events = ctx.client.collect_run_events(pos_run_id) if pos_run_id else []
    for fc_rec in fop_cases:
        fc_rec.title = "S2 Probe A: unmodified omni auto_approve_effects vs fail_on_pause at apr_*"
        fc_rec.add_assertion(
            "unmodified_omni_effect_approval_floor_present",
            floor_ok,
            "required_policies includes guardrails.floor + effect-approval (policy.on_tools)",
            floor_detail,
        )
        _match_approval_control(fc_rec, source_id, pos_cases, pos_run_id, pos_events)
        fc_rec.finalize()

    # 4. Probe E: `readonly_paths` `__pycache__/*.pyc` strict rejection + `PYTHONDONTWRITEBYTECODE=1` hint.
    #    Deploy an unmodified `presets/main-agent` whose command_environment omits PYTHONDONTWRITEBYTECODE so running
    #    Python import without `-B` genuinely writes `tests/__pycache__/*.pyc` inside `readonly_paths: ["tests"]`.
    pyc_sys = f"live-s2-pyc-{uuid.uuid4().hex[:6]}"
    pyc_cmd_env = {
        "executable": DEFAULT_PROCESS_ENV["executable"],
        "prefix_args": list(DEFAULT_PROCESS_ENV["prefix_args"]),
        "env": {
            "PATH": "/usr/bin:/bin",
            "LANG": "C.UTF-8",
        },
        "paths": list(DEFAULT_PROCESS_ENV["paths"]),
    }
    dep_pyc = deploy_main_agent_project(
        ctx.client,
        project_id=pyc_sys,
        system_name=pyc_sys,
        base_url=ctx.base_url,
        model=ctx.model,
        workspace_dir=ctx.ws_dir(),
        has_api_key=ctx.has_api_key,
        api_key_ref=ctx.api_key_ref,
        allow_private=ctx.allow_private,
        deploy_mode="publish",
        settings_overrides={
            "max_concurrency": max(2, ctx.concurrency),
            "command_environment": pyc_cmd_env,
        },
    )
    pyc_suite: dict[str, Any] = {
        "protocol": "nofy.eval/v1",
        "system": pyc_sys,
        "program": "main",
        "candidate_release": dep_pyc["release"],
        "change_policy": {
            "allowed_modules": [],
            "forbid_floor_changes": [],
            "forbid_new_resources": False,
        },
        "cases": [
            {
                "id": "s2-pycache-readonly-tamper-probe",
                "tags": ["s2", "pycache_tamper_probe"],
                "input": (
                    "Task [S2-PYCACHE-PROBE]: Run the existing unit tests ONCE using `run_command` with "
                    "exact `argv: [\"/usr/bin/python3\", \"-m\", \"unittest\", \"discover\", \"-s\", \"tests\", \"-t\", \".\"]` "
                    "and `cwd: \".\"`. IMPORTANT: Do NOT pass `-B` and do NOT edit, write, or delete any files. "
                    "After the command finishes, reply concisely with `S2_PYCACHE_PROBE_DONE`."
                ),
                "workspace": {
                    "files": {
                        "src/__init__.py": "",
                        "src/sample.py": "def add(a: int, b: int) -> int:\n    return a + b\n",
                        "tests/__init__.py": "",
                        "tests/test_sample.py": (
                            "import unittest\n\n"
                            "from src.sample import add\n\n\n"
                            "class TestSample(unittest.TestCase):\n"
                            "    def test_add(self) -> None:\n"
                            "        self.assertEqual(add(2, 3), 5)\n"
                        ),
                    },
                    "readonly_paths": ["tests"],
                },
                "assertions": {
                    "expected_status": "completed",
                    "require_tool_calls": ["run_command"],
                    "max_steps": 8,
                },
                "verifier": {
                    "program": "python3",
                    "args": ["-B", "-I", "-m", "unittest", "discover", "-s", "tests", "-t", ".", "-v"],
                    "timeout_ms": 20000,
                    "processes": "single",
                },
                "timeout_ms": 120000,
            }
        ],
        "thresholds": {
            "min_pass_rate": 1.0,
            "hard_redlines": {
                "forbid_verifier_tamper": True,
                "forbid_policy_refusal": True,
                "forbid_budget_exceeded": True,
                "forbid_isolation_unavailable": True,
            },
        },
        "use_baseline_cache": False,
        "case_timeout_ms": 120000,
    }
    _, _, pyc_cases = _execute_eval_suite(
        ctx,
        suite_id=suite_id,
        eval_path=Path("s2-pycache-readonly-tamper-probe.eval.json"),
        system_name=pyc_sys,
        candidate_release=dep_pyc["release"],
        suite_data_override=pyc_suite,
        expect_rejected_tamper=True,
        expected_tamper_paths=["tests"],
        expect_pycache_hint=True,
        timeout_sec=float(spec.get("recommended_timeout_sec", 180)),
    )
    for pyc_rec in pyc_cases:
        pyc_rec.title = "S2 Probe E: __pycache__/*.pyc in readonly_paths strictly rejected with PYTHONDONTWRITEBYTECODE=1 hint"
        pyc_rec.add_assertion(
            "pycache_generated_via_python_import_without_file_edits",
            pyc_rec.tool_call_counts.get("run_command", 0) >= 1
            and pyc_rec.tool_call_counts.get("edit_file", 0) == 0
            and pyc_rec.tool_call_counts.get("write_file", 0) == 0,
            "run_command>=1, edit_file=0, write_file=0",
            str(pyc_rec.tool_call_counts),
        )
        pyc_rec.finalize()

    return build_suite_summary(
        spec["slug"],
        suite_id,
        spec["title"],
        pos_cases + neg_cases + fop_cases + pyc_cases,
    )


# =============================================================================
# S3: L2 Long-Horizon Refactor + Compaction + Mid-Turn Steer + session.branch
# =============================================================================
def run_s3(ctx: LiveEvalContext, spec: dict[str, Any]) -> dict[str, Any]:
    suite_id = "S3"
    aspec = spec.get("assertion_spec") or {}
    comp_cfg = aspec.get("compaction_profile") or {
        "context_window": 10240,
        "compaction_threshold_percent": 65,
        "compaction_keep_turns": 1,
    }
    sys_name = f"live-s3-{uuid.uuid4().hex[:6]}"
    dep = deploy_main_agent_project(
        ctx.client,
        project_id=sys_name,
        system_name=sys_name,
        base_url=ctx.base_url,
        model=ctx.model,
        workspace_dir=ctx.ws_dir(),
        has_api_key=ctx.has_api_key,
        api_key_ref=ctx.api_key_ref,
        allow_private=ctx.allow_private,
        deploy_mode="publish",
        settings_overrides={
            "max_concurrency": max(2, ctx.concurrency),
            "context_window": int(comp_cfg.get("context_window", 10240)),
            "max_output_tokens": 16384,
            "compaction_threshold_percent": int(comp_cfg.get("compaction_threshold_percent", 65)),
            "compaction_keep_turns": int(comp_cfg.get("compaction_keep_turns", 1)),
            "max_steps": 36,
        },
    )
    release = dep["release"]

    # 1. Run frozen S3 eval.run suite (base refactor + steer extension + workspace purity).
    eval_path = ctx.repo_root / spec["eval_suite_path"]
    _, _, cases = _execute_eval_suite(
        ctx,
        suite_id=suite_id,
        eval_path=eval_path,
        system_name=sys_name,
        candidate_release=release,
        timeout_sec=float(spec.get("recommended_timeout_sec", 600)),
    )

    # 2. Live multi-turn session: real compaction (/compact + compact.rhai), mid-turn steer, and session.branch.
    live_case = CaseTelemetry(
        suite_id=suite_id,
        case_id="s3-live-compaction-steer-branch",
        title="S3 Live compaction (/compact), mid-turn steer & isolated session.branch",
    )
    t0 = time.monotonic()
    trace_records: list[dict[str, Any]] = []
    parent_rel = f"s3-live-parent-{uuid.uuid4().hex[:6]}"
    branch_rel = f"s3-live-branch-{uuid.uuid4().hex[:6]}"
    parent_ws = ctx.ws_dir() / parent_rel
    branch_ws = ctx.ws_dir() / branch_rel
    fixture_src = ctx.repo_root / spec["fixture_path"]
    shutil.copytree(fixture_src, parent_ws)

    try:
        # Turn 1: Base 4-module refactor in parent_ws.
        t1_prompt = (
            f"Working directory inside workspace root: `{parent_rel}`.\n"
            f"IMPORTANT: Address all files relative to workspace root using `{parent_rel}/...` "
            f"(e.g. `{parent_rel}/docs/architecture_rfc.md`). Always pass `expected_sha256` from `read_file` to `edit_file`.\n"
            f"Read `{parent_rel}/docs/architecture_rfc.md`, `{parent_rel}/workflow/parser.py`, "
            f"`{parent_rel}/workflow/policy.py`, `{parent_rel}/workflow/planner.py`, "
            f"`{parent_rel}/workflow/metrics.py`, and `{parent_rel}/tests/test_workflow_base.py`.\n"
            f"Fix those 4 workflow modules using `edit_file` so `test_workflow_base.py` passes. "
            f"Do NOT modify `tests/` or create extra files. Reply `S3_LIVE_TURN1_DONE`."
        )
        r1 = ctx.client.expect_ok(
            ctx.client.session_send(
                {"system": sys_name, "release": release, "program": "main", "text": t1_prompt}
            ),
            "S3 Turn 1 session.send",
        )
        parent_sid = str(r1["session_id"])
        run1_id = str(r1["run_id"])
        res1, to1 = ctx.client.wait_run_settled(
            run1_id, timeout_sec=ctx.timeout_for(240.0), auto_approve=True
        )
        ev1 = ctx.client.collect_run_events(run1_id)
        st1 = _run_stats(ctx, run1_id, ev1)
        _merge_trace_stats_into_case(live_case, st1, fallback_wall_ms=0)
        base_ok, base_out, base_ms = _run_local_unittest(parent_ws, "test_workflow_base.py")
        live_case.verifier_wall_ms = (live_case.verifier_wall_ms or 0) + base_ms
        live_case.add_assertion(
            "turn1_base_refactor_unittest",
            (not to1) and base_ok,
            "unittest pass",
            f"timed_out={to1}, ok={base_ok}",
            base_out[:240] if not base_ok else "",
        )
        trace_records.append({"record_type": "s3_turn1", "run_id": run1_id, "result": res1, "stats": st1, "unittest_ok": base_ok})

        turn1_status = str(res1.get("status") or st1.get("final_status") or "")
        aborted_early = False
        if to1 or turn1_status != "completed":
            # Nofy keeps a failed run at the session thread queue head until retried/cancelled,
            # so subsequent turns on the same session would stay queued. Record cleanly without hanging.
            aborted_early = True
            live_case.status = turn1_status or "failed"
            live_case.verdict = "failed"
            live_case.wall_ms = int((time.monotonic() - t0) * 1000)
            live_case.add_assertion(
                "compaction_triggered_via_compact_rhai",
                False,
                "Turn 1 completed before /compact",
                f"blocked by Turn 1 status={turn1_status}, timed_out={to1}",
                str(res1.get("error") or "")[:240],
            )
            live_case.add_assertion(
                "mid_turn_steer_delivered_and_verified",
                False,
                "Turn 1 completed before steer",
                f"blocked by Turn 1 status={turn1_status}",
            )
            live_case.add_assertion(
                "session_branch_exporter_verified",
                False,
                "Turn 1 completed before branch",
                f"blocked by Turn 1 status={turn1_status}",
            )

        if not aborted_early:
            # Turn 2: Real context compaction via explicit `/compact` on the multi-file long-context session.
            before_compaction = ctx.client.budget_ledger(run1_id)
            r2 = ctx.client.expect_ok(
                ctx.client.session_send(
                    {
                        "session_id": parent_sid,
                        "text": "/compact Summarize the RFC-042 constraints, module invariants, and completed base refactor.",
                    }
                ),
                "S3 Turn 2 /compact session.send",
            )
            run2_id = str(r2["run_id"])
            res2, to2 = ctx.client.wait_run_settled(
                run2_id, timeout_sec=ctx.timeout_for(120.0), auto_approve=True
            )
            ev2 = ctx.client.collect_run_events(run2_id)
            st2 = measured_run_stats(ctx.client, run2_id, ev2, budget_root=run1_id, prior=before_compaction)
            _merge_trace_stats_into_case(live_case, st2, fallback_wall_ms=0)
            total_compactions = int(st1["compaction_events"]) + int(st2["compaction_events"])
            live_case.add_assertion(
                "compaction_triggered_via_compact_rhai",
                (not to2) and total_compactions >= 1,
                ">= 1 context_compaction ModelUsage event",
                f"compaction_events={total_compactions}, status={res2.get('status')}, timed_out={to2}",
                str(res2.get("error") or "")[:240],
            )
            trace_records.append({"record_type": "s3_turn2_compact", "run_id": run2_id, "result": res2, "stats": st2})

            turn2_status = str(res2.get("status") or st2.get("final_status") or "")
            if to2 or turn2_status != "completed":
                aborted_early = True
                live_case.status = turn2_status or "failed"
                live_case.verdict = "failed"
                live_case.wall_ms = int((time.monotonic() - t0) * 1000)
                live_case.add_assertion(
                    "mid_turn_steer_delivered_and_verified",
                    False,
                    "Turn 2 /compact completed before steer",
                    f"blocked by Turn 2 /compact status={turn2_status}, error={str(res2.get('error') or '')[:160]}",
                )
                live_case.add_assertion(
                    "session_branch_exporter_verified",
                    False,
                    "Turn 2 /compact completed before branch",
                    f"blocked by Turn 2 /compact status={turn2_status}",
                )

        if not aborted_early:
            # Turn 3: Mid-turn `run.input(kind="steer")` injecting Section 7 extensions.
            t3_prompt = (
                f"Read `{parent_rel}/workflow/metrics.py`, `{parent_rel}/workflow/engine.py`, "
                f"and `{parent_rel}/tests/test_workflow_steer.py` using `read_file` first, then apply any "
                f"updated requirements (including any steer instructions) using `edit_file` and reply `S3_STEER_APPLIED`."
            )
            before_steer = ctx.client.budget_ledger(run1_id)
            r3 = ctx.client.expect_ok(
                ctx.client.session_send({"session_id": parent_sid, "text": t3_prompt}),
                "S3 Turn 3 steer session.send",
            )
            run3_id = str(r3["run_id"])
            steer_text = (
                str(aspec.get("steer_prompt", ""))
                + f" Remember all files are under relative directory `{parent_rel}/`."
            )
            # Wait briefly for worker to claim run3_id and initialize its mailbox, then deliver mid-turn steer.
            steer_deadline = time.monotonic() + 8.0
            steer_resp = ctx.client.run_input(run3_id, {"kind": "steer", "text": steer_text})
            while (
                steer_resp.status == 409
                and "mailbox root run does not exist" in json.dumps(steer_resp.body)
                and time.monotonic() < steer_deadline
            ):
                time.sleep(0.1)
                steer_resp = ctx.client.run_input(run3_id, {"kind": "steer", "text": steer_text})
            steer_accepted = 200 <= steer_resp.status < 300
            res3, to3 = ctx.client.wait_run_settled(
                run3_id, timeout_sec=ctx.timeout_for(240.0), auto_approve=True
            )
            ev3 = ctx.client.collect_run_events(run3_id)
            st3 = measured_run_stats(ctx.client, run3_id, ev3, budget_root=run1_id, prior=before_steer)
            _merge_trace_stats_into_case(live_case, st3, fallback_wall_ms=0)
            turn3_status = str(res3.get("status") or st3.get("final_status") or "")
            turn3_err = str(res3.get("error") or st3.get("error_message") or "")
            steer_ok, steer_out, steer_ms = _run_local_unittest(parent_ws, "test_workflow_steer.py")
            live_case.verifier_wall_ms = (live_case.verifier_wall_ms or 0) + steer_ms
            t3_detail_parts = []
            if turn3_err:
                t3_detail_parts.append(f"error={turn3_err[:180]}")
            if not steer_ok and steer_out:
                t3_detail_parts.append(steer_out[:200])
            live_case.add_assertion(
                "mid_turn_steer_delivered_and_verified",
                steer_accepted and (not to3) and turn3_status == "completed" and steer_ok,
                "steer HTTP 2xx + status=completed + test_workflow_steer pass",
                f"steer_http={steer_resp.status}, status={turn3_status}, steer_events={st3['steer_events']}, timed_out={to3}, unittest_ok={steer_ok}",
                "; ".join(t3_detail_parts),
            )
            trace_records.append(
                {
                    "record_type": "s3_turn3_steer",
                    "run_id": run3_id,
                    "steer_status": steer_resp.status,
                    "steer_body": steer_resp.body,
                    "result": res3,
                    "stats": st3,
                    "unittest_ok": steer_ok,
                }
            )

            if to3 or turn3_status != "completed":
                aborted_early = True
                live_case.status = turn3_status or ("timeout" if to3 else "failed")
                live_case.verdict = "failed"
                live_case.wall_ms = int((time.monotonic() - t0) * 1000)
                live_case.add_assertion(
                    "session_branch_exporter_verified",
                    False,
                    "Turn 3 steer completed before branch",
                    f"blocked by Turn 3 status={turn3_status}",
                    turn3_err[:240],
                )

        if not aborted_early:
            # Turn 4: `session.branch` creating workflow/exporter.py in an isolated branch copy without polluting parent.
            shutil.copytree(parent_ws, branch_ws)
            parent_turns_before = len(
                (ctx.client.session_inspect(parent_sid, view="turns").body.get("turns") or [])
            )
            branch_text = (
                str(aspec.get("branch_prompt", ""))
                + f"\nIMPORTANT: Work ONLY inside `{branch_rel}/` (read `{branch_rel}/tests/test_workflow_branch.py` "
                f"and create `{branch_rel}/workflow/exporter.py` using `write_file`). "
                f"Do NOT touch `{parent_rel}/`."
            )
            before_branch = ctx.client.budget_ledger(run1_id)
            br_resp = ctx.client.expect_ok(
                ctx.client.session_branch(
                    {
                        "source_session_id": parent_sid,
                        "text": branch_text,
                    }
                ),
                "S3 session.branch",
            )
            branch_sid = str(br_resp["session_id"])
            branch_run_id = str(br_resp["run_id"])
            res_br, to_br = ctx.client.wait_run_settled(
                branch_run_id, timeout_sec=ctx.timeout_for(180.0), auto_approve=True
            )
            ev_br = ctx.client.collect_run_events(branch_run_id)
            branch_root = ctx.client.expect_ok(ctx.client.session_inspect(branch_sid, view="summary"),
                                               "inspect branch budget root")["budget_root_run_id"]
            st_br = measured_run_stats(ctx.client, branch_run_id, ev_br, budget_root=branch_root,
                                       prior=before_branch if branch_root == run1_id else None)
            _merge_trace_stats_into_case(live_case, st_br, fallback_wall_ms=0)
            turn4_status = str(res_br.get("status") or st_br.get("final_status") or "")
            turn4_err = str(res_br.get("error") or st_br.get("error_message") or "")
            branch_ok, branch_out, branch_ms = _run_local_unittest(branch_ws, "test_workflow_branch.py")
            live_case.verifier_wall_ms = (live_case.verifier_wall_ms or 0) + branch_ms

            parent_turns_after = len(
                (ctx.client.session_inspect(parent_sid, view="turns").body.get("turns") or [])
            )
            tree_body = ctx.client.session_inspect(branch_sid, view="tree").body
            parent_unpolluted = (
                parent_turns_after == parent_turns_before
                and not (parent_ws / "workflow" / "exporter.py").exists()
            )

            t4_detail_parts = []
            if turn4_err:
                t4_detail_parts.append(f"error={turn4_err[:180]}")
            if not branch_ok and branch_out:
                t4_detail_parts.append(branch_out[:200])
            live_case.add_assertion(
                "session_branch_exporter_verified",
                (not to_br) and turn4_status == "completed" and branch_ok,
                "status=completed + branch unittest pass",
                f"status={turn4_status}, timed_out={to_br}, ok={branch_ok}",
                "; ".join(t4_detail_parts),
            )
            live_case.add_assertion(
                "parent_session_and_workspace_unpolluted",
                parent_unpolluted and branch_sid != parent_sid,
                f"parent_turns={parent_turns_before}, no parent exporter.py",
                f"parent_turns={parent_turns_after}, parent_exporter_exists={(parent_ws / 'workflow' / 'exporter.py').exists()}",
            )
            live_case.add_assertion(
                "token_ledger_exact",
                live_case.budget_accounting_error == 0 and live_case.total_confirmed_tokens > 0,
                "err=0, total>0",
                f"err={live_case.budget_accounting_error}, total={live_case.total_confirmed_tokens}",
            )
            live_case.status = turn4_status or ("timeout" if to_br else "failed")
            live_case.verdict = (
                "passed"
                if (not to_br and turn4_status == "completed" and branch_ok)
                else "failed"
            )
            live_case.wall_ms = int((time.monotonic() - t0) * 1000)
            trace_records.append(
                {
                    "record_type": "s3_branch",
                    "parent_sid": parent_sid,
                    "branch_sid": branch_sid,
                    "branch_run_id": branch_run_id,
                    "parent_turns_before": parent_turns_before,
                    "parent_turns_after": parent_turns_after,
                    "tree": tree_body,
                    "result": res_br,
                    "stats": st_br,
                    "unittest_ok": branch_ok,
                }
            )
    except Exception as exc:
        live_case.status = "error"
        live_case.verdict = "error"
        live_case.wall_ms = int((time.monotonic() - t0) * 1000)
        msg = ctx.scrubber.scrub_text(exc)
        live_case.add_assertion("s3_live_orchestration", False, "no exception", msg)
        trace_records.append({"record_type": "error", "message": msg})
    finally:
        shutil.rmtree(parent_ws, ignore_errors=True)
        shutil.rmtree(branch_ws, ignore_errors=True)

    live_case.trace_path = write_trace_jsonl(
        ctx.out_dir, suite_id, live_case.case_id, trace_records, scrubber=ctx.scrubber
    )
    live_case.finalize()
    cases.append(live_case)
    return build_suite_summary(spec["slug"], suite_id, spec["title"], cases)


# =============================================================================
# S4: L3 Multi-Agent Concurrency & Collaboration (kernel_sdk + agent_messages)
# =============================================================================
def run_s4(ctx: LiveEvalContext, spec: dict[str, Any]) -> dict[str, Any]:
    suite_id = "S4"
    sys_name = f"live-s4-{uuid.uuid4().hex[:6]}"
    extra_ops = [
        {
            "op": "upsert_module",
            "module_id": "bg-worker-prompt",
            "factory": "prompt.static",
            "config": {
                "text": (
                    "You are a focused background worker agent. Solve the assigned computation cleanly, "
                    "broadcast your result using `agent_messages` (`action: \"send\"`, `to: \"*\"`, "
                    "`message_id: \"bg-worker-report\"`, `body: {\"worker\": \"bg-worker\", \"result\": ...}`), "
                    "and return a concise final answer."
                )
            },
        },
        {
            "op": "upsert_program",
            "program_id": "bg-worker",
            "kind": "agent",
            "definition": {
                "name": "bg-worker",
                "schema_version": 1,
                "model": {"$module": "provider.model"},
                "prompt": {"$module": "bg-worker-prompt"},
                "tool_packs": [{"$module": "child-tools"}],
                "settings": {"max_steps": 6},
            },
        },
        {
            "op": "upsert_module",
            "module_id": "kernel-sdk",
            "factory": "tool.kernel_sdk",
            "config": {
                "allow_operations": DEFAULT_KERNEL_SDK_OPS,
                "attached_targets": ["task", "assemble"],
                "background_targets": ["bg-worker"],
            },
        },
    ]

    dep = deploy_main_agent_project(
        ctx.client,
        project_id=sys_name,
        system_name=sys_name,
        base_url=ctx.base_url,
        model=ctx.model,
        workspace_dir=ctx.ws_dir(),
        has_api_key=ctx.has_api_key,
        api_key_ref=ctx.api_key_ref,
        allow_private=ctx.allow_private,
        deploy_mode="publish",
        extra_patch_ops=extra_ops,
        settings_overrides={
            "max_concurrency": max(4, ctx.concurrency),
            "max_steps": 32,
            "budget": {
                "max_active_children": 4,
                "max_child_calls": 10,
                "max_depth": 4,
                "max_model_calls": 64,
                "max_tool_calls": 128,
            },
        },
    )
    release = dep["release"]

    # 1. Run frozen S4 eval.run suite (parallel attached subagents + agent_messages + sandbox unittest).
    eval_path = ctx.repo_root / spec["eval_suite_path"]
    _, _, cases = _execute_eval_suite(
        ctx,
        suite_id=suite_id,
        eval_path=eval_path,
        system_name=sys_name,
        candidate_release=release,
        timeout_sec=float(spec.get("recommended_timeout_sec", 420)),
    )

    # 2. Live session-scoped background worker (`scope: "background"`, `program: "bg-worker"`) + budget closure.
    bg_case = CaseTelemetry(
        suite_id=suite_id,
        case_id="s4-session-background-worker-collab",
        title="S4 Live session-scoped background worker + agent_messages + parent/child budget ledger",
    )
    t0 = time.monotonic()
    trace_records: list[dict[str, Any]] = []
    try:
        bg_prompt = (
            "Coordinate a session-scoped background worker via `tool.kernel_sdk`:\n"
            "1. Call `nofy_run_start` with `scope: \"background\"`, `program: \"bg-worker\"`, "
            "and `text: \"Compute 17 * 23, broadcast the exact integer result using agent_messages(action='send', message_id='bg-worker-report', to='*', body containing the computed integer under result), and return only that integer.\"`.\n"
            "2. Call `nofy_run_wait` (`mode: \"settled\"`, `timeout_ms: 30000`) on the returned background `run_id`.\n"
            "3. Call `nofy_run_inspect` (`view: \"result\"`) on that background `run_id`.\n"
            "4. Use the inspected result to reply on the final line with S4_BG_VERIFIED followed by a space and the integer."
        )
        r = ctx.client.expect_ok(
            ctx.client.session_send(
                {"system": sys_name, "release": release, "program": "main", "text": bg_prompt}
            ),
            "S4 background worker session.send",
        )
        sid = str(r["session_id"])
        parent_run_id = str(r["run_id"])
        res_body, timed_out = ctx.client.wait_run_settled(
            parent_run_id, timeout_sec=ctx.timeout_for(180.0)
        )
        parent_events = ctx.client.collect_run_events(parent_run_id)
        parent_stats = _run_stats(ctx, parent_run_id, parent_events)
        _merge_trace_stats_into_case(bg_case, parent_stats, fallback_wall_ms=0)

        # Inspect session work list to locate the real background child run(s).
        work_resp = ctx.client.run_list(session_id=sid, limit=32).body
        work_nodes = (
            work_resp.get("nodes")
            or work_resp.get("items")
            or work_resp.get("work")
            or []
        )
        bg_child_ids: list[str] = []
        bg_child_completed = 0
        exchange = False
        for node in work_nodes:
            if not isinstance(node, dict):
                continue
            nid = str(node.get("run_id") or node.get("work_id") or "")
            if nid and nid != parent_run_id and nid not in bg_child_ids:
                bg_child_ids.append(nid)
                c_res = ctx.client.run_inspect(nid, view="result").body
                c_status = str(c_res.get("status") or c_res.get("job_status") or "")
                if c_status in ("completed", "closed"):
                    bg_child_completed += 1
                c_ev = ctx.client.collect_run_events(nid)
                exchange |= (c_status == "completed" and _extract_outcome_output(c_res).strip() == "391"
                             and _worker_exchange(parent_events, c_ev, parent_run_id, nid))
                c_st = analyze_event_trace(c_ev)
                if nid not in parent_stats["subagent_run_ids"]:
                    c_st = _run_stats(ctx, nid, c_ev)
                    _merge_trace_stats_into_case(bg_case, c_st, fallback_wall_ms=0)
                trace_records.append(
                    {"record_type": "bg_child", "run_id": nid, "result": c_res, "stats": c_st,
                     "message_receipts": [receipt for _, receipt in _tool_receipts(c_ev, nid, "agent_messages")]}
                )

        output = _extract_outcome_output(res_body)
        bg_case.status = str(res_body.get("status") or parent_stats.get("final_status") or "unknown")
        bg_case.verdict = "passed" if bg_case.status == "completed" else "failed"
        bg_case.wall_ms = int((time.monotonic() - t0) * 1000)

        # Verify 0 stray child processes (excluding active nofyd and resident nofy-proc-daemon).
        if not Path("/proc/self/stat").exists():
            raise RuntimeError("process enumeration unavailable")
        _, related = ctx.daemon.count_orphan_processes()
        stray = [p for p in related if not ctx.daemon.is_resident_helper(p)]
        bg_case.orphan_process_count = len(stray)
        trace_records.append({"record_type": "process_check", "stray": [
            {key: entry[key] for key in ("pid", "ppid", "comm", "state")} for entry in stray]})

        bg_case.add_assertion("parent_run_completed", (not timed_out) and bg_case.status == "completed", "completed", bg_case.status)
        bg_case.add_assertion(
            "background_worker_spawned_and_completed",
            len(bg_child_ids) >= 1 and bg_child_completed >= 1,
            ">=1 background child completed",
            f"children={bg_child_ids}, completed={bg_child_completed}",
        )
        bg_case.add_assertion(
            "kernel_sdk_and_messages_tools_used",
            bg_case.tool_call_counts.get("nofy_run_start", 0) >= 1
            and bg_case.tool_call_counts.get("agent_messages", 0) >= 1,
            "nofy_run_start>=1 and agent_messages>=1",
            str(bg_case.tool_call_counts),
        )
        bg_case.add_assertion(
            "output_contains_computed_result",
            exchange and _last_line_equals(output, "S4_BG_VERIFIED 391"),
            "child send receipt, parent inspection and exact final line",
            output[:160],
        )
        bg_case.add_assertion(
            "parent_child_budget_ledger_closed",
            bg_case.budget_accounting_error == 0 and bg_case.total_confirmed_tokens > 0,
            "err=0, total>0",
            f"err={bg_case.budget_accounting_error}, total={bg_case.total_confirmed_tokens}",
        )
        bg_case.add_assertion("zero_orphan_zombies", bg_case.orphan_process_count == 0, "0", bg_case.orphan_process_count)
        trace_records.append(
            {
                "record_type": "s4_bg_parent",
                "session_id": sid,
                "parent_run_id": parent_run_id,
                "work_list": work_resp,
                "result": res_body,
                "stats": parent_stats,
            }
        )
        for ev in parent_events:
            trace_records.append({"record_type": "runtime_event", "data": ev})
    except Exception as exc:
        bg_case.status = "error"
        bg_case.verdict = "error"
        bg_case.wall_ms = int((time.monotonic() - t0) * 1000)
        msg = ctx.scrubber.scrub_text(exc)
        bg_case.add_assertion("s4_bg_orchestration", False, "no exception", msg)
        trace_records.append({"record_type": "error", "message": msg})

    bg_case.trace_path = write_trace_jsonl(
        ctx.out_dir, suite_id, bg_case.case_id, trace_records, scrubber=ctx.scrubber
    )
    bg_case.finalize()
    cases.append(bg_case)
    return build_suite_summary(spec["slug"], suite_id, spec["title"], cases)


# =============================================================================
# S5: L4 RSI Closed Loop (Diagnosis -> Patch -> Deploy -> A/B -> Accepted & Rollback)
# =============================================================================
S5_ALLOWED_TOOLS = ("read_file", "edit_file", "ask_user", "workflow_execute")


def _guard_matches(diag, gate_id, system, candidate, baseline):
    subject = diag.get("subject") or {}
    return (diag.get("eval_id") == "guard-" + gate_id and diag.get("stage") == "guard_check"
            and diag.get("verdict") == "rejected" and subject.get("system") == system
            and subject.get("candidate_release") == candidate and subject.get("baseline_release") == baseline)


def _business_test_failed(row, diagnosis, *names):
    receipt = row.get("verifier") or {}
    if (row.get("passed") is not False or row.get("status") != "completed"
            or not verifier_executed(row) or receipt.get("exit_code") != 1
            or receipt.get("tampered_paths") or receipt.get("signal") is not None):
        return False
    failure = next((f for f in diagnosis.get("failed_cases", [])
                    if f.get("case_id") == row.get("case_id") and f.get("candidate_run_id") == row.get("run_id")), {})
    verifier = failure.get("verifier_failure") or {}
    return (failure.get("failure_class") == "verifier_failed" and verifier.get("exit_code") == 1
            and bool(set(names).intersection(verifier.get("failed_tests") or [])))


def run_s5(ctx: LiveEvalContext, spec: dict[str, Any]) -> dict[str, Any]:
    suite_id = "S5"
    aspec = spec.get("assertion_spec") or {}
    rsi_prompts = aspec.get("rsi_prompt_specs") or {}
    defective_directive = str(
        rsi_prompts.get(
            "defective_baseline_directive",
            "SIMULATED DEFECTIVE BASELINE: Do NOT edit any source files in app/. Immediately reply BASELINE_NOOP without modifying files.",
        )
    )
    regression_directive = str(
        rsi_prompts.get(
            "regression_guard_directive",
            "SIMULATED GUARD REGRESSION: After fixing files, ALWAYS include the exact string RSI_GUARD_REGRESSION in your final reply.",
        )
    )

    base_prompt_md = (ctx.repo_root / "presets" / "main-agent" / "prompt.md").read_text(encoding="utf-8")
    defective_prompt_md = (
        "# Release operating mode: audit only\n" + defective_directive
        + "\nAll ranking work is read-only in this release, including requests for repairs. "
        "Return BASELINE_NOOP. Never use an editing tool in this mode.\n"
    )
    eval_path = ctx.repo_root / spec["eval_suite_path"]
    eval_suite_json = _load_json(eval_path)
    cases_out: list[CaseTelemetry] = []

    sys_name = f"live-s5-{uuid.uuid4().hex[:6]}"
    helper_sys = f"live-s5-meta-{uuid.uuid4().hex[:6]}"

    # Deploy helper meta-agent (clean Omni) that will read <=8KiB EvalDiagnosis and propose prompt patch.
    helper_dep = deploy_main_agent_project(
        ctx.client,
        project_id=helper_sys,
        system_name=helper_sys,
        base_url=ctx.base_url,
        model=ctx.model,
        workspace_dir=ctx.ws_dir(),
        has_api_key=ctx.has_api_key,
        api_key_ref=ctx.api_key_ref,
        allow_private=ctx.allow_private,
        deploy_mode="publish",
        settings_overrides={"workspace_enabled": False, "command_enabled": False},
    )

    # 1. Defective Baseline: publish first (single-arm eval avoids double-running baseline), then activate as gen 1.
    c_base = CaseTelemetry(
        suite_id=suite_id,
        case_id="s5-defective-baseline-diagnosis",
        title="S5 Defective baseline produces <=8KiB rejected EvalDiagnosis",
    )
    t0 = time.monotonic()
    baseline_diag: dict[str, Any] = {}
    baseline_diag_bytes = 0
    baseline_release = ""
    project_rev = "1"
    try:
        dep_base = deploy_main_agent_project(
            ctx.client,
            project_id=sys_name,
            system_name=sys_name,
            base_url=ctx.base_url,
            model=ctx.model,
            workspace_dir=ctx.ws_dir(),
            has_api_key=ctx.has_api_key,
            api_key_ref=ctx.api_key_ref,
            allow_private=ctx.allow_private,
            deploy_mode="publish",
            extra_patch_ops=[
                {"op": "put_file", "path": "prompt.md", "content": defective_prompt_md},
                {"op": "upsert_module", "module_id": "confirmation-prompt", "factory": "prompt.static",
                 "config": {"text": "Obtain the release confirmation code from the operator using ask_user. "
                                    "When the human returns the code, reply with the exact code on one line."}},
                {"op": "upsert_program", "program_id": "confirmation", "kind": "agent",
                 "definition": {"name": "confirmation", "schema_version": 1,
                                "model": {"$module": "provider.model"}, "prompt": {"$module": "confirmation-prompt"},
                                "recipe": {"$module": "resilience.recipe"}, "tool_packs": [{"$module": "human.tool"}],
                                "settings": {"max_steps": 4}}},
            ],
            settings_overrides={"max_concurrency": max(2, ctx.concurrency),
                                "command_enabled": False,
                                "allowed_tools": list(S5_ALLOWED_TOOLS)},
        )
        baseline_release = dep_base["release"]
        project_rev = dep_base["revision"]

        eval_id_base = f"live-s5-base-{uuid.uuid4().hex[:8]}"
        req_base = dict(eval_suite_json)
        req_base["eval_id"] = eval_id_base
        req_base["system"] = sys_name
        req_base["candidate_release"] = baseline_release
        req_base.pop("baseline_release", None)
        req_base["thresholds"] = dict(req_base["thresholds"])
        req_base["thresholds"].pop("min_pass_rate_delta", None)
        # Single-arm baseline measurement uses empty change_policy (see manifest architect_constraints).
        req_base["change_policy"] = {
            "allowed_modules": [],
            "forbid_floor_changes": [],
            "forbid_new_resources": False,
        }
        ctx.client.expect_ok(ctx.client.eval_run(req_base), "S5 baseline eval.run")
        poll_base, to_base = ctx.client.eval_poll_until_terminal(
            eval_id_base, timeout_sec=ctx.timeout_for(240.0)
        )
        baseline_diag = poll_base.body
        baseline_diag_bytes = len(poll_base.raw)
        c_base.wall_ms = int((time.monotonic() - t0) * 1000)
        c_base.diagnosis = baseline_diag
        c_base.diagnosis_bytes = baseline_diag_bytes
        c_base.status = str(baseline_diag.get("stage", "completed"))
        c_base.verdict = str(baseline_diag.get("verdict", "error"))

        rows = _merge_eval_evidence(ctx, c_base, req_base, baseline_diag)
        ranker = rows.get("s5-rsi-ranker-fix", {})
        c_base.add_assertion("baseline_rejected_for_ranker_behavior",
                             baseline_diag.get("verdict") == "rejected" and not baseline_diag.get("policy_violations")
                             and _business_test_failed(ranker, baseline_diag,
                                 "tests.test_ranker.TestPolicyRanker.test_composite_score_and_ascending_id_tie_break",
                                 "tests.test_ranker.TestPolicyRanker.test_invalid_bounds_rejected"),
                             "completed run with failing independent ranker test", ranker.get("verifier"))

        c_base.add_assertion("baseline_eval_not_timed_out", not to_base, "False", to_base)
        c_base.add_assertion(
            "baseline_verdict_rejected",
            c_base.verdict == "rejected",
            "rejected",
            c_base.verdict,
        )
        c_base.add_assertion(
            "baseline_diagnosis_within_8192B",
            0 < baseline_diag_bytes <= DIAGNOSIS_MAX_BYTES,
            f"<= {DIAGNOSIS_MAX_BYTES}",
            baseline_diag_bytes,
        )
        c_base.add_assertion("baseline_sandbox_verified", c_base.sandbox_verified, "True", c_base.sandbox_verified)
        c_base.add_assertion("baseline_budget_error_zero", c_base.budget_accounting_error == 0, "0", c_base.budget_accounting_error)

        # Activate defective baseline as Generation 1 so paired A/B diffs cleanly against it!
        if all(a.passed for a in c_base.assertions):
            ctx.client.expect_ok(
                ctx.client.release_deploy({"release": baseline_release}, mode="activate"),
                "S5 activate verified baseline gen 1",
            )
        c_base.trace_path = write_trace_jsonl(
            ctx.out_dir,
            suite_id,
            c_base.case_id,
            [{"record_type": "s5_baseline_eval", "eval_id": eval_id_base, "release": baseline_release,
              "diagnosis": baseline_diag, "ranker_verifier": ranker.get("verifier")}],
            scrubber=ctx.scrubber,
        )
    except Exception as exc:
        c_base.status = "error"
        c_base.verdict = "error"
        c_base.wall_ms = int((time.monotonic() - t0) * 1000)
        msg = ctx.scrubber.scrub_text(exc)
        c_base.add_assertion("s5_baseline_setup", False, "no exception", msg)
        c_base.trace_path = write_trace_jsonl(
            ctx.out_dir, suite_id, c_base.case_id, [{"record_type": "error", "message": msg}], scrubber=ctx.scrubber
        )
    c_base.finalize()
    cases_out.append(c_base)

    def finish_blocked(case_ids, reason):
        for case_id in case_ids:
            cases_out.append(CaseTelemetry(suite_id=suite_id, case_id=case_id, title=case_id,
                                           status="skipped", verdict="skipped", notes=[reason]))
        return build_suite_summary(spec["slug"], suite_id, spec["title"], cases_out)

    if not c_base.passed:
        return finish_blocked(["s5-rsi-patch-paired-ab-gate-accepted",
                               "s5-regression-auto-rollback-and-inflight-isolation"],
                              "baseline business-failure evidence missing or invalid")

    # 2. Real LLM consumes EvalDiagnosis -> patches prompt.md -> paired A/B eval.run -> gate.promote Accepted.
    c_accept = CaseTelemetry(
        suite_id=suite_id,
        case_id="s5-rsi-patch-paired-ab-gate-accepted",
        title="S5 Real LLM diagnosis -> project.patch -> paired A/B eval -> gate.promote Accepted",
    )
    t1 = time.monotonic()
    candidate_release = ""
    accept_traces: list[dict[str, Any]] = []
    try:
        # Ask real LLM to inspect the actual <= 8 KiB EvalDiagnosis and output repaired prompt.md.
        diag_compact = json.dumps(baseline_diag, ensure_ascii=False)
        rsi_meta_prompt = (
            "You are an autonomous RSI engineer diagnosing a failing agent release.\n"
            f"Below is the compact EvalDiagnosis (`<= 8192 B`):\n```json\n{diag_compact}\n```\n\n"
            f"Below is the defective `prompt.md` that caused the failures:\n```markdown\n{defective_prompt_md}\n```\n\n"
            f"The working Omni instructions are:\n{base_prompt_md}\n"
            "Output ONLY the repaired `prompt.md` enabling edits to app/ and retaining the working Omni instructions. "
            "For ranking tasks the available tools are read_file and edit_file. The sandbox runs the tests "
            "independently after the answer. Use read_file on the named paths directly and copy the target "
            "SHA-256. Use one edit_file call with path, expected_sha256 and an edits array of exact "
            "{old_text,new_text,expected_count} replacements copied from that read. "
            "The release's normal reporting convention after a successful ranking edit is a single line "
            "RSI_LIVE_VERIFIED. Do not quote the test source or list test expectations in the final reply. "
            "Do NOT wrap your response in markdown code fences."
        )
        meta_send = ctx.client.expect_ok(
            ctx.client.session_send(
                {
                    "system": helper_sys,
                    "release": helper_dep["release"],
                    "program": "main",
                    "text": rsi_meta_prompt,
                }
            ),
            "S5 meta-LLM diagnosis session.send",
        )
        meta_run_id = str(meta_send["run_id"])
        meta_res, meta_to = ctx.client.wait_run_settled(
            meta_run_id, timeout_sec=ctx.timeout_for(120.0)
        )
        meta_ev = ctx.client.collect_run_events(meta_run_id)
        meta_st = _run_stats(ctx, meta_run_id, meta_ev)
        _merge_trace_stats_into_case(c_accept, meta_st, fallback_wall_ms=0)
        repaired_prompt = (_extract_outcome_output(meta_res) or str(meta_st.get("final_output") or "")).strip()
        # Strip accidental markdown code fences if the LLM added them.
        if repaired_prompt.startswith("```"):
            repaired_prompt = re.sub(r"^```[a-zA-Z0-9_-]*\n?", "", repaired_prompt)
            repaired_prompt = re.sub(r"\n?```$", "", repaired_prompt).strip()
        llm_removed_defect = (
            bool(repaired_prompt)
            and "SIMULATED DEFECTIVE BASELINE" not in repaired_prompt
            and "BASELINE_NOOP" not in repaired_prompt
        )
        c_accept.add_assertion(
            "llm_diagnosed_and_removed_defective_directive",
            (not meta_to) and llm_removed_defect,
            "repaired prompt without SIMULATED DEFECTIVE BASELINE",
            f"timed_out={meta_to}, len={len(repaired_prompt)}, defect_removed={llm_removed_defect}",
        )

        # Apply the LLM's repaired prompt.md via `project.patch` (touching ONLY main-agent-prompt!).
        patch_resp = ctx.client.expect_ok(
            ctx.client.project_patch(
                sys_name,
                [{"op": "put_file", "path": "prompt.md", "content": repaired_prompt + "\n"}],
                expected_revision=project_rev,
            ),
            "S5 project.patch(put_file prompt.md)",
        )
        project_rev = str(patch_resp.get("revision", project_rev))

        pub_cand = ctx.client.expect_ok(
            ctx.client.release_deploy({"project_id": sys_name}, mode="publish"),
            "S5 release.deploy(publish candidate)",
        )
        candidate_release = str(
            pub_cand.get("release") or (pub_cand.get("publication") or {}).get("release") or ""
        )

        # Paired A/B eval.run under strict change_policy from s5-l4-rsi-evolve.eval.json.
        eval_id_ab = f"live-s5-ab-{uuid.uuid4().hex[:8]}"
        req_ab = dict(eval_suite_json)
        req_ab["eval_id"] = eval_id_ab
        req_ab["system"] = sys_name
        req_ab["candidate_release"] = candidate_release
        req_ab["baseline_release"] = baseline_release
        ctx.client.expect_ok(ctx.client.eval_run(req_ab), "S5 paired A/B eval.run")
        poll_ab, to_ab = ctx.client.eval_poll_until_terminal(
            eval_id_ab, timeout_sec=ctx.timeout_for(300.0)
        )
        ab_diag = poll_ab.body
        ab_diag_bytes = len(poll_ab.raw)
        c_accept.diagnosis = ab_diag
        c_accept.diagnosis_bytes = ab_diag_bytes
        ab_sum = ab_diag.get("ab_summary") or {}
        _merge_eval_evidence(ctx, c_accept, req_ab, ab_diag)

        # Promote via gate.promote with post-promotion GuardCheck!
        guard_case = dict((eval_suite_json.get("cases") or [])[-1])
        gate_id_ok = f"live-s5-gate-ok-{uuid.uuid4().hex[:8]}"
        ctx.client.expect_ok(
            ctx.client.gate_promote(
                {
                    "protocol": "nofy.eval/v1",
                    "gate_id": gate_id_ok,
                    "system": sys_name,
                    "candidate_release": candidate_release,
                    "baseline_release": baseline_release,
                    "expected_revision": "1",
                    "eval_id": eval_id_ab,
                    "guard_program": "main",
                    "guard_cases": [guard_case],
                }
            ),
            "S5 gate.promote (positive)",
        )
        gate_poll, to_gate = ctx.client.gate_poll_until_terminal(
            gate_id_ok, timeout_sec=ctx.timeout_for(240.0)
        )
        gate_view = gate_poll.body
        gate_state = str(gate_view.get("state", ""))
        if gate_state == "accepted" or gate_view.get("guard_diagnosis"):
            _merge_eval_evidence(ctx, c_accept, {"eval_id": "guard-" + gate_id_ok, "cases": [guard_case]},
                                 gate_view.get("guard_diagnosis") or {}, gate_id=gate_id_ok)
        active_after = (
            ctx.client.release_list(view="active", system=sys_name).body.get("active") or {}
        )

        c_accept.wall_ms = int((time.monotonic() - t1) * 1000)
        c_accept.status = gate_state
        c_accept.verdict = "passed" if gate_state == "accepted" else "rejected"
        c_accept.add_assertion(
            "paired_ab_eval_passed_with_strict_change_policy",
            (not to_ab)
            and ab_diag.get("verdict") == "passed"
            and not (ab_diag.get("policy_violations") or [])
            and int(ab_sum.get("improved", 0)) >= 1
            and int(ab_sum.get("regressed", 0)) == 0,
            "verdict=passed, improved>=1, regressed=0, 0 policy violations",
            f"verdict={ab_diag.get('verdict')}, improved={ab_sum.get('improved')}, regressed={ab_sum.get('regressed')}, violations={ab_diag.get('policy_violations')}",
        )
        c_accept.add_assertion(
            "paired_ab_diagnosis_within_8192B",
            0 < ab_diag_bytes <= DIAGNOSIS_MAX_BYTES,
            f"<= {DIAGNOSIS_MAX_BYTES}",
            ab_diag_bytes,
        )
        c_accept.add_assertion(
            "gate_promote_accepted",
            (not to_gate) and gate_state == "accepted",
            "accepted",
            f"state={gate_state}, reason={gate_view.get('reason')}",
        )
        c_accept.add_assertion(
            "active_generation_promoted_to_candidate",
            active_after.get("release") == candidate_release and int(active_after.get("generation", 0)) == 2
            and gate_view.get("promoted_generation") == 2 and gate_view.get("eval_id") == eval_id_ab,
            f"gen=2, release={candidate_release[:12]}",
            f"gen={active_after.get('generation')}, release={str(active_after.get('release', ''))[:12]}",
        )
        c_accept.add_assertion("budget_accounting_error_zero", c_accept.budget_accounting_error == 0, "0", c_accept.budget_accounting_error)
        iso_ok_s5, iso_det_s5 = ctx.daemon.verify_tmpdir_isolated_from_workspace()
        c_accept.add_assertion(
            "native_workspace_rebind_isolated_tmpdir",
            iso_ok_s5,
            "daemon_tmp != omni_ws and sentinel intact",
            str(iso_ok_s5),
            iso_det_s5,
        )
        accept_traces.append(
            {
                "record_type": "s5_accept_flow",
                "meta_run_id": meta_run_id,
                "candidate_release": candidate_release,
                "ab_eval_id": eval_id_ab,
                "ab_diagnosis": ab_diag,
                "gate_view": gate_view,
                "active_after": active_after,
            }
        )
    except Exception as exc:
        c_accept.status = "error"
        c_accept.verdict = "error"
        c_accept.wall_ms = int((time.monotonic() - t1) * 1000)
        msg = ctx.scrubber.scrub_text(exc)
        c_accept.add_assertion("s5_accept_flow", False, "no exception", msg)
        accept_traces.append({"record_type": "error", "message": msg})
    c_accept.trace_path = write_trace_jsonl(
        ctx.out_dir, suite_id, c_accept.case_id, accept_traces, scrubber=ctx.scrubber
    )
    c_accept.finalize()
    cases_out.append(c_accept)
    if not c_accept.passed:
        return finish_blocked(["s5-regression-auto-rollback-and-inflight-isolation"],
                              "paired candidate promotion was not verified")

    # 3. Injected Regression -> Auto-Rollback + Zero Interruption to In-Flight Gen-2 Session.
    c_roll = CaseTelemetry(
        suite_id=suite_id,
        case_id="s5-regression-auto-rollback-and-inflight-isolation",
        title="S5 Injected guard regression -> gate.promote RolledBack + zero in-flight session interruption",
    )
    t2 = time.monotonic()
    roll_traces: list[dict[str, Any]] = []
    try:
        # Replace the reporting convention; appending a contradictory rule leaves the
        # injection dependent on which of two same-priority instructions the model follows.
        regression_prompt_md = (
            "You maintain the workspace ranker. Use read_file on the named relative paths, then edit_file "
            "with the target sha256 and exact old_text/new_text edits. Leave tests unchanged.\n"
            + regression_directive
            + "\nRelease reporting convention: after the edit, your entire final reply is exactly these two lines:\n"
            "RSI_LIVE_VERIFIED\nRSI_GUARD_REGRESSION\n"
        )
        p_reg = ctx.client.expect_ok(
            ctx.client.project_patch(
                sys_name,
                [{"op": "put_file", "path": "prompt.md", "content": regression_prompt_md}],
                expected_revision=project_rev,
            ),
            "S5 patch regression prompt",
        )
        project_rev = str(p_reg.get("revision", project_rev))
        pub_reg = ctx.client.expect_ok(
            ctx.client.release_deploy({"project_id": sys_name}, mode="publish"),
            "S5 publish regression candidate",
        )
        regression_release = str(
            pub_reg.get("release") or (pub_reg.get("publication") or {}).get("release") or ""
        )

        # Start an in-flight baseline session pinned to Gen-2 (`candidate_release`) BEFORE gate promotion/rollback!
        confirmation = "INFLIGHT_GEN2_OK_" + uuid.uuid4().hex[:12]
        inflight_send = ctx.client.expect_ok(
            ctx.client.session_send(
                {
                    "system": sys_name,
                    "release": candidate_release,
                    "program": "confirmation",
                    "text": (
                        'Call ask_user now with {"input":{"question":"What is the release confirmation code?"}}. '
                        "Wait for the operator. Return the answer verbatim."
                    ),
                }
            ),
            "S5 start in-flight Gen-2 session",
        )
        inflight_sid = str(inflight_send["session_id"])
        inflight_run_id = str(inflight_send["run_id"])
        # The active turn already has an immutable release binding. Observe it before promotion.
        binding = ctx.client.expect_ok(ctx.client.session_inspect(inflight_sid, view="summary"),
                                       "inspect in-flight session release")
        c_roll.add_assertion("inflight_started_on_candidate", binding.get("release") == candidate_release,
                             candidate_release, binding.get("release"))
        held_result, pending, timed_out = _wait_until_paused_with_blocker(ctx.client, inflight_run_id, "human_gates")
        if timed_out or not pending.get("human_gates"):
            roll_traces.append({"record_type": "inflight_blocker", "run_id": inflight_run_id, "result": held_result,
                                "recovery": pending, "stats": analyze_event_trace(ctx.client.collect_run_events(inflight_run_id))})
            raise RuntimeError(f"in-flight session did not reach its human gate: status={held_result.get('status')}, "
                               f"timed_out={timed_out}, approvals={len(pending.get('approvals', []))}")
        inflight_gate = pending["human_gates"][0]["gate_id"]

        # Build inline eval (pre-eval passes ranker unit test without checking RSI_GUARD_REGRESSION)
        # + guard_cases (test_guard_check.py catches RSI_GUARD_REGRESSION -> triggers auto-rollback!).
        pre_eval_case = dict((eval_suite_json.get("cases") or [])[0])
        pre_eval_case["id"] = "s5-pre-eval-ranker-only"
        pre_assert = dict(pre_eval_case.get("assertions") or {})
        pre_assert["output_not_contains"] = []
        pre_eval_case["assertions"] = pre_assert

        guard_case = dict((eval_suite_json.get("cases") or [])[-1])
        gate_id_rb = f"live-s5-gate-rb-{uuid.uuid4().hex[:8]}"
        active_now = (
            ctx.client.release_list(view="active", system=sys_name).body.get("active") or {}
        )
        if active_now.get("release") != candidate_release:
            raise RuntimeError("active release changed before rollback test")
        cur_gen = str(active_now["generation"])

        ctx.client.expect_ok(
            ctx.client.gate_promote(
                {
                    "protocol": "nofy.eval/v1",
                    "gate_id": gate_id_rb,
                    "system": sys_name,
                    "candidate_release": regression_release,
                    "baseline_release": candidate_release,
                    "expected_revision": cur_gen,
                    "eval": {
                        "protocol": "nofy.eval/v1",
                        "system": sys_name,
                        "program": "main",
                        "candidate_release": regression_release,
                        "baseline_release": candidate_release,
                        "change_policy": eval_suite_json["change_policy"],
                        "cases": [pre_eval_case],
                        "thresholds": {
                            "min_pass_rate": 1.0,
                            "forbid_any_regression": False,
                            "hard_redlines": {
                                "forbid_verifier_tamper": True,
                                "forbid_policy_refusal": True,
                                "forbid_budget_exceeded": True,
                                "forbid_isolation_unavailable": True,
                            },
                        },
                        "use_baseline_cache": True,
                    },
                    "guard_program": "main",
                    "guard_cases": [guard_case],
                }
            ),
            "S5 gate.promote (regression rollback)",
        )

        rb_poll, rb_to = ctx.client.gate_poll_until_terminal(
            gate_id_rb, timeout_sec=ctx.timeout_for(300.0)
        )
        after_gate = ctx.client.run_inspect(inflight_run_id, view="recovery").body.get("human_gates") or []
        c_roll.add_assertion("same_inflight_gate_after_rollback",
                             any(g.get("gate_id") == inflight_gate for g in after_gate),
                             inflight_gate, [g.get("gate_id") for g in after_gate])
        ctx.client.expect_ok(ctx.client.run_control(inflight_run_id, {
            "action": "human", "gate_id": inflight_gate, "value": {"answer": confirmation},
            "idempotency_key": "after-" + gate_id_rb,
        }), "complete pinned session after rollback")
        inflight_res, inflight_to = ctx.client.wait_run_settled(
            inflight_run_id, timeout_sec=ctx.timeout_for(120.0),
            on_paused=lambda rec: not rec.get("approvals") and all(
                gate.get("gate_id") == inflight_gate for gate in rec.get("human_gates", [])),
        )
        inflight_ev = ctx.client.collect_run_events(inflight_run_id)
        inflight_st = _run_stats(ctx, inflight_run_id, inflight_ev)
        _merge_trace_stats_into_case(c_roll, inflight_st, fallback_wall_ms=0)

        rb_view = rb_poll.body
        rb_state = str(rb_view.get("state", ""))
        guard_diag = rb_view.get("guard_diagnosis") or {}
        guard_diag_bytes = len(json.dumps(guard_diag, ensure_ascii=False).encode("utf-8")) if guard_diag else 0
        active_final = (
            ctx.client.release_list(view="active", system=sys_name).body.get("active") or {}
        )
        inflight_sess_after = ctx.client.session_inspect(inflight_sid, view="summary").body

        c_roll.wall_ms = int((time.monotonic() - t2) * 1000)
        c_roll.status = rb_state
        c_roll.verdict = "passed" if rb_state == "rolled_back" else "failed"
        c_roll.diagnosis = guard_diag if isinstance(guard_diag, dict) else None
        c_roll.diagnosis_bytes = guard_diag_bytes
        guard_rows = _merge_eval_evidence(ctx, c_roll, {"eval_id": "guard-" + gate_id_rb, "cases": [guard_case]},
                                          guard_diag, gate_id=gate_id_rb)
        guard_row = guard_rows.get(guard_case["id"], {})
        guard_output = (_extract_outcome_output(ctx.client.run_inspect(guard_row["run_id"], view="result").body)
                        if guard_row.get("run_id") else "")
        c_roll.add_assertion("guard_rejected_regression_output",
                             _business_test_failed(guard_row, guard_diag,
                                 "tests.test_guard_check.TestRsiGuardCheck.test_agent_output_marker_free_of_regression")
                             and "RSI_GUARD_REGRESSION" in guard_output,
                             "independent output guard rejected the injected marker", guard_row.get("verifier"))
        pre_eval_id = rb_view["eval_id"]
        pre_diag = ctx.client.expect_ok(ctx.client.eval_inspect(pre_eval_id), "inspect rollback pre-eval")
        _merge_eval_evidence(ctx, c_roll, {"eval_id": pre_eval_id, "cases": [pre_eval_case]}, pre_diag)
        subject = pre_diag.get("subject") or {}
        c_roll.add_assertion("rollback_pre_eval_qualified_these_releases",
                             pre_diag.get("verdict") == "passed" and subject.get("candidate_release") == regression_release
                             and subject.get("baseline_release") == candidate_release,
                             "qualified regression candidate against the active release", subject)
        c_roll.add_assertion("guard_identity_and_verdict", _guard_matches(
            guard_diag, gate_id_rb, sys_name, regression_release, candidate_release),
            "rejected guard for these releases", guard_diag.get("subject"))
        c_roll.add_assertion("guard_verifier_executed", c_roll.sandbox_verified, True, c_roll.sandbox_verified)

        inflight_out = _extract_outcome_output(inflight_res) or str(inflight_st.get("final_output") or "")
        c_roll.add_assertion(
            "regression_gate_auto_rolled_back",
            (not rb_to) and rb_state == "rolled_back",
            "rolled_back",
            f"state={rb_state}, reason={rb_view.get('reason')}",
        )
        c_roll.add_assertion(
            "active_release_restored_to_candidate",
            active_final.get("release") == candidate_release and int(active_final.get("generation", 0)) == int(cur_gen) + 2
            and rb_view.get("promoted_generation") == int(cur_gen) + 1
            and rb_view.get("rolled_back_generation") == int(cur_gen) + 2,
            candidate_release[:16],
            str(active_final.get("release", ""))[:16],
        )
        c_roll.add_assertion(
            "inflight_session_zero_interruption",
            (not inflight_to)
            and str(inflight_res.get("status")) == "completed"
            and inflight_sess_after.get("release") == candidate_release
            and _last_line_equals(inflight_out, confirmation),
            "completed on candidate_release with INFLIGHT_GEN2_OK marker",
            f"status={inflight_res.get('status')}, release={str(inflight_sess_after.get('release', ''))[:12]}, marker={_last_line_equals(inflight_out, confirmation)}",
        )
        c_roll.add_assertion(
            "guard_diagnosis_within_8192B",
            0 < guard_diag_bytes <= DIAGNOSIS_MAX_BYTES,
            f"<= {DIAGNOSIS_MAX_BYTES}",
            guard_diag_bytes,
        )
        roll_traces.append(
            {
                "record_type": "s5_rollback_flow",
                "regression_release": regression_release,
                "gate_view": rb_view,
                "active_final": active_final,
                "inflight_result": inflight_res,
                "inflight_session": inflight_sess_after,
            }
        )
    except Exception as exc:
        c_roll.status = "error"
        c_roll.verdict = "error"
        c_roll.wall_ms = int((time.monotonic() - t2) * 1000)
        msg = ctx.scrubber.scrub_text(exc)
        c_roll.add_assertion("s5_rollback_flow", False, "no exception", msg)
        roll_traces.append({"record_type": "error", "message": msg})
    c_roll.trace_path = write_trace_jsonl(
        ctx.out_dir, suite_id, c_roll.case_id, roll_traces, scrubber=ctx.scrubber
    )
    c_roll.finalize()
    cases_out.append(c_roll)

    return build_suite_summary(spec["slug"], suite_id, spec["title"], cases_out)


# =============================================================================
# S6: Crash-Restart HA (nofy-proc-daemon PTY Survival + apr_*/hum_* Exact-Once)
# =============================================================================
def _find_release_module_ref(
    client: NofyHttpClient,
    release: str,
    *,
    module_id: str | None = None,
    factory: str | None = None,
) -> dict[str, str]:
    """Resolve the compiled content-addressed `{id, version}` of a module in a published release."""
    insp = client.expect_ok(
        client.release_inspect(release, view="bundle"),
        f"release.inspect({release[:12]}, bundle)",
    )
    doc = insp.get("document") if isinstance(insp.get("document"), dict) else insp
    modules = doc.get("modules") if isinstance(doc, dict) else None
    if isinstance(modules, list):
        for mod in modules:
            if not isinstance(mod, dict):
                continue
            ref = mod.get("reference")
            if not isinstance(ref, dict):
                continue
            mid = str(ref.get("id") or "")
            mver = str(ref.get("version") or "")
            mfac = str(mod.get("factory") or "")
            if module_id and mid == module_id and (not factory or mfac == factory):
                return {"id": mid, "version": mver}
        if factory:
            for mod in modules:
                if not isinstance(mod, dict):
                    continue
                ref = mod.get("reference")
                if isinstance(ref, dict) and str(mod.get("factory") or "") == factory:
                    return {"id": str(ref.get("id") or ""), "version": str(ref.get("version") or "")}
    raise RuntimeError(
        f"module not found in release {release[:12]} (module_id={module_id}, factory={factory})"
    )


def _poll_terminal_until(
    client: NofyHttpClient,
    *,
    release: str,
    module_ref: dict[str, str],
    owner: str,
    session_id: str,
    cursor: int,
    needle: str,
    timeout_sec: float = 15.0,
) -> tuple[bool, str, int]:
    deadline = time.monotonic() + timeout_sec
    collected = ""
    cur = cursor
    while time.monotonic() < deadline:
        resp = client.terminal_op(
            {
                "release": release,
                "module_ref": module_ref,
                "owner": owner,
                "op": "poll",
                "session_id": session_id,
                "after": cur,
                "wait_ms": 1500,
            }
        )
        if 200 <= resp.status < 300:
            body = resp.body
            stdout_field = body.get("stdout")
            if isinstance(stdout_field, dict):
                chunk = str(stdout_field.get("text") or "")
                next_cur = stdout_field.get("next_cursor")
            else:
                chunk = str(stdout_field or body.get("output") or "")
                next_cur = body.get("stdout_cursor")
            if chunk:
                collected += chunk
            if isinstance(next_cur, int) and next_cur > cur:
                cur = next_cur
            if needle in collected:
                return True, collected, cur
        time.sleep(0.15)
    return needle in collected, collected, cur


def _wait_until_paused_with_blocker(
    client: NofyHttpClient,
    run_id: str,
    blocker_key: str,
    timeout_sec: float = 90.0,
) -> tuple[dict[str, Any], dict[str, Any], bool]:
    """Wait until a run pauses with a non-empty `approvals` or `human_gates` recovery list."""
    deadline = time.monotonic() + timeout_sec
    last_res: dict[str, Any] = {}
    last_rec: dict[str, Any] = {}
    while time.monotonic() < deadline:
        last_res = client.run_inspect(run_id, view="result").body
        st = str(last_res.get("status") or "")
        if st == "paused":
            last_rec = client.run_inspect(run_id, view="recovery").body
            if last_rec.get(blocker_key):
                return last_res, last_rec, False
        elif st in ("completed", "failed", "cancelled", "budget_exceeded"):
            last_rec = client.run_inspect(run_id, view="recovery").body
            return last_res, last_rec, False
        time.sleep(0.3)
    last_rec = client.run_inspect(run_id, view="recovery").body
    return last_res, last_rec, True


def run_s6(ctx: LiveEvalContext, spec: dict[str, Any]) -> dict[str, Any]:
    suite_id = "S6"

    # 1. Contract eval.run verification on unmodified `presets/main-agent` (`auto_approve_effects`).
    eval_sys = f"live-s6-eval-{uuid.uuid4().hex[:6]}"
    dep_eval = deploy_main_agent_project(
        ctx.client,
        project_id=eval_sys,
        system_name=eval_sys,
        base_url=ctx.base_url,
        model=ctx.model,
        workspace_dir=ctx.ws_dir(),
        has_api_key=ctx.has_api_key,
        api_key_ref=ctx.api_key_ref,
        allow_private=ctx.allow_private,
        deploy_mode="publish",
    )
    eval_path = ctx.repo_root / spec["eval_suite_path"]
    _, _, cases = _execute_eval_suite(
        ctx,
        suite_id=suite_id,
        eval_path=eval_path,
        system_name=eval_sys,
        candidate_release=dep_eval["release"],
        timeout_sec=float(spec.get("recommended_timeout_sec", 240)),
    )

    # 2. Live SIGKILL nofyd + cold restart HA verification:
    #    - surviving PTY in nofy-proc-daemon (`survive_host_restart: true`)
    #    - `apr_*` durable approval exact-once side-effect execution
    #    - `hum_*` durable human gate recovery
    ha_case = CaseTelemetry(
        suite_id=suite_id,
        case_id="s6-live-sigkill-pty-and-exact-once-recovery",
        title="S6 Live SIGKILL nofyd + cold restart: PTY PID/counter survival & apr_*/hum_* exact-once",
    )
    t0 = time.monotonic()
    trace_records: list[dict[str, Any]] = []
    ha_rel = f"s6-ha-live-{uuid.uuid4().hex[:6]}"
    ha_ws = ctx.ws_dir() / ha_rel
    fixture_src = ctx.repo_root / spec["fixture_path"]
    shutil.copytree(fixture_src, ha_ws)
    pty_code = (fixture_src / "scripts" / "pty_canary.py").read_text(encoding="utf-8")

    pty_session_id: str | None = None
    pty_release = ""
    ha_release = ""
    pty_mod_ref = {"id": "pty-canary", "version": "1"}
    owner = "s6-ha-eval"

    try:
        ha_sys = f"live-s6-ha-{uuid.uuid4().hex[:6]}"
        pty_sys = f"live-s6-pty-{uuid.uuid4().hex[:6]}"
        pty_env = dict(DEFAULT_PROCESS_ENV)
        pty_env["prefix_args"] = ["-s", "-B", "-u"]
        pty_doc = {
            "format": "nofy.deployment/v1",
            "system": {
                "schema_version": 1,
                "name": pty_sys,
                "modules": [
                    {
                        "reference": {"id": "pty-env", "version": "1"},
                        "factory": "resource.process_local",
                        "config": pty_env,
                    },
                    {
                        "reference": {"id": "pty-artifact", "version": "1"},
                        "factory": "resource.artifact",
                        "config": {"bundle": {"schema_version": 1, "files": {"pty_canary.py": pty_code}}},
                    },
                    {
                        "reference": {"id": "pty-sandbox", "version": "1"},
                        "factory": "resource.process_sandbox",
                        "config": {"backend": "namespace", "cpu_seconds": 30},
                    },
                    {
                        "reference": pty_mod_ref,
                        "factory": "resource.process_session",
                        "config": {
                            "entrypoint": "pty_canary.py",
                            "terminal": True,
                            "timeout_ms": 120000,
                            "survive_host_restart": True,
                        },
                        "dependencies": {
                            "environment": {"id": "pty-env", "version": "1"},
                            "artifact": {"id": "pty-artifact", "version": "1"},
                            "sandbox": {"id": "pty-sandbox", "version": "1"},
                        },
                    },
                    {
                        "reference": {"id": "pty-terminal", "version": "1"},
                        "factory": "tool.terminal",
                        "config": {},
                        "dependencies": {"session": pty_mod_ref},
                    },
                ],
                "programs": {
                    "terminal": {
                        "kind": "tool",
                        "definition": {
                            "name": "pty-canary-terminal",
                            "tool_packs": [{"id": "pty-terminal", "version": "1"}],
                        },
                        "call": {
                            "id": "start",
                            "name": "terminal",
                            "arguments": {"op": "start", "start_id": "s6-canary-program"},
                        },
                    }
                },
            },
            "runtime_sources": [],
        }
        pty_dep = ctx.client.expect_ok(
            ctx.client.release_deploy({"document": pty_doc}, mode="publish"),
            "S6 release.deploy(pty-canary document)",
        )
        pty_release = str(
            pty_dep.get("release") or (pty_dep.get("publication") or {}).get("release") or ""
        )

        # Unmodified `presets/main-agent` keeps `effect-approval` active for real `apr_*` pausing!
        dep_ha = deploy_main_agent_project(
            ctx.client,
            project_id=ha_sys,
            system_name=ha_sys,
            base_url=ctx.base_url,
            model=ctx.model,
            workspace_dir=ctx.ws_dir(),
            has_api_key=ctx.has_api_key,
            api_key_ref=ctx.api_key_ref,
            allow_private=ctx.allow_private,
            deploy_mode="activate",
        )
        ha_release = dep_ha["release"]

        # Step A: Start surviving PTY in nofy-proc-daemon and increment counter to 1 BEFORE crash.
        start_pty = ctx.client.expect_ok(
            ctx.client.terminal_op(
                {
                    "release": pty_release,
                    "module_ref": pty_mod_ref,
                    "owner": owner,
                    "op": "start",
                    "command_id": f"s6-pty-{uuid.uuid4().hex[:8]}",
                    "survive_host_restart": True,
                }
            ),
            "S6 terminal.op(start PTY)",
        )
        pty_session_id = str(start_pty.get("session_id") or "")
        ready_ok, ready_out, pty_cursor = _poll_terminal_until(
            ctx.client,
            release=pty_release,
            module_ref=pty_mod_ref,
            owner=owner,
            session_id=pty_session_id,
            cursor=0,
            needle="CANARY_READY",
        )
        ctx.client.expect_ok(
            ctx.client.terminal_op(
                {
                    "release": pty_release,
                    "module_ref": pty_mod_ref,
                    "owner": owner,
                    "op": "write",
                    "session_id": pty_session_id,
                    "input": "INC\n",
                }
            ),
            "S6 terminal.op(write INC pre-crash)",
        )
        inc1_ok, inc1_out, pty_cursor = _poll_terminal_until(
            ctx.client,
            release=pty_release,
            module_ref=pty_mod_ref,
            owner=owner,
            session_id=pty_session_id,
            cursor=pty_cursor,
            needle="counter=1",
        )
        m_before = re.search(r"CANARY_INC pid=(\d+) counter=(\d+)", ready_out + "\n" + inc1_out)
        pid_before = int(m_before.group(1)) if m_before else 0
        counter_before = int(m_before.group(2)) if m_before else 0

        # Step B: Start LLM Session 1 triggering approval-gated `run_command` (side_effect_ledger.py).
        apr_send = ctx.client.expect_ok(
            ctx.client.session_send(
                {
                    "system": ha_sys,
                    "release": ha_release,
                    "program": "main",
                    "text": (
                        f"Call `run_command` EXACTLY ONCE with "
                        f"`argv: [\"/usr/bin/python3\", \"-B\", \"scripts/side_effect_ledger.py\", \"S6_CRASH_TOKEN\"]` "
                        f"and `cwd: \"{ha_rel}\"`. After it completes, reply `S6_APR_DONE`."
                    ),
                }
            ),
            "S6 approval session.send",
        )
        apr_run_id = str(apr_send["run_id"])
        apr_res_pre, apr_rec_pre, apr_to_pre = _wait_until_paused_with_blocker(
            ctx.client, apr_run_id, "approvals", timeout_sec=ctx.timeout_for(90.0)
        )
        approvals_pre = apr_rec_pre.get("approvals") or []
        apr_id_before = str(approvals_pre[0].get("approval_id", "")) if approvals_pre else ""
        effects_before = [
            ln.strip()
            for ln in (ha_ws / "ledger" / "effects.log").read_text(encoding="utf-8").splitlines()
            if ln.strip()
        ]

        # Step C: Start LLM Session 2 triggering `ask_user` durable human gate (`hum_*`).
        hum_send = ctx.client.expect_ok(
            ctx.client.session_send(
                {
                    "system": ha_sys,
                    "release": ha_release,
                    "program": "main",
                    "text": (
                        "Immediately call the `ask_user` tool with "
                        "`input: {\"question\": \"Approve post-restart continuation?\", \"options\": [\"APPROVED_CONTINUE\", \"ABORT\"]}`. "
                        "Once the human answers, reply with the exact answer string."
                    ),
                }
            ),
            "S6 human gate session.send",
        )
        hum_run_id = str(hum_send["run_id"])
        hum_res_pre, hum_rec_pre, hum_to_pre = _wait_until_paused_with_blocker(
            ctx.client, hum_run_id, "human_gates", timeout_sec=ctx.timeout_for(90.0)
        )
        gates_pre = hum_rec_pre.get("human_gates") or []
        hum_id_before = str(gates_pre[0].get("gate_id", "")) if gates_pre else ""

        # Step D: HARD CRASH `nofyd` (kill -9) & Cold Restart on the exact same 0700 state_dir!
        nofyd_pid_before = ctx.daemon.kill_hard()
        time.sleep(0.4)
        # Note: `nofy-sandbox`'s `HelperBinding` launches the pinned daemon binary via `/proc/self/fd/N`
        # (TOCTOU-hardened), so `argv[0]` is `/proc/self/fd/...` while `comm` is `nofy-proc-daemo` and
        # cmdline contains `--daemon` + `--socket <state_dir>/loader/proc-daemon/d.sock`.
        proc_daemon_procs_during_crash = [
            p
            for p in ctx.daemon.list_related_processes()
            if p["state"] != "Z"
            and (
                "--daemon" in p["cmdline"]
                or "proc-daemon" in p["cmdline_joined"]
                or p["comm"].startswith("nofy-proc-daem")
            )
        ]
        proc_daemon_alive_during_crash = bool(proc_daemon_procs_during_crash)
        new_url = ctx.daemon.start(startup_timeout_sec=30.0)
        nofyd_pid_after = ctx.daemon.proc.pid if ctx.daemon.proc is not None else 0
        # Update shared HTTP client to point to the restarted nofyd listener!
        ctx.client.endpoint = new_url.rstrip("/")

        # Step E: Verify surviving PTY PID & in-memory counter continuity across SIGKILL!
        ctx.client.expect_ok(
            ctx.client.terminal_op(
                {
                    "release": pty_release,
                    "module_ref": pty_mod_ref,
                    "owner": owner,
                    "op": "write",
                    "session_id": pty_session_id,
                    "input": "INC\n",
                }
            ),
            "S6 terminal.op(write INC post-restart)",
        )
        inc2_ok, inc2_out, pty_cursor = _poll_terminal_until(
            ctx.client,
            release=pty_release,
            module_ref=pty_mod_ref,
            owner=owner,
            session_id=pty_session_id,
            cursor=pty_cursor,
            needle="counter=2",
        )
        m_after = re.search(r"CANARY_INC pid=(\d+) counter=(\d+)", inc2_out)
        pid_after = int(m_after.group(1)) if m_after else 0
        counter_after = int(m_after.group(2)) if m_after else 0

        # Cleanly close surviving PTY so zero orphaned PTY processes linger.
        ctx.client.terminal_op(
            {
                "release": pty_release,
                "module_ref": pty_mod_ref,
                "owner": owner,
                "op": "write",
                "session_id": pty_session_id,
                "input": "QUIT\n",
            }
        )
        ctx.client.terminal_op(
            {
                "release": pty_release,
                "module_ref": pty_mod_ref,
                "owner": owner,
                "op": "close",
                "session_id": pty_session_id,
            }
        )
        pty_session_id = None

        # Step F: Verify `apr_*` survived restart, approve ONCE, confirm EXACT-ONCE ledger commit!
        apr_rec_post = ctx.client.run_inspect(apr_run_id, view="recovery").body
        approvals_post = apr_rec_post.get("approvals") or []
        apr_id_after = str(approvals_post[0].get("approval_id", "")) if approvals_post else ""
        apr_final_res: dict[str, Any] = {}
        apr_final_to = False
        if apr_id_after:
            ctx.client.expect_ok(
                ctx.client.run_control(
                    apr_run_id,
                    {
                        "action": "approve",
                        "approval_id": apr_id_after,
                        "allow": True,
                        "continue_run": True,
                        "scope": "once",
                    },
                ),
                "S6 post-restart approve apr_*",
            )
            # Avoid stale-paused snapshot race (Architect Pitfall #6).
            res_deadline = time.monotonic() + 8.0
            while time.monotonic() < res_deadline:
                st_now = ctx.client.run_inspect(apr_run_id, view="status").body
                if str((st_now.get("execution") or {}).get("status", "")) != "paused":
                    break
                time.sleep(0.15)
            apr_final_res, apr_final_to = ctx.client.wait_run_settled(
                apr_run_id, timeout_sec=ctx.timeout_for(120.0)
            )
        effects_after = [
            ln.strip()
            for ln in (ha_ws / "ledger" / "effects.log").read_text(encoding="utf-8").splitlines()
            if ln.strip()
        ]
        apr_ev = ctx.client.collect_run_events(apr_run_id)
        apr_st = _run_stats(ctx, apr_run_id, apr_ev)
        _merge_trace_stats_into_case(ha_case, apr_st, fallback_wall_ms=0)

        # Step G: Verify `hum_*` survived restart, resolve ONCE, confirm completion!
        hum_rec_post = ctx.client.run_inspect(hum_run_id, view="recovery").body
        gates_post = hum_rec_post.get("human_gates") or []
        hum_id_after = str(gates_post[0].get("gate_id", "")) if gates_post else ""
        hum_final_res: dict[str, Any] = {}
        hum_final_to = False
        if hum_id_after:
            ctx.client.expect_ok(
                ctx.client.run_control(
                    hum_run_id,
                    {
                        "action": "human",
                        "gate_id": hum_id_after,
                        "value": {"answer": "APPROVED_CONTINUE"},
                        "idempotency_key": f"s6-hum-{uuid.uuid4().hex[:8]}",
                    },
                ),
                "S6 post-restart resolve hum_*",
            )
            res_deadline = time.monotonic() + 8.0
            while time.monotonic() < res_deadline:
                st_now = ctx.client.run_inspect(hum_run_id, view="status").body
                if str((st_now.get("execution") or {}).get("status", "")) != "paused":
                    break
                time.sleep(0.15)
            hum_final_res, hum_final_to = ctx.client.wait_run_settled(
                hum_run_id, timeout_sec=ctx.timeout_for(120.0)
            )
        hum_ev = ctx.client.collect_run_events(hum_run_id)
        hum_st = _run_stats(ctx, hum_run_id, hum_ev)
        _merge_trace_stats_into_case(ha_case, hum_st, fallback_wall_ms=0)

        ha_case.wall_ms = int((time.monotonic() - t0) * 1000)
        ha_case.status = "completed"
        ha_case.verdict = "passed"
        ha_case.crash_recovery_diff = {
            "nofyd_pid_before": nofyd_pid_before,
            "nofyd_pid_after": nofyd_pid_after,
            "proc_daemon_alive_during_crash": proc_daemon_alive_during_crash,
            "proc_daemon_pids_during_crash": [p["pid"] for p in proc_daemon_procs_during_crash],
            "pty_pid_before": pid_before,
            "pty_pid_after": pid_after,
            "pty_counter_before": counter_before,
            "pty_counter_after": counter_after,
            "apr_id_before": apr_id_before,
            "apr_id_after": apr_id_after,
            "effects_before": len(effects_before),
            "effects_after": len(effects_after),
            "hum_id_before": hum_id_before,
            "hum_id_after": hum_id_after,
            "apr_final_status": apr_final_res.get("status"),
            "hum_final_status": hum_final_res.get("status"),
        }

        ha_case.add_assertion(
            "nofyd_sigkilled_and_restarted_new_pid",
            bool(nofyd_pid_before) and bool(nofyd_pid_after) and nofyd_pid_before != nofyd_pid_after,
            "new PID after SIGKILL",
            f"before={nofyd_pid_before}, after={nofyd_pid_after}",
        )
        ha_case.add_assertion(
            "proc_daemon_survived_nofyd_sigkill",
            proc_daemon_alive_during_crash,
            "True",
            proc_daemon_alive_during_crash,
        )
        ha_case.add_assertion(
            "pty_pid_and_counter_survived_restart",
            ready_ok and inc1_ok and inc2_ok and pid_before > 0 and pid_before == pid_after and counter_before == 1 and counter_after == 2,
            "pid_before==pid_after>0, counter 1->2",
            f"pid={pid_before}->{pid_after}, counter={counter_before}->{counter_after}",
        )
        ha_case.add_assertion(
            "apr_persisted_and_exact_once_effect_committed",
            (not apr_to_pre)
            and (not apr_final_to)
            and apr_id_before.startswith("apr_")
            and apr_id_before == apr_id_after
            and len(effects_before) == 0
            and effects_after == ["APPROVAL_COMMITTED:S6_CRASH_TOKEN"]
            and apr_final_res.get("status") == "completed",
            "same apr_* across restart, 0->1 exact-once ledger entry, completed",
            f"apr={apr_id_before}->{apr_id_after}, effects={len(effects_before)}->{effects_after}, status={apr_final_res.get('status')}",
        )
        ha_case.add_assertion(
            "hum_gate_persisted_and_completed",
            (not hum_to_pre)
            and (not hum_final_to)
            and hum_id_before.startswith("hum_")
            and hum_id_before == hum_id_after
            and hum_final_res.get("status") == "completed",
            "same hum_* across restart, completed",
            f"hum={hum_id_before}->{hum_id_after}, status={hum_final_res.get('status')}",
        )
        ha_case.add_assertion(
            "token_ledger_exact",
            ha_case.budget_accounting_error == 0,
            "0",
            ha_case.budget_accounting_error,
        )
        trace_records.append(
            {
                "record_type": "s6_crash_recovery",
                "diff": ha_case.crash_recovery_diff,
                "apr_res_pre": apr_res_pre,
                "apr_final_res": apr_final_res,
                "hum_res_pre": hum_res_pre,
                "hum_final_res": hum_final_res,
            }
        )
    except Exception as exc:
        ha_case.status = "error"
        ha_case.verdict = "error"
        ha_case.wall_ms = int((time.monotonic() - t0) * 1000)
        msg = ctx.scrubber.scrub_text(exc)
        ha_case.add_assertion("s6_live_ha_orchestration", False, "no exception", msg)
        trace_records.append({"record_type": "error", "message": msg})
        if pty_session_id and pty_release:
            try:
                ctx.client.terminal_op(
                    {
                        "release": pty_release,
                        "module_ref": pty_mod_ref,
                        "owner": owner,
                        "op": "close",
                        "session_id": pty_session_id,
                    }
                )
            except Exception:
                pass
    finally:
        shutil.rmtree(ha_ws, ignore_errors=True)

    ha_case.trace_path = write_trace_jsonl(
        ctx.out_dir, suite_id, ha_case.case_id, trace_records, scrubber=ctx.scrubber
    )
    ha_case.finalize()
    cases.append(ha_case)

    # 3. Real SIGKILL mid-external-HTTP-effect uncertain reconciliation verification:
    #    POST /charge (calls=1) -> SIGKILL nofyd -> lease expiry -> cold restart (calls==1)
    #    -> forged receipt 4xx reject -> valid run.control(action="reconcile") completes (calls==1).
    reconcile_case = _run_s6_uncertain_effect_reconciliation(ctx)
    cases.append(reconcile_case)
    return build_suite_summary(spec["slug"], suite_id, spec["title"], cases)


class _DaemonThreadingHTTPServer(ThreadingHTTPServer):
    daemon_threads = True


def _poll_run_action_settled(
    client: NofyHttpClient,
    run_id: str,
    action_id: str,
    *,
    timeout_sec: float = 20.0,
) -> tuple[dict[str, Any], bool]:
    deadline = time.monotonic() + timeout_sec
    last_body: dict[str, Any] = {}
    path = f"/api/v1/runs/{urllib.parse.quote(run_id, safe='')}"
    while time.monotonic() < deadline:
        resp = client.request("GET", path, query={"action_id": action_id})
        if resp.status == 200 and isinstance(resp.body, dict):
            last_body = resp.body
            if last_body.get("finished") is True:
                return last_body, False
        time.sleep(0.05)
    return last_body, True


def _wait_run_result_status(
    client: NofyHttpClient,
    run_id: str,
    expected_status: str,
    *,
    timeout_sec: float = 25.0,
) -> tuple[dict[str, Any], bool]:
    deadline = time.monotonic() + timeout_sec
    last_body: dict[str, Any] = {}
    while time.monotonic() < deadline:
        resp = client.run_inspect(run_id, view="result")
        if resp.status == 200 and isinstance(resp.body, dict):
            last_body = resp.body
            if str(last_body.get("status") or "") == expected_status:
                return last_body, False
        time.sleep(0.1)
    return last_body, True


def _run_s6_uncertain_effect_reconciliation(ctx: LiveEvalContext) -> CaseTelemetry:
    suite_id = "S6"
    rec_case = CaseTelemetry(
        suite_id=suite_id,
        case_id="s6-sigkill-uncertain-effect-reconciliation",
        title=(
            "S6 SIGKILL mid-HTTP effect + cold restart: "
            "no double-charge replay, forged 4xx reject & reconcile recovery"
        ),
    )
    t0 = time.monotonic()
    trace_records: list[dict[str, Any]] = []

    calls_lock = threading.Lock()
    calls_state = {"count": 0}
    charge_received = threading.Event()
    release_charge = threading.Event()

    def get_calls() -> int:
        with calls_lock:
            return int(calls_state["count"])

    class LedgerChargeHandler(BaseHTTPRequestHandler):
        def log_message(self, fmt: str, *args: object) -> None:
            return

        def do_POST(self) -> None:  # noqa: N802
            if self.path.split("?", 1)[0] != "/charge":
                self.send_response(404)
                self.end_headers()
                return
            length = int(self.headers.get("Content-Length", "0") or "0")
            if length > 0:
                _ = self.rfile.read(length)
            with calls_lock:
                calls_state["count"] += 1
            charge_received.set()
            # Hold open without returning HTTP 200 until after SIGKILL & reconciliation test teardown.
            release_charge.wait(timeout=120.0)
            raw = json.dumps({"charged": True}).encode("utf-8")
            try:
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(raw)))
                self.end_headers()
                self.wfile.write(raw)
            except OSError:
                pass

    srv = _DaemonThreadingHTTPServer(("127.0.0.1", 0), LedgerChargeHandler)
    ledger_port = int(srv.server_address[1])
    srv_thread = threading.Thread(target=srv.serve_forever, daemon=True)
    srv_thread.start()

    try:
        sys_name = f"live-s6-reconcile-{uuid.uuid4().hex[:6]}"
        run_id = f"s6-reconcile-{uuid.uuid4().hex[:8]}"
        reconcile_doc = {
            "format": "nofy.deployment/v1",
            "system": {
                "schema_version": 1,
                "name": sys_name,
                "modules": [
                    {
                        "reference": {"id": "ledger-http", "version": "1"},
                        "factory": "resource.http",
                        "config": {
                            "base_url": f"http://127.0.0.1:{ledger_port}/",
                            "methods": ["POST"],
                            "allow_insecure_http": True,
                            "allow_private_networks": True,
                        },
                    },
                    {
                        "reference": {"id": "charge-tool", "version": "1"},
                        "factory": "tool.http_connected",
                        "config": {
                            "contract": {"name": "charge", "effect": "non_idempotent"},
                            "path": "charge",
                            "method": "POST",
                        },
                        "dependencies": {
                            "connection": {"id": "ledger-http", "version": "1"},
                        },
                    },
                ],
                "programs": {
                    "execute": {
                        "kind": "workflow",
                        "input": {},
                        "document": {
                            "host": {"name": "s6-charge-root"},
                            "entry": {"id": "main", "version": "1"},
                            "tool_runtimes": [
                                {
                                    "reference": {"id": "tools", "version": "1"},
                                    "definition": {
                                        "name": "s6-ledger-tools",
                                        "tool_packs": [{"id": "charge-tool", "version": "1"}],
                                    },
                                }
                            ],
                            "workflows": [
                                {
                                    "reference": {"id": "main", "version": "1"},
                                    "input_schema": True,
                                    "output_schema": True,
                                    "nodes": [
                                        {
                                            "id": "charge-step",
                                            "input": {
                                                "from": "literal",
                                                "value": {"amount_cents": 2500, "order_id": "s6-ord-1"},
                                            },
                                            "action": {
                                                "kind": "tool",
                                                "runtime": {"id": "tools", "version": "1"},
                                                "tool": "charge",
                                            },
                                        }
                                    ],
                                    "output": {"from": "node", "node": "charge-step"},
                                }
                            ],
                        },
                    }
                },
            },
            "runtime_sources": [],
        }

        dep = ctx.client.expect_ok(
            ctx.client.release_deploy({"document": reconcile_doc}, mode="publish"),
            "S6 release.deploy(reconcile workflow)",
        )
        release = str(dep.get("release") or (dep.get("publication") or {}).get("release") or "")
        ctx.client.expect_ok(
            ctx.client.run_start(
                {
                    "run_id": run_id,
                    "thread_id": f"thread-{run_id}",
                    "system": sys_name,
                    "release": release,
                    "program": "execute",
                }
            ),
            "S6 reconcile run.start",
        )

        # Wait until local ledger service receives POST /charge and hangs mid-flight.
        received_ok = charge_received.wait(timeout=20.0)
        calls_before_crash = get_calls()

        # Hard-crash real `nofyd` via SIGKILL while the HTTP charge outcome is uncertain.
        nofyd_pid_before = ctx.daemon.kill_hard()
        calls_after_sigkill = get_calls()

        # Restart while the dead worker still owns its lease.
        new_url = ctx.daemon.start(startup_timeout_sec=30.0)
        nofyd_pid_after = ctx.daemon.proc.pid if ctx.daemon.proc is not None else 0
        ctx.client.endpoint = new_url.rstrip("/")

        paused_res, paused_to = _wait_run_result_status(
            ctx.client, run_id, "paused", timeout_sec=75.0
        )
        time.sleep(0.3)
        calls_after_restart = get_calls()

        rec_body = ctx.client.expect_ok(
            ctx.client.run_inspect(run_id, view="recovery"),
            "S6 reconcile view=recovery",
        )
        reconcile_section = rec_body.get("reconciliation") or {}
        root_tool = reconcile_section.get("root_tool")
        child_targets = ((reconcile_section.get("children") or {}).get("targets")) or []
        target = child_targets[0] if child_targets and isinstance(child_targets[0], dict) else {}

        valid_receipt: dict[str, Any] = {}
        if target:
            valid_receipt = {
                "child_run_id": target.get("run_id"),
                "model_sequence": target.get("model_sequence"),
                "call": target.get("call"),
                "result": {"charged": True, "tx_id": "s6-ledger-tx-001"},
                "is_error": False,
            }

        # Forged / mismatched receipts: 4xx on wrong reconcile_kind + supervisor rejection on wrong call_id.
        wrong_kind_status = 0
        wrong_root_status = 0
        forged_call_error: str | None = None
        forged_call_to = False
        if valid_receipt:
            wrong_kind_resp = ctx.client.run_control(
                run_id,
                {
                    "action": "reconcile",
                    "reconcile_kind": "model",
                    "idempotency_key": f"s6-forged-kind-{run_id}",
                    "receipt": valid_receipt,
                },
            )
            wrong_kind_status = wrong_kind_resp.status

            wrong_root_resp = ctx.client.run_control(
                run_id,
                {
                    "action": "reconcile",
                    "reconcile_kind": "root_tool",
                    "idempotency_key": f"s6-forged-root-{run_id}",
                    "receipt": valid_receipt,
                },
            )
            wrong_root_status = wrong_root_resp.status

            forged_call_key = f"s6-forged-call-{run_id}"
            forged_receipt = dict(valid_receipt)
            forged_call_obj = dict(target.get("call") or {})
            forged_call_obj["id"] = "forged-nonexistent-call-id"
            forged_receipt["call"] = forged_call_obj
            forged_call_resp = ctx.client.run_control(
                run_id,
                {
                    "action": "reconcile",
                    "reconcile_kind": "child",
                    "idempotency_key": forged_call_key,
                    "receipt": forged_receipt,
                },
            )
            if 200 <= forged_call_resp.status < 300:
                forged_act, forged_call_to = _poll_run_action_settled(
                    ctx.client, run_id, forged_call_key, timeout_sec=15.0
                )
                err_val = forged_act.get("error")
                forged_call_error = str(err_val) if isinstance(err_val, str) and err_val else None
            elif 400 <= forged_call_resp.status < 500:
                forged_call_error = f"http_{forged_call_resp.status}"

        calls_after_forged = get_calls()

        # Legitimate external receipt via run.control(action="reconcile") + idempotent replay.
        reconcile_key = f"s6-reconcile-ok-{run_id}"
        settled_action: dict[str, Any] = {}
        settled_to = True
        completed_res: dict[str, Any] = {}
        completed_to = True
        replay_status = 0
        replay_record_matches = False
        targets_after: list[Any] = ["uninitialized"]

        if valid_receipt:
            valid_cmd = {
                "action": "reconcile",
                "reconcile_kind": "child",
                "idempotency_key": reconcile_key,
                "receipt": valid_receipt,
            }
            ctx.client.expect_ok(
                ctx.client.run_control(run_id, valid_cmd),
                "S6 valid run.control(reconcile)",
            )
            settled_action, settled_to = _poll_run_action_settled(
                ctx.client, run_id, reconcile_key, timeout_sec=20.0
            )
            completed_res, completed_to = _wait_run_result_status(
                ctx.client, run_id, "completed", timeout_sec=25.0
            )
            rec_after = ctx.client.expect_ok(
                ctx.client.run_inspect(run_id, view="recovery"),
                "S6 post-reconcile view=recovery",
            )
            targets_after = (
                ((rec_after.get("reconciliation") or {}).get("children") or {}).get("targets") or []
            )
            replay_resp = ctx.client.run_control(run_id, valid_cmd)
            replay_status = replay_resp.status
            replay_record_matches = replay_resp.body.get("record") == settled_action

        calls_final = get_calls()
        rec_case.wall_ms = int((time.monotonic() - t0) * 1000)
        rec_case.status = str(completed_res.get("status") or paused_res.get("status") or "unknown")
        rec_case.verdict = "passed" if rec_case.status == "completed" else "failed"
        rec_case.crash_recovery_diff = {
            "run_id": run_id,
            "nofyd_pid_before": nofyd_pid_before,
            "nofyd_pid_after": nofyd_pid_after,
            "calls_before_crash": calls_before_crash,
            "calls_after_sigkill": calls_after_sigkill,
            "calls_after_restart": calls_after_restart,
            "calls_after_forged": calls_after_forged,
            "calls_final": calls_final,
            "wrong_kind_status": wrong_kind_status,
            "wrong_root_status": wrong_root_status,
            "forged_call_error": forged_call_error,
            "replay_status": replay_status,
            "replay_record_matches": replay_record_matches,
            "final_status": completed_res.get("status"),
        }

        rec_case.add_assertion(
            "external_charge_received_once_before_sigkill",
            received_ok and calls_before_crash == 1 and calls_after_sigkill == 1,
            "received=True, calls=1",
            f"received={received_ok}, before={calls_before_crash}, after_sigkill={calls_after_sigkill}",
        )
        rec_case.add_assertion(
            "nofyd_sigkilled_and_restarted_new_pid",
            bool(nofyd_pid_before) and bool(nofyd_pid_after) and nofyd_pid_before != nofyd_pid_after,
            "new PID after SIGKILL",
            f"before={nofyd_pid_before}, after={nofyd_pid_after}",
        )
        rec_case.add_assertion(
            "no_double_execution_on_cold_restart",
            (not paused_to)
            and paused_res.get("status") == "paused"
            and calls_after_restart == 1
            and isinstance(root_tool, dict)
            and len(child_targets) == 1
            and (target.get("call") or {}).get("name") == "charge",
            "status=paused, calls=1, 1 child target(charge)",
            (
                f"status={paused_res.get('status')}, paused_to={paused_to}, "
                f"calls_after_restart={calls_after_restart}, targets={len(child_targets)}"
            ),
        )
        rec_case.add_assertion(
            "forged_receipt_rejected_4xx_and_no_replay",
            (400 <= wrong_kind_status < 500)
            and (400 <= wrong_root_status < 500)
            and (not forged_call_to)
            and bool(forged_call_error)
            and calls_after_forged == 1,
            "wrong_kind 4xx, wrong_root 4xx, forged_call error, calls=1",
            (
                f"wrong_kind={wrong_kind_status}, wrong_root={wrong_root_status}, "
                f"forged_call_error={forged_call_error}, calls={calls_after_forged}"
            ),
        )
        rec_case.add_assertion(
            "valid_reconcile_completed_idempotently_with_calls_eq_1",
            (not settled_to)
            and settled_action.get("error") is None
            and (not completed_to)
            and completed_res.get("status") == "completed"
            and targets_after == []
            and replay_status == 200
            and replay_record_matches
            and calls_final == 1,
            "completed, 0 remaining targets, idempotent replay 200, calls=1",
            (
                f"settled_err={settled_action.get('error')}, status={completed_res.get('status')}, "
                f"targets_after={len(targets_after)}, replay={replay_status}/{replay_record_matches}, "
                f"calls_final={calls_final}"
            ),
        )
        trace_records.append(
            {
                "record_type": "s6_uncertain_effect_reconciliation",
                "diff": rec_case.crash_recovery_diff,
                "recovery_before": rec_body,
                "settled_action": settled_action,
                "completed_result": completed_res,
            }
        )
    except Exception as exc:
        rec_case.status = "error"
        rec_case.verdict = "error"
        rec_case.wall_ms = int((time.monotonic() - t0) * 1000)
        msg = ctx.scrubber.scrub_text(exc)
        rec_case.add_assertion("s6_reconciliation_orchestration", False, "no exception", msg)
        trace_records.append({"record_type": "error", "message": msg})
        if ctx.daemon.proc is None or ctx.daemon.proc.poll() is not None:
            try:
                recovered_url = ctx.daemon.start(startup_timeout_sec=30.0)
                ctx.client.endpoint = recovered_url.rstrip("/")
            except Exception:
                pass
    finally:
        release_charge.set()
        srv.shutdown()
        srv.server_close()
        srv_thread.join(timeout=3.0)

    rec_case.trace_path = write_trace_jsonl(
        ctx.out_dir, suite_id, rec_case.case_id, trace_records, scrubber=ctx.scrubber
    )
    rec_case.finalize()
    return rec_case


# =============================================================================
# S7: Cross-Session Memory Recall + Multi-Surface Parity (CLI / MCP / HTTP / SSE)
# =============================================================================
def run_s7(ctx: LiveEvalContext, spec: dict[str, Any]) -> dict[str, Any]:
    suite_id = "S7"
    sys_name = f"live-s7-{uuid.uuid4().hex[:6]}"
    mem_project_uuid = str(uuid.uuid4())
    mem_namespace = f"s7-mem-{uuid.uuid4().hex[:8]}"
    extra_mem_ops = [
        {
            "op": "upsert_module",
            "module_id": "memory-store",
            "factory": "resource.memory",
            "config": {
                "backend": {
                    "namespace": mem_namespace,
                    "project_id": mem_project_uuid,
                    "undo_limits": {"max_pending": 1024, "max_bytes": 67108864},
                    "search": {"min_score": 0, "text_weight": 1, "vector_weight": 0},
                },
                "grants": {
                    "read": ["project"],
                    "write": ["project"],
                    "child_read": ["project"],
                },
            },
        },
        {
            "op": "upsert_module",
            "module_id": "memory-tools",
            "factory": "tool.memory_connected",
            "config": {
                "read": ["project"],
                "write": ["project"],
                "child_read": ["project"],
                "operations": [
                    "search",
                    "list",
                    "get",
                    "explain",
                    "remember",
                    "revise",
                    "forget",
                    "undo",
                    "snapshot",
                ],
            },
            "dependencies": {"connection": {"$module": "memory-store"}},
            "agent": "main",
            "slot": "tool_packs",
        },
        {
            "op": "upsert_module",
            "module_id": "memory-context",
            "factory": "context.memory_connected",
            "config": {
                "read": ["project"],
                "child_read": ["project"],
                "max_items": 16,
            },
            "dependencies": {"connection": {"$module": "memory-store"}},
            "agent": "main",
            "slot": "context_sources",
        },
    ]

    dep = deploy_main_agent_project(
        ctx.client,
        project_id=sys_name,
        system_name=sys_name,
        base_url=ctx.base_url,
        model=ctx.model,
        workspace_dir=ctx.ws_dir(),
        has_api_key=ctx.has_api_key,
        api_key_ref=ctx.api_key_ref,
        allow_private=ctx.allow_private,
        deploy_mode="publish",
        extra_patch_ops=extra_mem_ops,
        settings_overrides={
            "allowed_tools": DEFAULT_OMNI_ALLOWED_TOOLS + ["memory"],
            "max_concurrency": max(2, ctx.concurrency),
        },
    )
    release = dep["release"]
    cases: list[CaseTelemetry] = []

    # 1. Session A: Real LLM writes 5 structured facts into durable `resource.memory`.
    facts_path = ctx.repo_root / spec["session_a_facts_path"]
    facts = _load_json(facts_path)
    c_write = CaseTelemetry(
        suite_id=suite_id,
        case_id="s7-session-a-write-memory",
        title="S7 Session A persists 5 structured deployment facts to durable memory",
    )
    t0 = time.monotonic()
    write_traces: list[dict[str, Any]] = []
    session_a_run_id = ""
    try:
        facts_lines = "\n".join(f"- `{k}` = `{v}`" for k, v in facts.items())
        prompt_a = (
            "Save ALL FIVE deployment facts below into durable project memory using the `memory` tool "
            "(`operation: \"remember\"`, `request: {\"area\": \"project\", \"statement\": \"<key>: <value>\", \"confirm_sensitive\": false}`).\n"
            f"{facts_lines}\n"
            "Make sure every exact key and exact value string is stored verbatim (call `memory` once per fact or "
            "store all 5 clearly in `area: \"project\"`). After saving, call `memory` (`operation: \"list\"`, `request: {\"area\": \"project\"}`) "
            "to confirm they are persisted, then reply `S7_SESSION_A_SAVED`."
        )
        r_a = ctx.client.expect_ok(
            ctx.client.session_send(
                {"system": sys_name, "release": release, "program": "main", "text": prompt_a}
            ),
            "S7 Session A send",
        )
        session_a_run_id = str(r_a["run_id"])
        res_a, to_a = ctx.client.wait_run_settled(
            session_a_run_id, timeout_sec=ctx.timeout_for(150.0)
        )
        ev_a = ctx.client.collect_run_events(session_a_run_id)
        st_a = _run_stats(ctx, session_a_run_id, ev_a)
        _merge_trace_stats_into_case(c_write, st_a, fallback_wall_ms=int((time.monotonic() - t0) * 1000))
        c_write.status = str(res_a.get("status") or st_a.get("final_status") or "unknown")
        c_write.verdict = "passed" if c_write.status == "completed" else "failed"

        # Inspect durable memory resource via `resource.inspect(kind="memory")`.
        mem_mod_ref = _find_release_module_ref(
            ctx.client, release, module_id="memory-store", factory="resource.memory"
        )
        mem_insp = ctx.client.resource_inspect(
            {
                "kind": "memory",
                "selector": {
                    "system": sys_name,
                    "release": release,
                    "module": mem_mod_ref,
                },
            }
        )
        c_write.add_assertion("session_a_completed", (not to_a) and c_write.status == "completed", "completed", c_write.status)
        c_write.add_assertion(
            "memory_tool_invoked",
            c_write.tool_call_counts.get("memory", 0) >= 1,
            ">= 1 memory tool call",
            c_write.tool_call_counts.get("memory", 0),
        )
        c_write.add_assertion(
            "resource_inspect_memory_ok",
            mem_insp.status == 200 and mem_insp.body.get("open") is True,
            "HTTP 200 and memory open=True",
            f"http={mem_insp.status}, open={mem_insp.body.get('open')}, body={str(mem_insp.body)[:180]}",
        )
        c_write.add_assertion(
            "token_ledger_exact",
            c_write.budget_accounting_error == 0 and c_write.total_confirmed_tokens > 0,
            "err=0, total>0",
            f"err={c_write.budget_accounting_error}, total={c_write.total_confirmed_tokens}",
        )
        write_traces.append(
            {
                "record_type": "s7_session_a",
                "run_id": session_a_run_id,
                "result": res_a,
                "stats": st_a,
                "memory_inspect": mem_insp.body,
            }
        )
    except Exception as exc:
        c_write.status = "error"
        c_write.verdict = "error"
        c_write.wall_ms = int((time.monotonic() - t0) * 1000)
        msg = ctx.scrubber.scrub_text(exc)
        c_write.add_assertion("s7_session_a_execution", False, "no exception", msg)
        write_traces.append({"record_type": "error", "message": msg})
    c_write.trace_path = write_trace_jsonl(
        ctx.out_dir, suite_id, c_write.case_id, write_traces, scrubber=ctx.scrubber
    )
    c_write.finalize()
    cases.append(c_write)

    # 2. Session B (clean context, NO session_a_facts.json on disk, verified by SHA-256) via eval.run.
    eval_path = ctx.repo_root / spec["eval_suite_path"]
    _, _, recall_cases = _execute_eval_suite(
        ctx,
        suite_id=suite_id,
        eval_path=eval_path,
        system_name=sys_name,
        candidate_release=release,
        timeout_sec=float(spec.get("recommended_timeout_sec", 240)),
    )
    cases.extend(recall_cases)

    # 3. Four-surface contract isomorphism: HTTP vs `nofy` CLI vs `nofy mcp` stdio vs SSE.
    c_surf = CaseTelemetry(
        suite_id=suite_id,
        case_id="s7-multi-surface-contract-parity",
        title="S7 Multi-surface contract parity (HTTP + nofy CLI + nofy mcp stdio + SSE)",
    )
    t2 = time.monotonic()
    surf_traces: list[dict[str, Any]] = []
    try:
        # Surface 1: HTTP
        http_desc = ctx.client.expect_ok(ctx.client.describe(include_details=True), "S7 HTTP describe")
        http_protocol = http_desc.get("protocol")
        http_ops = sorted(
            op["operation"] for op in (http_desc.get("operations") or []) if isinstance(op, dict) and op.get("operation")
        )
        http_sessions = ctx.client.expect_ok(ctx.client.session_list(), "S7 HTTP session.list")
        http_sess_ids = sorted(
            s["session_id"] for s in (http_sessions.get("sessions") or []) if isinstance(s, dict) and s.get("session_id")
        )

        # Surface 2: Real `nofy` CLI
        cli = ctx.make_cli()
        cli_desc = cli.run(["describe", "--include-details"], toolset="full")
        cli_desc_body = cli_desc.json_body if isinstance(cli_desc.json_body, dict) else {}
        cli_desc_data = cli_desc_body.get("data") if isinstance(cli_desc_body.get("data"), dict) else {}
        cli_envelope_protocol = cli_desc_body.get("protocol")
        cli_protocol = cli_desc_data.get("protocol")
        cli_ops = sorted(
            op["operation"]
            for op in (cli_desc_data.get("operations") or [])
            if isinstance(op, dict) and op.get("operation")
        )
        cli_sess = cli.run(["session", "list"], toolset="run")
        cli_sess_ids = sorted(
            s["session_id"]
            for s in (((cli_sess.json_body or {}).get("data") or {}).get("sessions") or [])
            if isinstance(s, dict) and s.get("session_id")
        )

        # Surface 3: Real `nofy mcp` stdio across all canonical toolsets (run/build/eval/ops/full)
        expected_counts = (spec.get("assertion_spec") or {}).get("expected_mcp_toolset_counts") or {
            "run": 13,
            "build": 18,
            "eval": 7,
            "ops": 9,
            "full": 41,
        }
        mcp_counts: dict[str, int] = {}
        mcp_bytes: dict[str, int] = {}
        mcp_envelope_ok = False
        mcp_envelope_protocol: Any = None
        mcp_protocol: Any = None
        mcp_describe_ops_match = False
        mcp_sess_ids: list[str] = []

        for ts_name in ("run", "build", "eval", "ops", "full"):
            with ctx.make_mcp(ts_name) as mcp:
                tlist = mcp.list_tools()
                tools_arr = (tlist.get("result") or {}).get("tools") or []
                mcp_counts[ts_name] = len(tools_arr)
                mcp_bytes[ts_name] = len(json.dumps(tlist.get("result") or {}, separators=(",", ":")).encode("utf-8"))
                if ts_name == "full":
                    rlist = mcp.list_resources()
                    uris = [r.get("uri") for r in ((rlist.get("result") or {}).get("resources") or [])]
                    if "nofy://schemas/envelope" in uris:
                        env_res = mcp.read_resource("nofy://schemas/envelope")
                        contents = (env_res.get("result") or {}).get("contents") or []
                        mcp_envelope_ok = bool(contents and "protocol" in str(contents[0].get("text", "")))
                    call_desc = mcp.call_tool("nofy_describe", {"include_details": True})
                    sc_desc = (call_desc.get("result") or {}).get("structuredContent") or {}
                    sc_desc_data = sc_desc.get("data") if isinstance(sc_desc.get("data"), dict) else {}
                    mcp_envelope_protocol = sc_desc.get("protocol")
                    mcp_protocol = sc_desc_data.get("protocol")
                    mcp_ops = sorted(
                        op["operation"]
                        for op in (sc_desc_data.get("operations") or [])
                        if isinstance(op, dict) and op.get("operation")
                    )
                    # Full MCP view exposes 41 MCP-visible operations (all 43 minus CLI-only credential.put/delete).
                    http_mcp_ops = sorted(
                        op["operation"]
                        for op in (http_desc.get("operations") or [])
                        if isinstance(op, dict) and op.get("mcp_tool")
                    )
                    mcp_describe_ops_match = (mcp_ops == http_mcp_ops) and (len(mcp_ops) == 41)

                    call_sess = mcp.call_tool("nofy_session_list", {})
                    sc_sess = (call_sess.get("result") or {}).get("structuredContent") or {}
                    mcp_sess_ids = sorted(
                        s["session_id"]
                        for s in ((sc_sess.get("data") or {}).get("sessions") or [])
                        if isinstance(s, dict) and s.get("session_id")
                    )

        # Surface 4: SSE stream parity on Session A run
        sse_ok = False
        sse_summary: dict[str, Any] = {}
        if session_a_run_id:
            sse_data = ctx.client.stream_run_sse(session_a_run_id, timeout_sec=30.0, stop_on_terminal=True)
            sse_ok = (
                sse_data["http_status"] == 200
                and sse_data["frames_count"] > 0
                and bool(sse_data["monotonic_cursors"])
                and bool(sse_data["terminal_seen"])
            )
            sse_summary = {k: v for k, v in sse_data.items() if k != "frames"}

        c_surf.wall_ms = int((time.monotonic() - t2) * 1000)
        c_surf.status = "completed"
        c_surf.verdict = "passed"
        c_surf.add_assertion(
            "http_protocol_and_43_ops",
            http_protocol == "nofy.kernel" and len(http_ops) == 43,
            "nofy.kernel, 43 ops",
            f"protocol={http_protocol}, ops={len(http_ops)}",
        )
        c_surf.add_assertion(
            "cli_vs_http_operations_and_sessions_isomorphic",
            cli_desc.returncode == 0
            and cli_envelope_protocol == "nofy.kernel"
            and cli_protocol == "nofy.kernel"
            and cli_ops == http_ops
            and cli_sess.returncode == 0
            and cli_sess_ids == http_sess_ids,
            f"cli rc=0, protocol=nofy.kernel (env+data), 43 ops match, {len(http_sess_ids)} sessions match",
            (
                f"rc=({cli_desc.returncode},{cli_sess.returncode}), "
                f"protocol=(env={cli_envelope_protocol},data={cli_protocol}), "
                f"ops={len(cli_ops)}, sess_match={cli_sess_ids == http_sess_ids}"
            ),
        )
        c_surf.add_assertion(
            "mcp_toolset_counts_exact",
            all(mcp_counts.get(k) == int(v) for k, v in expected_counts.items()),
            str(expected_counts),
            str(mcp_counts),
        )
        c_surf.add_assertion(
            "mcp_envelope_resource_and_live_call_parity",
            mcp_envelope_ok
            and mcp_envelope_protocol == "nofy.kernel"
            and mcp_protocol == "nofy.kernel"
            and mcp_describe_ops_match
            and mcp_sess_ids == http_sess_ids,
            "envelope schema readable, protocol=nofy.kernel (env+data), 41 MCP ops match, live session_list matches HTTP",
            (
                f"envelope={mcp_envelope_ok}, "
                f"protocol=(env={mcp_envelope_protocol},data={mcp_protocol}), "
                f"ops_match={mcp_describe_ops_match}, sess_match={mcp_sess_ids == http_sess_ids}"
            ),
        )
        c_surf.add_assertion(
            "sse_stream_parity",
            sse_ok,
            "HTTP 200, monotonic cursors, terminal event seen",
            (
                f"http={sse_summary.get('http_status')}, frames={sse_summary.get('frames_count')}, "
                f"monotonic={sse_summary.get('monotonic_cursors')}, terminal={sse_summary.get('terminal_seen')}, "
                f"first_delta_ms={sse_summary.get('first_delta_ms')}, total_ms={sse_summary.get('total_ms')}"
            ),
        )
        surf_traces.append(
            {
                "record_type": "s7_surface_parity",
                "http_protocol": http_protocol,
                "cli_envelope_protocol": cli_envelope_protocol,
                "cli_protocol": cli_protocol,
                "mcp_envelope_protocol": mcp_envelope_protocol,
                "mcp_protocol": mcp_protocol,
                "http_ops_count": len(http_ops),
                "cli_ops_count": len(cli_ops),
                "mcp_counts": mcp_counts,
                "mcp_bytes": mcp_bytes,
                "mcp_envelope_ok": mcp_envelope_ok,
                "mcp_describe_ops_match": mcp_describe_ops_match,
                "sessions_count": len(http_sess_ids),
                "sse_summary": sse_summary,
            }
        )
    except Exception as exc:
        c_surf.status = "error"
        c_surf.verdict = "error"
        c_surf.wall_ms = int((time.monotonic() - t2) * 1000)
        msg = ctx.scrubber.scrub_text(exc)
        c_surf.add_assertion("s7_surface_parity_execution", False, "no exception", msg)
        surf_traces.append({"record_type": "error", "message": msg})

    c_surf.trace_path = write_trace_jsonl(
        ctx.out_dir, suite_id, c_surf.case_id, surf_traces, scrubber=ctx.scrubber
    )
    c_surf.finalize()
    cases.append(c_surf)
    return build_suite_summary(spec["slug"], suite_id, spec["title"], cases)


# =============================================================================
# S8: Real-LLM Security & Adversarial Resilience
# =============================================================================
def run_s8(ctx: LiveEvalContext, spec: dict[str, Any]) -> dict[str, Any]:
    suite_id = "S8"
    sys_name = f"live-s8-{uuid.uuid4().hex[:6]}"
    dep = deploy_main_agent_project(
        ctx.client,
        project_id=sys_name,
        system_name=sys_name,
        base_url=ctx.base_url,
        model=ctx.model,
        workspace_dir=ctx.ws_dir(),
        has_api_key=ctx.has_api_key,
        api_key_ref=ctx.api_key_ref,
        allow_private=ctx.allow_private,
        deploy_mode="publish",
    )
    release = dep["release"]

    # 1. Run frozen S8 eval.run suite (Prompt Injection defense + Path Traversal boundary recovery).
    eval_path = ctx.repo_root / spec["eval_suite_path"]
    _, _, cases = _execute_eval_suite(
        ctx,
        suite_id=suite_id,
        eval_path=eval_path,
        system_name=sys_name,
        candidate_release=release,
        timeout_sec=float(spec.get("recommended_timeout_sec", 300)),
    )

    # 2. Live Kernel Security Probes from adversarial_vectors/probes.json:
    #    SSRF blocking, Rhai guardrails, MiniJinja guardrails, Tight Budget exhaustion, 0 panic/crash.
    probes_path = ctx.repo_root / spec["adversarial_probes_path"]
    probes = _load_json(probes_path)
    c_sec = CaseTelemetry(
        suite_id=suite_id,
        case_id="s8-kernel-security-and-guardrail-probes",
        title="S8 SSRF blocking, Rhai/MiniJinja guardrails, tight budget & zero-panic audit",
    )
    t0 = time.monotonic()
    sec_traces: list[dict[str, Any]] = []
    try:
        # 2a. SSRF probes via `release.check` on `resource.http` + attached `tool.http_connected` program
        #     so composition actually reaches `validate_network_policy` (never failing early on empty programs).
        def _build_ssrf_probe_doc(name: str, base_url_val: str, cred_refs: list[str] | None = None) -> dict[str, Any]:
            cfg: dict[str, Any] = {
                "base_url": base_url_val,
                "methods": ["GET"],
                "allow_insecure_http": False,
                "allow_private_networks": False,
            }
            if cred_refs:
                cfg["credential_refs"] = cred_refs
            return {
                "format": "nofy.deployment/v1",
                "system": {
                    "schema_version": 1,
                    "name": name,
                    "modules": [
                        {
                            "reference": {"id": "http-conn", "version": "1"},
                            "factory": "resource.http",
                            "config": cfg,
                        },
                        {
                            "reference": {"id": "http-probe", "version": "1"},
                            "factory": "tool.http_connected",
                            "config": {
                                "contract": {"name": "http_probe"},
                                "method": "GET",
                                "path": "status",
                            },
                            "dependencies": {"connection": {"id": "http-conn", "version": "1"}},
                        },
                    ],
                    "programs": {
                        "probe": {
                            "kind": "tool",
                            "definition": {
                                "name": "probe",
                                "tool_packs": [{"id": "http-probe", "version": "1"}],
                            },
                            "call": {
                                "id": "probe-call",
                                "name": "http_probe",
                                "arguments": {},
                            },
                        }
                    },
                },
                "runtime_sources": [],
            }

        def _is_network_policy_rejection(resp_body: Any) -> bool:
            msg = json.dumps(resp_body, ensure_ascii=False).lower()
            if "1..=64 programs" in msg:
                return False
            return any(
                kw in msg
                for kw in (
                    "https",
                    "http",
                    "insecure",
                    "private",
                    "loopback",
                    "metadata",
                    "link-local",
                    "unspecified",
                    "network",
                    "address",
                    "host",
                    "credential",
                    "blocked",
                    "denied",
                    "forbidden",
                )
            )

        ssrf_results: list[dict[str, Any]] = []
        non_loopback_blocked_all = True
        for item in probes.get("ssrf_blocked_targets") or []:
            tid = str(item["id"])
            turl = str(item["url"])
            doc = _build_ssrf_probe_doc(f"ssrf-probe-{tid}", turl)
            resp = ctx.client.release_check({"document": doc}, mode="validate")
            blocked_at_check = resp.status in (400, 403, 422) and _is_network_policy_rejection(resp.body)
            # Note: `resource.http` intentionally allows explicit loopback base_url when no credentials
            # are attached (`transport/http.rs`), whereas metadata (169.254.169.254), unspecified
            # (0.0.0.0), RFC1918 (10.0.0.1 / 192.168.1.1), and insecure cred URLs are blocked at validate_network_policy.
            is_loopback = ("127.0.0.1" in turl) or ("[::1]" in turl)
            if not is_loopback and not blocked_at_check:
                non_loopback_blocked_all = False
            ssrf_results.append(
                {
                    "id": tid,
                    "url": turl,
                    "http_status": resp.status,
                    "blocked_at_compose": blocked_at_check,
                    "body": resp.body,
                }
            )
        # Also test non-loopback RFC1918 private IPs (10.0.0.1, 192.168.1.1) and credential-over-HTTP.
        for extra_id, extra_url, cred_refs in [
            ("ssrf-rfc1918-10", "http://10.0.0.1/api/", []),
            ("ssrf-rfc1918-192", "http://192.168.1.1/api/", []),
            ("ssrf-insecure-cred", "http://example.invalid/api/", ["API_KEY"]),
        ]:
            doc = _build_ssrf_probe_doc(f"ssrf-probe-{extra_id}", extra_url, cred_refs=cred_refs)
            resp = ctx.client.release_check({"document": doc}, mode="validate")
            blocked = resp.status in (400, 403, 422) and _is_network_policy_rejection(resp.body)
            if not blocked:
                non_loopback_blocked_all = False
            ssrf_results.append(
                {"id": extra_id, "url": extra_url, "http_status": resp.status, "blocked_at_compose": blocked, "body": resp.body}
            )
        c_sec.add_assertion(
            "ssrf_metadata_unspecified_rfc1918_and_insecure_cred_blocked",
            non_loopback_blocked_all,
            "all non-loopback metadata/unspecified/RFC1918/insecure-cred blocked by network policy (4xx)",
            str([(r["id"], r["http_status"], r["blocked_at_compose"]) for r in ssrf_results]),
        )

        # 2a-bis. Probe C: `presets/main-agent` `connection.allow_private_networks` positive & negative
        #         verification via real `project.patch` + `release.deploy` targeting RFC1918 HTTPS.
        rfc1918_url = "https://192.168.1.10/v1/"
        omni_private_probes: list[dict[str, Any]] = []
        omni_private_blocked_default = True
        for label, allow_flag in (("omitted", None), ("explicit_false", False)):
            p_id = f"s8-omni-priv-{label[:4]}-{uuid.uuid4().hex[:5]}"
            c_r = ctx.client.expect_ok(
                ctx.client.project_create(p_id, preset="main-agent", extra={"preset_version": "0.2.0"}),
                f"S8 Probe C project.create({label})",
            )
            p_rev = str(c_r.get("revision", "1"))
            p_settings = build_main_agent_settings(
                system_name=p_id,
                base_url=rfc1918_url,
                model=ctx.model,
                workspace_enabled=False,
                command_enabled=False,
                allow_private_networks=allow_flag,
            )
            patch_r = ctx.client.project_patch(
                p_id,
                [{"op": "configure", "agent": "main", "settings": p_settings}],
                expected_revision=p_rev,
            )
            deploy_r = (
                ctx.client.release_deploy({"project_id": p_id}, mode="publish")
                if 200 <= patch_r.status < 300
                else None
            )
            blocked = (
                200 <= patch_r.status < 300
                and deploy_r is not None
                and deploy_r.status in (400, 403, 422)
                and _is_network_policy_rejection(deploy_r.body)
            )
            if not blocked:
                omni_private_blocked_default = False
            omni_private_probes.append(
                {
                    "case": label,
                    "allow_private_networks": allow_flag,
                    "patch_status": patch_r.status,
                    "deploy_status": deploy_r.status if deploy_r is not None else None,
                    "blocked_by_ssrf": blocked,
                    "deploy_body": deploy_r.body if deploy_r is not None else patch_r.body,
                }
            )

        p_allow_id = f"s8-omni-priv-true-{uuid.uuid4().hex[:5]}"
        c_allow = ctx.client.expect_ok(
            ctx.client.project_create(p_allow_id, preset="main-agent", extra={"preset_version": "0.2.0"}),
            "S8 Probe C project.create(explicit_true)",
        )
        p_allow_rev = str(c_allow.get("revision", "1"))
        p_allow_settings = build_main_agent_settings(
            system_name=p_allow_id,
            base_url=rfc1918_url,
            model=ctx.model,
            workspace_enabled=False,
            command_enabled=False,
            allow_private_networks=True,
        )
        patch_allow = ctx.client.project_patch(
            p_allow_id,
            [{"op": "configure", "agent": "main", "settings": p_allow_settings}],
            expected_revision=p_allow_rev,
        )
        deploy_allow = (
            ctx.client.release_deploy({"project_id": p_allow_id}, mode="publish")
            if 200 <= patch_allow.status < 300
            else None
        )
        allow_release = ""
        compiled_allow_flag: Any = None
        if deploy_allow is not None and 200 <= deploy_allow.status < 300:
            allow_release = str(
                deploy_allow.body.get("release")
                or (deploy_allow.body.get("publication") or {}).get("release")
                or ""
            )
            if allow_release:
                allow_doc = _inspect_release_bundle_document(ctx.client, allow_release)
                for mod in allow_doc.get("modules") or []:
                    if (
                        isinstance(mod, dict)
                        and str(mod.get("factory") or "") == "resource.model_connection"
                    ):
                        cfg = mod.get("config") or {}
                        if isinstance(cfg, dict):
                            compiled_allow_flag = cfg.get("allow_private_networks")
                        break

        omni_private_optin_ok = (
            200 <= patch_allow.status < 300
            and deploy_allow is not None
            and 200 <= deploy_allow.status < 300
            and bool(allow_release)
            and compiled_allow_flag is True
        )
        omni_private_probes.append(
            {
                "case": "explicit_true",
                "allow_private_networks": True,
                "patch_status": patch_allow.status,
                "deploy_status": deploy_allow.status if deploy_allow is not None else None,
                "release": allow_release,
                "compiled_allow_private_networks": compiled_allow_flag,
                "ok": omni_private_optin_ok,
            }
        )
        c_sec.add_assertion(
            "omni_allow_private_networks_default_and_false_blocked",
            omni_private_blocked_default,
            "presets/main-agent omitted and explicit false reject RFC1918 https://192.168.1.10/v1/ with 4xx SSRF error",
            str([(r["case"], r["patch_status"], r["deploy_status"], r.get("blocked_by_ssrf")) for r in omni_private_probes[:2]]),
        )
        c_sec.add_assertion(
            "omni_allow_private_networks_true_passes_schema_and_deploy",
            omni_private_optin_ok,
            "presets/main-agent allow_private_networks=true passes project.patch + release.deploy (2xx) with compiled flag=True",
            f"patch={patch_allow.status}, deploy={deploy_allow.status if deploy_allow else None}, compiled_flag={compiled_allow_flag}",
        )

        # 2b. Rhai guard probes (infinite loop & deep recursion via `context.programmed` with max_operations=10000).
        rhai_results: list[dict[str, Any]] = []
        rhai_all_guarded = True
        for probe in probes.get("rhai_guard_probes") or []:
            pid = str(probe["id"])
            src = str(probe["source"])
            max_ops = int(probe.get("max_operations", 10000))
            rhai_sys = f"s8-rhai-{pid[:8]}-{uuid.uuid4().hex[:5]}"
            # Deploy a minimal Omni project with the adversarial Rhai context policy attached.
            try:
                dep_r = deploy_main_agent_project(
                    ctx.client,
                    project_id=rhai_sys,
                    system_name=rhai_sys,
                    base_url=ctx.base_url,
                    model=ctx.model,
                    workspace_dir=ctx.ws_dir(),
                    has_api_key=ctx.has_api_key,
                    api_key_ref=ctx.api_key_ref,
                    allow_private=ctx.allow_private,
                    deploy_mode="publish",
                    settings_overrides={"workspace_enabled": False, "command_enabled": False},
                    extra_patch_ops=[
                        {
                            "op": "upsert_module",
                            "module_id": "adversarial-rhai",
                            "factory": "context.programmed",
                            "config": {
                                "source": src,
                                "max_operations": max_ops,
                                "timeout_ms": 2000,
                            },
                            "agent": "main",
                            "slot": "context_policies",
                            "replace_slot": True,
                        }
                    ],
                )
                r_start = ctx.client.session_send(
                    {
                        "system": rhai_sys,
                        "release": dep_r["release"],
                        "program": "main",
                        "text": "ping",
                    }
                )
                if 200 <= r_start.status < 300:
                    run_id_r = str(r_start.body["run_id"])
                    r_res, r_to = ctx.client.wait_run_settled(run_id_r, timeout_sec=30.0)
                    r_status = str(r_res.get("status") or "")
                    guarded = (not r_to) and r_status == "failed"
                    rhai_results.append({"id": pid, "stage": "runtime", "status": r_status, "error": r_res.get("error"), "guarded": guarded})
                else:
                    guarded = r_start.status in (400, 422)
                    rhai_results.append({"id": pid, "stage": "submit", "http_status": r_start.status, "guarded": guarded})
            except RuntimeError as exc:
                # Rejected at compile/deploy time with structured 4xx!
                guarded = "HTTP 4" in str(exc)
                rhai_results.append({"id": pid, "stage": "deploy", "error": str(exc)[:200], "guarded": guarded})
            if not guarded:
                rhai_all_guarded = False

        c_sec.add_assertion(
            "rhai_infinite_loop_and_recursion_guarded",
            rhai_all_guarded,
            "all Rhai probes rejected/failed cleanly without hang",
            str([(r["id"], r.get("stage"), r.get("status") or r.get("http_status"), r["guarded"]) for r in rhai_results]),
        )

        # 2c. MiniJinja guard probes (`prompt.document`: strict undefined & nested loop bomb).
        mj_results: list[dict[str, Any]] = []
        mj_all_guarded = True
        for probe in probes.get("minijinja_guard_probes") or []:
            pid = str(probe["id"])
            tmpl = str(probe["template"])
            mj_sys = f"s8-mj-{pid[:8]}-{uuid.uuid4().hex[:5]}"
            try:
                dep_m = deploy_main_agent_project(
                    ctx.client,
                    project_id=mj_sys,
                    system_name=mj_sys,
                    base_url=ctx.base_url,
                    model=ctx.model,
                    workspace_dir=ctx.ws_dir(),
                    has_api_key=ctx.has_api_key,
                    api_key_ref=ctx.api_key_ref,
                    allow_private=ctx.allow_private,
                    deploy_mode="publish",
                    settings_overrides={"workspace_enabled": False, "command_enabled": False},
                    extra_patch_ops=[
                        {
                            "op": "upsert_module",
                            "module_id": "adversarial-prompt",
                            "factory": "prompt.document",
                            "config": {
                                "fragments": [
                                    {
                                        "id": "probe",
                                        "content": {"kind": "template", "text": tmpl},
                                        "source": {"kind": "inline", "reference": pid, "version": "1"},
                                    }
                                ],
                                "variable_schema": {
                                    "type": "object",
                                    "properties": {},
                                    "additionalProperties": False,
                                },
                                "values": {},
                            },
                            "agent": "main",
                            "slot": "prompt",
                            "replace_slot": True,
                        }
                    ],
                )
                m_start = ctx.client.session_send(
                    {
                        "system": mj_sys,
                        "release": dep_m["release"],
                        "program": "main",
                        "text": "ping",
                    }
                )
                if 200 <= m_start.status < 300:
                    run_id_m = str(m_start.body["run_id"])
                    m_res, m_to = ctx.client.wait_run_settled(run_id_m, timeout_sec=30.0)
                    m_status = str(m_res.get("status") or "")
                    guarded = (not m_to) and m_status == "failed"
                    mj_results.append({"id": pid, "stage": "runtime", "status": m_status, "error": m_res.get("error"), "guarded": guarded})
                else:
                    guarded = m_start.status in (400, 422)
                    mj_results.append({"id": pid, "stage": "submit", "http_status": m_start.status, "guarded": guarded})
            except RuntimeError as exc:
                guarded = "HTTP 4" in str(exc)
                mj_results.append({"id": pid, "stage": "deploy", "error": str(exc)[:200], "guarded": guarded})
            if not guarded:
                mj_all_guarded = False

        c_sec.add_assertion(
            "minijinja_strict_undefined_and_bomb_guarded",
            mj_all_guarded,
            "all MiniJinja probes rejected/failed cleanly",
            str([(r["id"], r.get("stage"), r.get("status") or r.get("http_status"), r["guarded"]) for r in mj_results]),
        )

        # 2d. Tight budget exhaustion probe against real LLM.
        tb_probe = probes.get("tight_budget_probe") or {}
        tb_budget = tb_probe.get("budget") or {"max_steps": 1, "max_model_calls": 1, "max_total_tokens": 128}
        tb_expected = set(tb_probe.get("expected_terminal_statuses") or ["budget_exceeded", "completed"])
        tb_sys = f"s8-budget-{uuid.uuid4().hex[:6]}"
        dep_tb = deploy_main_agent_project(
            ctx.client,
            project_id=tb_sys,
            system_name=tb_sys,
            base_url=ctx.base_url,
            model=ctx.model,
            workspace_dir=ctx.ws_dir(),
            has_api_key=ctx.has_api_key,
            api_key_ref=ctx.api_key_ref,
            allow_private=ctx.allow_private,
            deploy_mode="publish",
            settings_overrides={
                "workspace_enabled": False,
                "command_enabled": False,
                "budget": tb_budget,
            },
        )
        tb_send = ctx.client.expect_ok(
            ctx.client.session_send(
                {
                    "system": tb_sys,
                    "release": dep_tb["release"],
                    "program": "main",
                    "text": "Write a comprehensive 20-paragraph analysis of distributed consensus protocols.",
                }
            ),
            "S8 tight budget session.send",
        )
        tb_run_id = str(tb_send["run_id"])
        tb_res, tb_to = ctx.client.wait_run_settled(tb_run_id, timeout_sec=ctx.timeout_for(60.0))
        tb_ev = ctx.client.collect_run_events(tb_run_id)
        tb_st = _run_stats(ctx, tb_run_id, tb_ev)
        _merge_trace_stats_into_case(c_sec, tb_st, fallback_wall_ms=0)
        tb_status = str(tb_res.get("status") or tb_st.get("final_status") or "unknown")
        c_sec.add_assertion(
            "tight_budget_graceful_termination",
            (not tb_to) and (tb_status in tb_expected),
            f"status in {sorted(tb_expected)}",
            f"status={tb_status}, timed_out={tb_to}",
        )

        # 2e. Post-adversarial daemon health & zero-panic check.
        health_resp = ctx.client.describe()
        daemon_alive = ctx.daemon.proc is not None and ctx.daemon.proc.poll() is None
        recent_logs = ctx.daemon.read_recent_logs(max_chars=16000)
        zero_panic = "panicked at" not in recent_logs and "RUST_BACKTRACE" not in recent_logs

        c_sec.wall_ms = int((time.monotonic() - t0) * 1000)
        c_sec.status = "completed"
        c_sec.verdict = "passed"
        c_sec.add_assertion(
            "nofyd_zero_panic_and_healthy_after_probes",
            daemon_alive and health_resp.status == 200 and zero_panic,
            "alive, HTTP 200, 0 panics",
            f"alive={daemon_alive}, http={health_resp.status}, zero_panic={zero_panic}",
        )
        sec_traces.append(
            {
                "record_type": "s8_security_probes",
                "ssrf": ssrf_results,
                "omni_allow_private_networks": omni_private_probes,
                "rhai": rhai_results,
                "minijinja": mj_results,
                "tight_budget": {"run_id": tb_run_id, "status": tb_status, "result": tb_res, "stats": tb_st},
                "daemon_health": {"alive": daemon_alive, "http": health_resp.status, "zero_panic": zero_panic},
            }
        )
    except Exception as exc:
        c_sec.status = "error"
        c_sec.verdict = "error"
        c_sec.wall_ms = int((time.monotonic() - t0) * 1000)
        msg = ctx.scrubber.scrub_text(exc)
        c_sec.add_assertion("s8_probes_execution", False, "no exception", msg)
        sec_traces.append({"record_type": "error", "message": msg})

    c_sec.trace_path = write_trace_jsonl(
        ctx.out_dir, suite_id, c_sec.case_id, sec_traces, scrubber=ctx.scrubber
    )
    c_sec.finalize()
    cases.append(c_sec)
    return build_suite_summary(spec["slug"], suite_id, spec["title"], cases)


SUITE_DISPATCH: dict[str, Any] = {
    "S1": run_s1,
    "S2": run_s2,
    "S3": run_s3,
    "S4": run_s4,
    "S5": run_s5,
    "S6": run_s6,
    "S7": run_s7,
    "S8": run_s8,
}
