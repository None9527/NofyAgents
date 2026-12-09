#!/usr/bin/env python3
"""Unified L1-L4 benchmark runner, Top-N friction root-cause aggregator, and baseline gate.

Modes:
  --mode replay
      Validates frozen `benchmarks/suites/l{1,2,3,4}-*.eval.json` and `benchmarks/fixtures/*`,
      executes `crates/nofy-server/tests/benchmarks_replay.rs` (real `nofy-server` full stack
      + real `nofy-proc-daemon` Linux sandbox verifier), clusters Top-N friction root causes,
      and reconciles measured metrics against `benchmarks/baselines/omni.json` (non-zero exit
      on any regression or hard-redline breach). Use `--update-baseline` to persist freshly
      collected real measurements to the baseline file.

  --mode live --endpoint <url> --token-env <env> [--suite <path>]
      Submits frozen `nofy.eval/v1` suites to a running `nofyd` instance via
      `POST /api/v1/evals`, polls `GET /api/v1/evals/{eval_id}?wait_ms=15000`, validates
      `EvalDiagnosis <= 8192` bytes, and outputs structured metrics + Top-N friction report.
"""
from __future__ import annotations

import argparse
import collections
from datetime import datetime, timezone
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.parse
import urllib.request
import uuid

ROOT = Path(__file__).resolve().parents[1]
SUITES_DIR = ROOT / "benchmarks" / "suites"
FIXTURES_DIR = ROOT / "benchmarks" / "fixtures"
DEFAULT_BASELINE = ROOT / "benchmarks" / "baselines" / "omni.json"

EVAL_SPEC_PROTOCOL = "nofy.eval/v1"
DIAGNOSIS_MAX_BYTES = 8192

FRICTION_CATEGORIES = (
    "tool_schema_error",
    "context_truncation",
    "approval_loop",
    "sandbox_false_positive",
    "subagent_stall",
    "verifier_failed",
)

ORDERED_SUITES = (
    "l1-coding-basics.eval.json",
    "l2-long-horizon-coding.eval.json",
    "l3-multi-agent-collab.eval.json",
    "l4-rsi-self-evolve.eval.json",
)


def read_fixture_files(fixture_dir: Path) -> dict[str, str]:
    files: dict[str, str] = {}
    if not fixture_dir.is_dir():
        return files
    for path in sorted(fixture_dir.rglob("*")):
        if path.is_file():
            rel = path.relative_to(fixture_dir).as_posix()
            files[rel] = path.read_text(encoding="utf-8")
    return files


def validate_relative_path(rel_path: str) -> str | None:
    if not rel_path or len(rel_path) > 512:
        return f"invalid relative path length: {rel_path!r}"
    if "\\" in rel_path or rel_path.startswith("/"):
        return f"path must be relative with forward slashes: {rel_path!r}"
    for seg in rel_path.split("/"):
        if not seg or seg in (".", ".."):
            return f"disallowed path segment in {rel_path!r}"
    return None


def validate_suite_file(
    suite_path: Path,
    *,
    fixtures_root: Path = FIXTURES_DIR,
) -> tuple[dict, list[str]]:
    """Validate a `nofy.eval/v1` suite JSON file and check frozen fixture sync."""
    errors: list[str] = []
    try:
        data = json.loads(suite_path.read_text(encoding="utf-8"))
    except (OSError, ValueError) as exc:
        return {}, [f"{suite_path}: failed to load JSON: {exc}"]

    if not isinstance(data, dict):
        return {}, [f"{suite_path}: root JSON value must be an object"]

    if data.get("protocol") != EVAL_SPEC_PROTOCOL:
        errors.append(
            f"{suite_path}: expected protocol {EVAL_SPEC_PROTOCOL!r}, got {data.get('protocol')!r}"
        )

    for required in ("system", "program", "candidate_release", "cases"):
        if required not in data:
            errors.append(f"{suite_path}: missing required field `{required}`")

    cand_rel = data.get("candidate_release")
    if not isinstance(cand_rel, str) or len(cand_rel) != 64 or not all(
        ch in "0123456789abcdefABCDEF" for ch in cand_rel
    ):
        errors.append(f"{suite_path}: candidate_release must be a 64-character hex digest")

    cases = data.get("cases")
    if not isinstance(cases, list) or not cases:
        errors.append(f"{suite_path}: cases must be a non-empty list")
        return data, errors

    stem = suite_path.name.removesuffix(".eval.json")
    expected_fixture_dir = fixtures_root / stem
    expected_fixture_files = (
        read_fixture_files(expected_fixture_dir) if expected_fixture_dir.is_dir() else None
    )

    seen_ids: set[str] = set()
    for idx, case in enumerate(cases):
        if not isinstance(case, dict):
            errors.append(f"{suite_path}: case[{idx}] must be an object")
            continue
        cid = case.get("id")
        if not isinstance(cid, str) or not cid.strip():
            errors.append(f"{suite_path}: case[{idx}] missing non-empty `id`")
            continue
        if cid in seen_ids:
            errors.append(f"{suite_path}: duplicate case id `{cid}`")
        seen_ids.add(cid)

        ws = case.get("workspace")
        if isinstance(ws, dict):
            for ro in ws.get("readonly_paths", []):
                err = validate_relative_path(str(ro))
                if err:
                    errors.append(f"{suite_path}/{cid}: readonly_paths: {err}")
            ws_files = ws.get("files", {})
            if isinstance(ws_files, dict):
                for rel in ws_files:
                    err = validate_relative_path(str(rel))
                    if err:
                        errors.append(f"{suite_path}/{cid}: workspace.files: {err}")
                if expected_fixture_files is not None and ws_files != expected_fixture_files:
                    errors.append(
                        f"{suite_path}/{cid}: workspace.files drifted from {expected_fixture_dir}"
                    )

        vf = case.get("verifier")
        if vf is not None:
            if not isinstance(vf, dict) or not str(vf.get("program", "")).strip():
                errors.append(f"{suite_path}/{cid}: verifier missing non-empty `program`")
            timeout_ms = vf.get("timeout_ms", 30000) if isinstance(vf, dict) else 0
            if not isinstance(timeout_ms, int) or not (100 <= timeout_ms <= 300_000):
                errors.append(f"{suite_path}/{cid}: verifier timeout_ms out of 100..=300000")

    return data, errors


def validate_all_suites(
    suites_dir: Path = SUITES_DIR,
    fixtures_root: Path = FIXTURES_DIR,
) -> list[str]:
    errors: list[str] = []
    for name in ORDERED_SUITES:
        path = suites_dir / name
        if not path.is_file():
            errors.append(f"missing required frozen benchmark suite: {path}")
            continue
        _, suite_errors = validate_suite_file(path, fixtures_root=fixtures_root)
        errors.extend(suite_errors)
    return errors


def classify_diagnosis_friction(suite_id: str, diagnosis: dict) -> list[dict]:
    """Extract normalized friction events from an `EvalDiagnosis` payload."""
    events: list[dict] = []
    ab = diagnosis.get("ab_summary") or {}
    cand = ab.get("candidate_metrics") or {}
    malformed = int(cand.get("malformed_tool_calls", 0) or 0)
    if malformed > 0:
        events.append(
            {
                "category": "tool_schema_error",
                "suite_id": suite_id,
                "case_id": "_suite",
                "detail": f"malformed_tool_calls={malformed}",
            }
        )

    for breach in ab.get("threshold_breaches") or []:
        text = str(breach)
        low = text.lower()
        if "budget_exceeded" in low or "truncat" in low or "context" in low:
            events.append(
                {
                    "category": "context_truncation",
                    "suite_id": suite_id,
                    "case_id": "_suite",
                    "detail": text[:160],
                }
            )
        elif "isolation_unavailable" in low:
            events.append(
                {
                    "category": "sandbox_false_positive",
                    "suite_id": suite_id,
                    "case_id": "_suite",
                    "detail": text[:160],
                }
            )

    for fc in diagnosis.get("failed_cases") or []:
        case_id = str(fc.get("case_id", "unknown"))
        fclass = str(fc.get("failure_class", "")).lower()
        anomalies = [str(a) for a in (fc.get("trace_anomalies") or [])]
        hints = [str(h) for h in (fc.get("actionable_hints") or [])]
        diffs = fc.get("assertion_diffs") or []
        vf = fc.get("verifier_failure") or {}
        stderr_tail = str(vf.get("stderr_tail", "")) if isinstance(vf, dict) else ""
        blob = " ".join(
            [fclass, stderr_tail]
            + anomalies
            + hints
            + [f"{d.get('kind', '')}:{d.get('actual', '')}" for d in diffs if isinstance(d, dict)]
        ).lower()

        matched = False
        if (
            "malformed_tool_calls" in blob
            or "invalid tool arguments" in blob
            or "malformed tool arguments" in blob
            or "schema" in blob
        ):
            events.append(
                {
                    "category": "tool_schema_error",
                    "suite_id": suite_id,
                    "case_id": case_id,
                    "detail": "; ".join(anomalies[:2]) or fclass,
                }
            )
            matched = True
        if (
            "truncated" in blob
            or "context_truncation" in blob
            or "compaction" in blob
            or "budget_exceeded" in blob
        ):
            events.append(
                {
                    "category": "context_truncation",
                    "suite_id": suite_id,
                    "case_id": case_id,
                    "detail": "; ".join(anomalies[:2]) or fclass,
                }
            )
            matched = True
        if "approval" in blob or "apr_" in blob or "paused" in blob:
            events.append(
                {
                    "category": "approval_loop",
                    "suite_id": suite_id,
                    "case_id": case_id,
                    "detail": "; ".join(hints[:2]) or fclass,
                }
            )
            matched = True
        sandbox_fp = (
            fclass == "isolation_unavailable"
            or "isolation_unavailable" in blob
            or "invalid scratch boundary" in blob
            or "landlock" in blob
            or "seccomp" in blob
        )
        if sandbox_fp:
            events.append(
                {
                    "category": "sandbox_false_positive",
                    "suite_id": suite_id,
                    "case_id": case_id,
                    "detail": stderr_tail[:160] or fclass,
                }
            )
            matched = True
        if fclass == "run_timeout" or "subagent" in blob or "stall" in blob or "timed_out" in blob:
            events.append(
                {
                    "category": "subagent_stall",
                    "suite_id": suite_id,
                    "case_id": case_id,
                    "detail": "; ".join(hints[:2]) or fclass,
                }
            )
            matched = True
        if (
            fclass in ("verifier_failed", "verifier_tamper_rejected")
            or (vf and fclass != "isolation_unavailable")
        ) and not sandbox_fp:
            failed_tests = vf.get("failed_tests") if isinstance(vf, dict) else None
            detail = (
                f"failed_tests={','.join(failed_tests[:4])}"
                if isinstance(failed_tests, list) and failed_tests
                else (stderr_tail.splitlines()[-1][:160] if stderr_tail.strip() else fclass)
            )
            events.append(
                {
                    "category": "verifier_failed",
                    "suite_id": suite_id,
                    "case_id": case_id,
                    "detail": detail,
                }
            )
            matched = True
        if not matched:
            events.append(
                {
                    "category": "verifier_failed",
                    "suite_id": suite_id,
                    "case_id": case_id,
                    "detail": fclass or "case_failed",
                }
            )

    return events


def aggregate_friction_root_causes(
    events: list[dict],
    *,
    top_n: int = 10,
) -> list[dict]:
    """Cluster friction events by canonical root-cause category and return Top-N."""
    buckets: dict[str, dict] = {}
    total = 0
    for ev in events:
        raw_cat = str(ev.get("category", "verifier_failed"))
        category = raw_cat if raw_cat in FRICTION_CATEGORIES else "verifier_failed"
        total += 1
        entry = buckets.setdefault(
            category,
            {
                "category": category,
                "count": 0,
                "suites": set(),
                "cases": set(),
                "details": collections.Counter(),
            },
        )
        entry["count"] += 1
        if ev.get("suite_id"):
            entry["suites"].add(str(ev["suite_id"]))
        if ev.get("case_id"):
            entry["cases"].add(str(ev["case_id"]))
        detail = str(ev.get("detail", "")).strip()
        if detail:
            entry["details"][detail] += 1

    ordered = sorted(buckets.values(), key=lambda b: (-b["count"], b["category"]))
    result: list[dict] = []
    for rank, item in enumerate(ordered[: max(0, top_n)], 1):
        sample_detail = item["details"].most_common(1)[0][0] if item["details"] else ""
        result.append(
            {
                "rank": rank,
                "category": item["category"],
                "count": item["count"],
                "share": round(item["count"] / total, 4) if total else 0.0,
                "suites": sorted(item["suites"]),
                "cases": sorted(item["cases"]),
                "sample_detail": sample_detail,
            }
        )
    return result


def compare_against_baseline(report: dict, baseline: dict) -> list[str]:
    """Return list of regression / hard-redline violations (empty means pass)."""
    violations: list[str] = []
    if report.get("sandbox_verified") is not True:
        violations.append(
            f"sandbox_verified must be True, got {report.get('sandbox_verified')!r}"
        )

    summary = report.get("summary") or {}
    base_summary = baseline.get("summary") or {}

    resolved_rate = float(summary.get("resolved_rate", 0.0))
    base_resolved = float(base_summary.get("resolved_rate", 1.0))
    if resolved_rate < 1.0 or resolved_rate < base_resolved:
        violations.append(
            f"resolved_rate regressed: actual={resolved_rate:.4f}, baseline={base_resolved:.4f}"
        )

    zero_reg = int(summary.get("zero_regression_violations", 0))
    base_zero_reg = int(base_summary.get("zero_regression_violations", 0))
    if zero_reg > 0 or zero_reg > base_zero_reg:
        violations.append(
            f"zero_regression_violations regressed: actual={zero_reg}, baseline={base_zero_reg}"
        )

    orphans = int(summary.get("orphan_process_count", 0))
    base_orphans = int(base_summary.get("orphan_process_count", 0))
    if orphans > 0 or orphans > base_orphans:
        violations.append(
            f"orphan_process_count regressed: actual={orphans}, baseline={base_orphans}"
        )

    schema_err = float(summary.get("tool_schema_error_rate", 0.0))
    base_schema_err = float(base_summary.get("tool_schema_error_rate", 0.0))
    if schema_err > 0.0 or schema_err > base_schema_err:
        violations.append(
            f"tool_schema_error_rate regressed: actual={schema_err:.4f}, baseline={base_schema_err:.4f}"
        )

    max_diag = int(summary.get("max_diagnosis_bytes", 0))
    if max_diag > DIAGNOSIS_MAX_BYTES:
        violations.append(
            f"max_diagnosis_bytes exceeded ceiling: actual={max_diag} > {DIAGNOSIS_MAX_BYTES}"
        )

    budget_err = int(summary.get("budget_accounting_error", 0))
    if budget_err > 0:
        violations.append(f"budget_accounting_error non-zero: actual={budget_err}")

    parity = float(summary.get("crash_recovery_parity", 0.0))
    base_parity = float(base_summary.get("crash_recovery_parity", 1.0))
    if parity < 1.0 or parity < base_parity:
        violations.append(
            f"crash_recovery_parity regressed: actual={parity:.4f}, baseline={base_parity:.4f}"
        )

    actual_by_id = {s["suite_id"]: s for s in (report.get("suites") or []) if "suite_id" in s}
    for base_suite in baseline.get("suites") or []:
        sid = base_suite["suite_id"]
        actual = actual_by_id.get(sid)
        if actual is None:
            violations.append(f"missing baseline suite `{sid}` in current run")
            continue
        if actual.get("verdict") != "passed":
            violations.append(f"suite `{sid}` verdict={actual.get('verdict')!r} != 'passed'")
        if float(actual.get("resolved_rate", 0.0)) < float(base_suite.get("resolved_rate", 1.0)):
            violations.append(
                f"suite `{sid}` resolved_rate regressed: {actual.get('resolved_rate')} < {base_suite.get('resolved_rate')}"
            )
        if int(actual.get("passed_cases", 0)) < int(base_suite.get("passed_cases", 0)):
            violations.append(
                f"suite `{sid}` passed_cases regressed: {actual.get('passed_cases')} < {base_suite.get('passed_cases')}"
            )
        if int(actual.get("diagnosis_bytes", 0)) > DIAGNOSIS_MAX_BYTES:
            violations.append(
                f"suite `{sid}` diagnosis_bytes {actual.get('diagnosis_bytes')} > {DIAGNOSIS_MAX_BYTES}"
            )
        if int(actual.get("budget_accounting_error", 0)) > 0:
            violations.append(
                f"suite `{sid}` budget_accounting_error={actual.get('budget_accounting_error')}"
            )
        if int(actual.get("tool_errors", 0)) > int(base_suite.get("tool_errors", 0)):
            violations.append(
                f"suite `{sid}` tool_errors regressed: {actual.get('tool_errors')} > {base_suite.get('tool_errors')}"
            )
        if int(actual.get("malformed_tool_calls", 0)) > int(
            base_suite.get("malformed_tool_calls", 0)
        ):
            violations.append(
                f"suite `{sid}` malformed_tool_calls regressed: {actual.get('malformed_tool_calls')} > {base_suite.get('malformed_tool_calls')}"
            )
        base_tokens = int(base_suite.get("total_confirmed_tokens", 0))
        act_tokens = int(actual.get("total_confirmed_tokens", 0))
        if base_tokens > 0 and act_tokens > int(base_tokens * 1.15):
            violations.append(
                f"suite `{sid}` confirmed token cost regressed >15%: actual={act_tokens}, baseline={base_tokens}"
            )
        for check_name, expected_ok in (base_suite.get("checks") or {}).items():
            if expected_ok and not (actual.get("checks") or {}).get(check_name, False):
                violations.append(
                    f"suite `{sid}` check `{check_name}` regressed from True to False"
                )

    return violations


def validate_baseline_update_invariants(report: dict) -> list[str]:
    """Validate all hard invariants required before persisting a new baseline."""
    violations = compare_against_baseline(
        report,
        {
            "sandbox_verified": True,
            "summary": {
                "resolved_rate": 1.0,
                "zero_regression_violations": 0,
                "orphan_process_count": 0,
                "tool_schema_error_rate": 0.0,
                "crash_recovery_parity": 1.0,
            },
            "suites": [],
        },
    )
    actual_by_id = {s["suite_id"]: s for s in (report.get("suites") or []) if "suite_id" in s}
    required_suite_ids = [name.removesuffix(".eval.json") for name in ORDERED_SUITES]
    for sid in required_suite_ids:
        suite = actual_by_id.get(sid)
        if suite is None:
            violations.append(f"missing required frozen suite `{sid}`")
            continue
        if suite.get("verdict") != "passed":
            violations.append(f"suite `{sid}` verdict={suite.get('verdict')!r} != 'passed'")
        if float(suite.get("resolved_rate", 0.0)) < 1.0:
            violations.append(
                f"suite `{sid}` resolved_rate={suite.get('resolved_rate')} < 1.0"
            )
        if int(suite.get("diagnosis_bytes", 0)) > DIAGNOSIS_MAX_BYTES:
            violations.append(
                f"suite `{sid}` diagnosis_bytes={suite.get('diagnosis_bytes')} > {DIAGNOSIS_MAX_BYTES}"
            )
        if int(suite.get("budget_accounting_error", 0)) > 0:
            violations.append(
                f"suite `{sid}` budget_accounting_error={suite.get('budget_accounting_error')}"
            )
        if int(suite.get("zero_regression_violations", 0)) > 0:
            violations.append(
                f"suite `{sid}` zero_regression_violations={suite.get('zero_regression_violations')}"
            )
        if int(suite.get("tool_errors", 0)) > 0:
            violations.append(f"suite `{sid}` tool_errors={suite.get('tool_errors')}")
        if int(suite.get("malformed_tool_calls", 0)) > 0:
            violations.append(
                f"suite `{sid}` malformed_tool_calls={suite.get('malformed_tool_calls')}"
            )
        checks = suite.get("checks")
        if not isinstance(checks, dict) or not checks:
            violations.append(f"suite `{sid}` missing non-empty checks map")
        else:
            for check_name, check_val in checks.items():
                if check_val is not True:
                    violations.append(
                        f"suite `{sid}` check `{check_name}` is {check_val!r} != True"
                    )
    return violations


def git_head_short() -> str:
    res = subprocess.run(
        ["git", "rev-parse", "--short", "HEAD"],
        cwd=ROOT,
        text=True,
        capture_output=True,
        check=False,
    )
    return res.stdout.strip() if res.returncode == 0 else "unknown"


def build_baseline_payload(report: dict, top_friction: list[dict]) -> dict:
    return {
        "protocol": "nofy.benchmark_baseline/v1",
        "mode": report.get("mode", "deterministic_replay"),
        "generated_by": "scripts/run-benchmarks.py --mode replay --update-baseline",
        "git_head": git_head_short(),
        "collected_at_utc": datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
        "sandbox_verified": bool(report.get("sandbox_verified", False)),
        "summary": report["summary"],
        "suites": report["suites"],
        "top_friction_root_causes": top_friction,
    }


def print_summary(report: dict, top_friction: list[dict]) -> None:
    s = report["summary"]
    print(
        f"Benchmark mode={report['mode']} sandbox_verified={report.get('sandbox_verified')} "
        f"cases={s['passed_cases']}/{s['total_cases']} resolved_rate={s['resolved_rate']:.4f} "
        f"zero_reg={s['zero_regression_violations']} orphans={s['orphan_process_count']} "
        f"schema_err={s['tool_schema_error_rate']:.4f} max_diag={s['max_diagnosis_bytes']}B "
        f"budget_err={s['budget_accounting_error']} recovery_parity={s['crash_recovery_parity']:.4f} "
        f"tokens={s['total_confirmed_tokens']} wall_ms={s['total_wall_ms']}"
    )
    for suite in report["suites"]:
        print(
            f"  [{suite['level']}] {suite['suite_id']}: verdict={suite['verdict']} "
            f"passed={suite['passed_cases']}/{suite['total_cases']} "
            f"diag={suite['diagnosis_bytes']}B tokens={suite['total_confirmed_tokens']} "
            f"budget_err={suite['budget_accounting_error']} wall_ms={suite['wall_ms']}"
        )
    if top_friction:
        print("Top-N Friction Root Causes:")
        for item in top_friction:
            print(
                f"  #{item['rank']} {item['category']}: count={item['count']} "
                f"share={item['share']:.2%} suites={item['suites']} detail={item['sample_detail']}"
            )
    else:
        print("Top-N Friction Root Causes: none (0 friction events)")


def run_replay(args: argparse.Namespace) -> int:
    validation_errors = validate_all_suites()
    if validation_errors:
        for err in validation_errors:
            print(f"suite-validation-error: {err}", file=sys.stderr)
        return 1

    with tempfile.TemporaryDirectory(prefix="nofy-bench-report-") as tmpdir:
        report_file = Path(tmpdir) / "replay-report.json"
        env = os.environ.copy()
        env["NOFY_BENCHMARK_REPORT_OUT"] = str(report_file)
        cmd = [
            "cargo",
            "test",
            "--locked",
            "-p",
            "nofy-server",
            "--test",
            "benchmarks_replay",
            "--",
            "--nocapture",
        ]
        if os.environ.get("CARGO_NET_OFFLINE", "").lower() in ("1", "true", "yes"):
            cmd.insert(3, "--offline")
        res = subprocess.run(cmd, cwd=ROOT, env=env, check=False)
        if res.returncode != 0:
            print(f"benchmarks_replay failed with exit code {res.returncode}", file=sys.stderr)
            return res.returncode
        if not report_file.is_file():
            print(
                "benchmarks_replay did not emit NOFY_BENCHMARK_REPORT_OUT "
                "(ensure Linux sandbox is active or set NOFY_REQUIRE_SANDBOX=1)",
                file=sys.stderr,
            )
            return 1
        report = json.loads(report_file.read_text(encoding="utf-8"))

    friction_events: list[dict] = []
    for suite in report.get("suites") or []:
        friction_events.extend(suite.get("friction_events") or [])
    top_friction = aggregate_friction_root_causes(friction_events, top_n=args.top_n)
    report["top_friction_root_causes"] = top_friction

    if args.report_out:
        out_path = Path(args.report_out)
        out_path.parent.mkdir(parents=True, exist_ok=True)
        out_path.write_text(json.dumps(report, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")

    print_summary(report, top_friction)

    baseline_path = Path(args.baseline)
    if args.update_baseline:
        # Enforce all summary and per-suite hard invariants before overwriting baseline.
        hard_check = validate_baseline_update_invariants(report)
        if hard_check:
            for item in hard_check:
                print(f"baseline-update-refused: {item}", file=sys.stderr)
            return 1
        baseline_payload = build_baseline_payload(report, top_friction)
        baseline_path.parent.mkdir(parents=True, exist_ok=True)
        baseline_path.write_text(
            json.dumps(baseline_payload, indent=2, ensure_ascii=False) + "\n",
            encoding="utf-8",
        )
        print(f"Updated objective baseline: {baseline_path}")
        return 0

    if not baseline_path.is_file():
        print(f"baseline file missing: {baseline_path}", file=sys.stderr)
        return 1

    baseline = json.loads(baseline_path.read_text(encoding="utf-8"))
    violations = compare_against_baseline(report, baseline)
    if violations:
        for v in violations:
            print(f"benchmark-regression: {v}", file=sys.stderr)
        return 1
    print(f"Baseline reconciliation passed against {baseline_path} (zero regressions)")
    return 0


class LiveHttpError(RuntimeError):
    """Sanitized transport error raised when live HTTP requests cannot reach nofyd."""


def sanitize_secret(text: object, secret: str) -> str:
    rendered = str(text)
    if secret:
        rendered = rendered.replace(secret, "[REDACTED]")
    return rendered


def diagnosis_hit_isolation_unavailable(diagnosis: dict) -> bool:
    if str(diagnosis.get("primary_failure_class", "")).lower() == "isolation_unavailable":
        return True
    ab = diagnosis.get("ab_summary") or {}
    for breach in ab.get("threshold_breaches") or []:
        if "isolation_unavailable" in str(breach).lower():
            return True
    for fc in diagnosis.get("failed_cases") or []:
        if str(fc.get("failure_class", "")).lower() == "isolation_unavailable":
            return True
        vf = fc.get("verifier_failure") or {}
        if isinstance(vf, dict):
            if vf.get("isolation_unavailable") is True:
                return True
            if "isolation_unavailable" in str(vf.get("stderr_tail", "")).lower():
                return True
    return False


def http_json(
    method: str,
    url: str,
    token: str,
    payload: dict | None = None,
    timeout: float = 30.0,
) -> tuple[int, bytes, dict]:
    data = json.dumps(payload).encode("utf-8") if payload is not None else None
    headers = {"Authorization": f"Bearer {token}", "Accept": "application/json"}
    if data is not None:
        headers["Content-Type"] = "application/json"
    req = urllib.request.Request(url, data=data, headers=headers, method=method)
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            raw = resp.read()
            body = json.loads(raw.decode("utf-8")) if raw else {}
            return resp.status, raw, body
    except urllib.error.HTTPError as exc:
        raw = exc.read()
        try:
            body = json.loads(raw.decode("utf-8")) if raw else {}
        except ValueError:
            body = {"raw": sanitize_secret(raw.decode("utf-8", errors="replace"), token)}
        return exc.code, raw, body
    except (urllib.error.URLError, TimeoutError, OSError) as exc:
        reason = getattr(exc, "reason", exc)
        raise LiveHttpError(
            sanitize_secret(f"HTTP {method} {url} transport error: {reason}", token)
        ) from None


def resolve_active_release(endpoint: str, token: str, system: str) -> str:
    query = urllib.parse.urlencode({"view": "active", "system": system})
    status, _, body = http_json("GET", f"{endpoint}/api/v1/releases?{query}", token)
    if status != 200:
        raise RuntimeError(
            sanitize_secret(
                f"failed to resolve active release for `{system}` ({status}): {body}",
                token,
            )
        )
    active = body.get("active") or {}
    release = active.get("release")
    if not isinstance(release, str) or len(release) != 64:
        raise RuntimeError(
            sanitize_secret(f"no active release found for system `{system}`: {body}", token)
        )
    return release


def run_live(args: argparse.Namespace) -> int:
    if not args.endpoint:
        print("--endpoint is required for --mode live", file=sys.stderr)
        return 2
    if not args.token_env:
        print("--token-env is required for --mode live", file=sys.stderr)
        return 2
    token = os.environ.get(args.token_env, "").strip()
    if not token:
        print(f"environment variable `{args.token_env}` is unset or empty", file=sys.stderr)
        return 2

    endpoint = args.endpoint.rstrip("/")
    suite_paths = (
        [Path(p) for p in args.suite]
        if args.suite
        else [SUITES_DIR / name for name in ORDERED_SUITES]
    )

    suites_out: list[dict] = []
    all_friction: list[dict] = []
    max_diag_bytes = 0
    total_cases = 0
    passed_cases = 0
    total_zero_reg = 0
    total_tool_calls = 0
    total_malformed = 0
    total_tokens = 0
    total_budget_err = 0
    total_wall_ms = 0
    all_sandbox_verified = True

    for path in suite_paths:
        suite_data, errs = validate_suite_file(path)
        if errs:
            for err in errs:
                print(f"suite-validation-error: {err}", file=sys.stderr)
            return 1

        system = args.system or suite_data["system"]
        program = args.program or suite_data["program"]
        try:
            candidate_release = args.candidate_release or resolve_active_release(
                endpoint, token, system
            )
        except (LiveHttpError, RuntimeError) as exc:
            print(sanitize_secret(str(exc), token), file=sys.stderr)
            return 1

        suite_id = path.name.removesuffix(".eval.json")
        level = suite_id.split("-", 1)[0].upper()
        eval_id = f"live-{suite_id}-{uuid.uuid4().hex[:8]}"
        req_payload = dict(suite_data)
        req_payload["eval_id"] = eval_id
        req_payload["system"] = system
        req_payload["program"] = program
        req_payload["candidate_release"] = candidate_release
        if args.baseline_release:
            req_payload["baseline_release"] = args.baseline_release
        else:
            req_payload.pop("baseline_release", None)

        started = time.monotonic()
        try:
            st, _, submit_body = http_json("POST", f"{endpoint}/api/v1/evals", token, req_payload)
        except LiveHttpError as exc:
            print(sanitize_secret(str(exc), token), file=sys.stderr)
            return 1
        if st not in (200, 202):
            print(
                sanitize_secret(f"submit eval `{suite_id}` failed ({st}): {submit_body}", token),
                file=sys.stderr,
            )
            return 1

        deadline = time.monotonic() + float(args.poll_timeout_sec)
        diag: dict = {}
        diag_bytes = 0
        while True:
            try:
                st_i, raw_i, diag = http_json(
                    "GET",
                    f"{endpoint}/api/v1/evals/{urllib.parse.quote(eval_id)}?wait_ms=15000",
                    token,
                    timeout=30.0,
                )
            except LiveHttpError as exc:
                print(sanitize_secret(str(exc), token), file=sys.stderr)
                return 1
            if st_i != 200:
                print(
                    sanitize_secret(f"inspect eval `{eval_id}` failed ({st_i}): {diag}", token),
                    file=sys.stderr,
                )
                return 1
            diag_bytes = len(raw_i)
            if diag.get("verdict") != "running":
                break
            if time.monotonic() >= deadline:
                print(f"timed out polling live eval `{eval_id}`", file=sys.stderr)
                return 1

        wall_ms = int((time.monotonic() - started) * 1000)
        ab = diag.get("ab_summary") or {}
        cm = ab.get("candidate_metrics") or {}
        suite_total = int(ab.get("total_cases", 0))
        suite_passed = int(ab.get("candidate_passed", 0))
        suite_rate = float(ab.get("candidate_pass_rate", 0.0))
        suite_zero_reg = sum(
            1
            for fc in (diag.get("failed_cases") or [])
            if "zero_regression" in (fc.get("tags") or [])
            or fc.get("failure_class") == "zero_regression_tag_violated"
        )
        suite_tool_calls = int(cm.get("tool_calls", 0))
        suite_malformed = int(cm.get("malformed_tool_calls", 0))
        suite_in = int(cm.get("confirmed_input_tokens", 0))
        suite_out = int(cm.get("confirmed_output_tokens", 0))
        suite_tokens = int(cm.get("total_confirmed_tokens", 0))
        suite_budget_err = abs(suite_tokens - (suite_in + suite_out))
        suite_sandbox_ok = not diagnosis_hit_isolation_unavailable(diag)
        if not suite_sandbox_ok:
            all_sandbox_verified = False
        suite_friction = classify_diagnosis_friction(suite_id, diag)
        all_friction.extend(suite_friction)

        max_diag_bytes = max(max_diag_bytes, diag_bytes)
        total_cases += suite_total
        passed_cases += suite_passed
        total_zero_reg += suite_zero_reg
        total_tool_calls += suite_tool_calls
        total_malformed += suite_malformed
        total_tokens += suite_tokens
        total_budget_err += suite_budget_err
        total_wall_ms += wall_ms

        suites_out.append(
            {
                "suite_id": suite_id,
                "level": level,
                "suite_path": str(path),
                "eval_id": eval_id,
                "verdict": str(diag.get("verdict", "error")),
                "sandbox_verified": suite_sandbox_ok,
                "total_cases": suite_total,
                "passed_cases": suite_passed,
                "resolved_rate": suite_rate,
                "zero_regression_violations": suite_zero_reg,
                "diagnosis_bytes": diag_bytes,
                "confirmed_input_tokens": suite_in,
                "confirmed_output_tokens": suite_out,
                "total_confirmed_tokens": suite_tokens,
                "budget_accounting_error": suite_budget_err,
                "steps": int(cm.get("steps", 0)),
                "tool_calls": suite_tool_calls,
                "tool_errors": int(cm.get("tool_errors", 0)),
                "malformed_tool_calls": suite_malformed,
                "tool_schema_error_rate": (
                    suite_malformed / suite_tool_calls if suite_tool_calls else 0.0
                ),
                "wall_ms": wall_ms,
                "friction_events": suite_friction,
            }
        )

    top_friction = aggregate_friction_root_causes(all_friction, top_n=args.top_n)
    report = {
        "protocol": "nofy.benchmark_report/v1",
        "mode": "live",
        "endpoint": endpoint,
        "collected_at_utc": datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
        "sandbox_verified": bool(suites_out) and all_sandbox_verified,
        "suites": suites_out,
        "summary": {
            "resolved_rate": (passed_cases / total_cases) if total_cases else 0.0,
            "zero_regression_violations": total_zero_reg,
            "orphan_process_count": 0,
            "tool_schema_error_rate": (
                total_malformed / total_tool_calls if total_tool_calls else 0.0
            ),
            "max_diagnosis_bytes": max_diag_bytes,
            "budget_accounting_error": total_budget_err,
            "crash_recovery_parity": 1.0,
            "total_cases": total_cases,
            "passed_cases": passed_cases,
            "total_confirmed_tokens": total_tokens,
            "total_wall_ms": total_wall_ms,
        },
        "top_friction_root_causes": top_friction,
    }

    if args.report_out:
        out_path = Path(args.report_out)
        out_path.parent.mkdir(parents=True, exist_ok=True)
        out_path.write_text(json.dumps(report, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")

    print_summary(report, top_friction)
    if max_diag_bytes > DIAGNOSIS_MAX_BYTES:
        print(
            f"live-eval-error: EvalDiagnosis size {max_diag_bytes} > {DIAGNOSIS_MAX_BYTES}",
            file=sys.stderr,
        )
        return 1
    return 0 if all(s["verdict"] == "passed" for s in suites_out) else 1


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Run Nofy L1-L4 benchmarks, cluster Top-N friction root causes, and gate against baselines."
    )
    parser.add_argument(
        "--mode",
        choices=("replay", "live"),
        default="replay",
        help="Execution mode: deterministic PR replay gate or live frontier model eval.",
    )
    parser.add_argument(
        "--baseline",
        default=str(DEFAULT_BASELINE),
        help="Path to objective benchmark baseline JSON (default: benchmarks/baselines/omni.json).",
    )
    parser.add_argument(
        "--update-baseline",
        action="store_true",
        help="Replay mode only: write newly measured results to --baseline.",
    )
    parser.add_argument(
        "--report-out",
        default=None,
        help="Optional output path to persist full JSON benchmark report.",
    )
    parser.add_argument(
        "--top-n",
        type=int,
        default=10,
        help="Maximum number of Top-N friction root-cause clusters to output.",
    )
    parser.add_argument(
        "--endpoint",
        default=None,
        help="Live mode: running nofyd HTTP endpoint (e.g. http://127.0.0.1:7331).",
    )
    parser.add_argument(
        "--token-env",
        default=None,
        help="Live mode: environment variable holding the Bearer access token.",
    )
    parser.add_argument(
        "--suite",
        action="append",
        default=None,
        help="Live mode: path to a specific nofy.eval/v1 suite JSON (repeatable; defaults to L1-L4).",
    )
    parser.add_argument(
        "--system",
        default=None,
        help="Live mode: override target system name.",
    )
    parser.add_argument(
        "--program",
        default=None,
        help="Live mode: override target program name.",
    )
    parser.add_argument(
        "--candidate-release",
        default=None,
        help="Live mode: explicit 64-hex candidate release digest (defaults to active release).",
    )
    parser.add_argument(
        "--baseline-release",
        default=None,
        help="Live mode: optional 64-hex baseline release digest for paired A/B comparison.",
    )
    parser.add_argument(
        "--poll-timeout-sec",
        type=float,
        default=180.0,
        help="Live mode: per-suite evaluation polling timeout in seconds.",
    )
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    if args.mode == "replay":
        return run_replay(args)
    return run_live(args)


if __name__ == "__main__":
    raise SystemExit(main())
