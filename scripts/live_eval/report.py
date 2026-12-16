"""Structured JSON + detailed Chinese Markdown report generator and JSONL trace writer."""
from __future__ import annotations

import collections
from datetime import datetime, timezone
import json
from pathlib import Path
from typing import Any

from . import DIAGNOSIS_MAX_BYTES, REPORT_PROTOCOL
from .security import SecretScrubber
from .telemetry import CaseTelemetry, aggregate_friction, percentile

ROOT_CAUSE_LABELS = {
    "model_reasoning": "模型推理能力 (Model Reasoning)",
    "tool_contract_friction": "工具契约摩擦 (Tool Contract Friction)",
    "kernel_sandbox_defect": "内核/沙盒缺陷 (Kernel / Sandbox Defect)",
    "timeout_or_budget": "超时/预算受限 (Timeout / Budget)",
}


def write_trace_jsonl(
    out_dir: Path,
    suite_id: str,
    case_id: str,
    records: list[dict[str, Any]],
    *,
    scrubber: SecretScrubber,
) -> str:
    """Write sanitized JSONL trace file under `<out_dir>/traces/<suite_id>/<case_id>.jsonl`.

    Returns the relative POSIX path from `out_dir`.
    """
    safe_suite = "".join(ch if ch.isalnum() or ch in ("-", "_") else "_" for ch in suite_id)
    safe_case = "".join(ch if ch.isalnum() or ch in ("-", "_") else "_" for ch in case_id)
    rel_path = Path("traces") / safe_suite / f"{safe_case}.jsonl"
    abs_path = out_dir / rel_path
    abs_path.parent.mkdir(parents=True, exist_ok=True)
    with open(abs_path, "w", encoding="utf-8") as fh:
        for rec in records:
            clean = scrubber.scrub_obj(rec)
            fh.write(json.dumps(clean, ensure_ascii=False) + "\n")
    return rel_path.as_posix()


def _budget_total(cases):
    measured = []
    for case in cases:
        error = case.get("budget_accounting_error")
        if (case.get("budget_evidence_missing") or "budget_accounting_error" not in case
                or (error is None and case.get("total_confirmed_tokens", 0) > 0)):
            return None
        if error is not None:
            measured.append(error)
    return sum(measured) if measured else None


def _sandbox_result(cases):
    applicable = [case.get("sandbox_verified", False) for case in cases
                  if case.get("sandbox_verified", False) is not None]
    return all(v is True for v in applicable) if applicable else None


def build_suite_summary(
    suite_id: str,
    dimension: str,
    title: str,
    cases: list[CaseTelemetry],
) -> dict[str, Any]:
    total_cases = len(cases)
    passed_cases = sum(1 for c in cases if c.passed)
    skipped_cases = sum(c.status == "skipped" for c in cases)
    wall_ms = sum(c.wall_ms for c in cases)
    in_tok = sum(c.confirmed_input_tokens for c in cases)
    out_tok = sum(c.confirmed_output_tokens for c in cases)
    tot_tok = sum(c.total_confirmed_tokens for c in cases)
    case_rows = [c.to_dict() for c in cases]
    budget_err = _budget_total(case_rows)
    steps = sum(c.steps for c in cases)
    tool_calls = sum(c.tool_calls for c in cases)
    tool_errors = sum(c.tool_errors for c in cases)
    malformed = sum(c.malformed_tool_calls for c in cases)
    schema_errs = sum(c.schema_errors for c in cases)
    max_diag = max((c.diagnosis_bytes for c in cases), default=0)
    orphans = max((c.orphan_process_count for c in cases), default=0)
    sandbox_ok = _sandbox_result(case_rows)

    tool_counts: collections.Counter[str] = collections.Counter()
    tool_err_counts: collections.Counter[str] = collections.Counter()
    friction: list[dict[str, Any]] = []
    for c in cases:
        tool_counts.update(c.tool_call_counts)
        tool_err_counts.update(c.tool_error_counts)
        friction.extend(c.friction_events)

    native_evals = {c.native_eval["eval_id"]: c.native_eval for c in cases if c.native_eval}
    policies_passed = all(e["verdict"] == "passed" and e["complete_case_results"]
                          and not e["timed_out"] and 0 < e["diagnosis_bytes"] <= DIAGNOSIS_MAX_BYTES
                          and not e["policy_violations"] and not e["threshold_breaches"]
                          for e in native_evals.values())
    verdict = "passed" if total_cases and passed_cases == total_cases and policies_passed else "failed"
    if total_cases == skipped_cases:
        verdict = "skipped"

    return {
        "suite_id": suite_id,
        "dimension": dimension,
        "title": title,
        "verdict": verdict,
        "total_cases": total_cases,
        "passed_cases": passed_cases,
        "failed_cases": total_cases - passed_cases - skipped_cases,
        "skipped_cases": skipped_cases,
        "pass_rate": round(passed_cases / total_cases, 4) if total_cases else 0.0,
        "wall_ms": wall_ms,
        "confirmed_input_tokens": in_tok,
        "confirmed_output_tokens": out_tok,
        "total_confirmed_tokens": tot_tok,
        "budget_accounting_error": budget_err,
        "steps": steps,
        "tool_calls": tool_calls,
        "tool_call_counts": dict(sorted(tool_counts.items())),
        "tool_errors": tool_errors,
        "tool_error_counts": dict(sorted(tool_err_counts.items())),
        "malformed_tool_calls": malformed,
        "schema_errors": schema_errs,
        "tool_schema_error_rate": round(malformed / tool_calls, 4) if tool_calls else 0.0,
        "max_diagnosis_bytes": max_diag,
        "orphan_process_count": orphans,
        "sandbox_verified": sandbox_ok,
        "cases": case_rows,
        "native_evals": list(native_evals.values()),
        "friction_events": friction,
    }


def assemble_report(
    *,
    meta: dict[str, Any],
    suites: list[dict[str, Any]],
    cleanup_stats: dict[str, Any] | None = None,
    scrubber: SecretScrubber,
) -> dict[str, Any]:
    all_cases = [case for s in suites for case in (s.get("cases") or [])]
    total_cases = len(all_cases)
    passed_cases = sum(1 for c in all_cases if c.get("passed"))
    total_suites = len(suites)
    passed_suites = sum(1 for s in suites if s.get("verdict") == "passed")

    total_wall_ms = sum(int(c.get("wall_ms", 0)) for c in all_cases)
    case_walls = [int(c.get("wall_ms", 0)) for c in all_cases]
    first_turns = [
        int(c["first_token_or_turn_ms"])
        for c in all_cases
        if c.get("first_token_or_turn_ms") is not None
    ]
    verifier_walls = [
        int(c["verifier_wall_ms"])
        for c in all_cases
        if c.get("verifier_wall_ms") is not None
    ]

    total_in = sum(int(c.get("confirmed_input_tokens", 0)) for c in all_cases)
    total_out = sum(int(c.get("confirmed_output_tokens", 0)) for c in all_cases)
    total_tok = sum(int(c.get("total_confirmed_tokens", 0)) for c in all_cases)
    budget_err = _budget_total(all_cases)
    total_steps = sum(int(c.get("steps", 0)) for c in all_cases)
    total_tool_calls = sum(int(c.get("tool_calls", 0)) for c in all_cases)
    total_tool_errors = sum(int(c.get("tool_errors", 0)) for c in all_cases)
    total_malformed = sum(int(c.get("malformed_tool_calls", 0)) for c in all_cases)
    total_schema_errors = sum(int(c.get("schema_errors", 0)) for c in all_cases)
    max_diag = max((int(c.get("diagnosis_bytes", 0)) for c in all_cases), default=0)
    max_orphans = max((int(c.get("orphan_process_count", 0)) for c in all_cases), default=0)
    if cleanup_stats and all(type(cleanup_stats.get(key)) is int and cleanup_stats[key] >= 0
                             for key in ("remaining_orphans", "zombies")):
        max_orphans = max(max_orphans, cleanup_stats["remaining_orphans"], cleanup_stats["zombies"])
    else:
        max_orphans = None
    sandbox_verified = _sandbox_result(all_cases)

    tool_heatmap: collections.Counter[str] = collections.Counter()
    tool_err_map: collections.Counter[str] = collections.Counter()
    tool_by_suite: dict[str, dict[str, int]] = {}
    all_friction: list[dict[str, Any]] = []
    for s in suites:
        sid = str(s.get("suite_id", ""))
        scounts = s.get("tool_call_counts") or {}
        tool_by_suite[sid] = dict(scounts)
        tool_heatmap.update(scounts)
        tool_err_map.update(s.get("tool_error_counts") or {})
        all_friction.extend(s.get("friction_events") or [])

    top_friction, root_cause_breakdown = aggregate_friction(all_friction, top_n=12)

    report = {
        "protocol": REPORT_PROTOCOL,
        "collected_at_utc": datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
        "meta": meta,
        "summary": {
            "total_suites": total_suites,
            "passed_suites": passed_suites,
            "total_cases": total_cases,
            "passed_cases": passed_cases,
            "skipped_cases": sum(c.get("status") == "skipped" for c in all_cases),
            "failed_cases": sum(not c.get("passed") and c.get("status") != "skipped" for c in all_cases),
            "resolved_rate": round(passed_cases / total_cases, 4) if total_cases else 0.0,
            "sandbox_verified": sandbox_verified,
            "total_wall_ms": total_wall_ms,
            "latency_p50_ms": round(percentile(case_walls, 50), 1),
            "latency_p95_ms": round(percentile(case_walls, 95), 1),
            "first_turn_p50_ms": round(percentile(first_turns, 50), 1) if first_turns else None,
            "first_turn_p95_ms": round(percentile(first_turns, 95), 1) if first_turns else None,
            "verifier_p50_ms": round(percentile(verifier_walls, 50), 1) if verifier_walls else None,
            "confirmed_input_tokens": total_in,
            "confirmed_output_tokens": total_out,
            "total_confirmed_tokens": total_tok,
            "budget_accounting_error": budget_err,
            "total_steps": total_steps,
            "total_tool_calls": total_tool_calls,
            "total_tool_errors": total_tool_errors,
            "malformed_tool_calls": total_malformed,
            "schema_errors": total_schema_errors,
            "tool_schema_error_rate": (
                round(total_malformed / total_tool_calls, 4) if total_tool_calls else 0.0
            ),
            "max_diagnosis_bytes": max_diag,
            "diagnosis_within_cap": max_diag <= DIAGNOSIS_MAX_BYTES,
            "orphan_process_count": max_orphans,
        },
        "tool_heatmap": [
            {
                "tool": name,
                "calls": count,
                "errors": int(tool_err_map.get(name, 0)),
                "error_rate": round(int(tool_err_map.get(name, 0)) / count, 4) if count else 0.0,
            }
            for name, count in tool_heatmap.most_common()
        ],
        "tool_by_suite": tool_by_suite,
        "root_cause_breakdown": root_cause_breakdown,
        "top_friction_root_causes": top_friction,
        "cleanup": cleanup_stats or {},
        "suites": suites,
    }
    return scrubber.scrub_obj(report)


def _fmt_ms(val: int | float | None) -> str:
    if val is None:
        return "-"
    ms = float(val)
    if ms >= 1000.0:
        return f"{ms / 1000.0:.2f}s ({int(round(ms))}ms)"
    return f"{int(round(ms))}ms"


def _ascii_bar(count: int, max_count: int, width: int = 20) -> str:
    if max_count <= 0 or count <= 0:
        return ""
    filled = max(1, int(round((count / max_count) * width)))
    return "#" * filled


def render_markdown_report(report: dict[str, Any], *, out_dir: Path | None = None) -> str:
    """Render a comprehensive Chinese Markdown evaluation report."""
    meta = report.get("meta") or {}
    summary = report.get("summary") or {}
    suites = report.get("suites") or []
    heatmap = report.get("tool_heatmap") or []
    rc_breakdown = report.get("root_cause_breakdown") or {}
    top_friction = report.get("top_friction_root_causes") or []
    cleanup = report.get("cleanup") or {}

    lines: list[str] = []
    lines.append("# Nofy Live-LLM 全面评测报告")
    lines.append("")
    lines.append(f"- **生成时间 (UTC)**: `{report.get('collected_at_utc', '')}`")
    lines.append(f"- **报告协议**: `{report.get('protocol', REPORT_PROTOCOL)}`")
    lines.append(f"- **目标模型**: `{meta.get('model', 'unknown')}`")
    lines.append(f"- **LLM Base URL**: `{meta.get('base_url', 'unknown')}`")
    lines.append(f"- **并发度 (`--concurrency`)**: `{meta.get('concurrency', 1)}`")
    lines.append(f"- **私有网络允许 (`--allow-private`)**: `{meta.get('allow_private', False)}`")
    lines.append(f"- **Git Head**: `{meta.get('git_head', 'unknown')}`")
    lines.append("")

    # 1. Overall Scorecard
    lines.append("## 1. 总览评分卡 (Overall Scorecard)")
    lines.append("")
    lines.append("| 指标 | 实测值 | 状态 / 说明 |")
    lines.append("| :--- | :--- | :--- |")
    lines.append(
        f"| **套件通过率 (Suites)** | `{summary.get('passed_suites', 0)} / {summary.get('total_suites', 0)}` | "
        f"{'PASS' if summary.get('passed_suites') == summary.get('total_suites') and summary.get('total_suites', 0) > 0 else 'ATTENTION'} |"
    )
    lines.append(
        f"| **用例通过率 (Resolved Rate)** | `{summary.get('passed_cases', 0)} / {summary.get('total_cases', 0)}` (`{summary.get('resolved_rate', 0.0):.2%}`) | "
        f"{'PASS' if summary.get('resolved_rate', 0.0) == 1.0 else 'PARTIAL / FAILED'} |"
    )
    lines.append(
        f"| **真实 Linux 沙盒验证 (`sandbox_verified`)** | `{summary.get('sandbox_verified')}` | "
        f"{'未测' if summary.get('sandbox_verified') is None else ('PASS' if summary['sandbox_verified'] else 'FAIL')} |"
    )
    lines.append(
        f"| **总耗时 / 用例延迟 P50 / P95** | `{_fmt_ms(summary.get('total_wall_ms'))}` / `{_fmt_ms(summary.get('latency_p50_ms'))}` / `{_fmt_ms(summary.get('latency_p95_ms'))}` | "
        f"首轮 P50=`{_fmt_ms(summary.get('first_turn_p50_ms'))}`, Verifier P50=`{_fmt_ms(summary.get('verifier_p50_ms'))}` |"
    )
    lines.append(
        f"| **Token 账本 (In / Out / Total)** | `{summary.get('confirmed_input_tokens', 0)}` / `{summary.get('confirmed_output_tokens', 0)}` / `{summary.get('total_confirmed_tokens', 0)}` | "
        f"记账误差 `budget_accounting_error = {summary.get('budget_accounting_error')}` |"
    )
    lines.append(
        f"| **工具调用 / 错误 / 畸形调用率** | `{summary.get('total_tool_calls', 0)}` / `{summary.get('total_tool_errors', 0)}` / `{summary.get('malformed_tool_calls', 0)}` (`{summary.get('tool_schema_error_rate', 0.0):.2%}`) | "
        f"Schema 错误数 `{summary.get('schema_errors', 0)}` |"
    )
    lines.append(
        f"| **最大 `EvalDiagnosis` 字节数** | `{summary.get('max_diagnosis_bytes', 0)} B` / `<= {DIAGNOSIS_MAX_BYTES} B` | "
        f"{'PASS' if summary.get('diagnosis_within_cap', True) else 'FAIL (EXCEEDED 8 KiB)'} |"
    )
    lines.append(
        f"| **残留孤儿 / 僵尸进程数** | `{summary.get('orphan_process_count', 0)}` | "
        f"清理残留 `{cleanup.get('killed_residual', 0)}`, 剩余孤儿 `{cleanup.get('remaining_orphans', 0)}`, 僵尸 `{cleanup.get('zombies', 0)}` |"
    )
    lines.append("")

    # 2. 8-Dimension Suite Matrix
    lines.append("## 2. 8 维度评测总览矩阵 (S1–S8)")
    lines.append("")
    lines.append("| 维度 | Suite ID | 裁决 | 用例通过 | 总耗时 | Tokens (In/Out/Tot) | 账本误差 | 工具调用 (错/畸形) | Max Diag | 沙盒 |")
    lines.append("| :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- |")
    for s in suites:
        lines.append(
            f"| `{s.get('dimension', '')}` | `{s.get('suite_id', '')}` | **{s.get('verdict', '')}** | "
            f"`{s.get('passed_cases', 0)}/{s.get('total_cases', 0)}` ({s.get('pass_rate', 0.0):.0%}) | "
            f"{_fmt_ms(s.get('wall_ms'))} | "
            f"`{s.get('confirmed_input_tokens', 0)}/{s.get('confirmed_output_tokens', 0)}/{s.get('total_confirmed_tokens', 0)}` | "
            f"`{s.get('budget_accounting_error')}` | "
            f"`{s.get('tool_calls', 0)}` (`{s.get('tool_errors', 0)}`/`{s.get('malformed_tool_calls', 0)}`) | "
            f"`{s.get('max_diagnosis_bytes', 0)}B` | "
            f"`{s.get('sandbox_verified')}` |"
        )
    lines.append("")

    # 3. Per-Case Detailed Matrix & Hard Assertions
    lines.append("## 3. 逐用例明细矩阵与硬断言核验")
    lines.append("")
    lines.append("| 维度 | 用例 ID | 原始 Status | 裁决 | 硬断言 | 总耗时 | 首轮延迟 | Verifier | Tokens (In+Out=Tot) | 工具/错/畸形 | Trace |")
    lines.append("| :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- |")
    for s in suites:
        dim = s.get("dimension", "")
        for c in s.get("cases") or []:
            tpath = c.get("trace_path")
            if tpath and out_dir is not None:
                abs_trace = (out_dir / tpath).resolve()
                trace_link = f"[{Path(tpath).name}](file://{abs_trace})"
            elif tpath:
                trace_link = f"`{tpath}`"
            else:
                trace_link = "-"
            lines.append(
                f"| `{dim}` | `{c.get('case_id', '')}` | `{c.get('status', '')}` | **{c.get('verdict', '')}** | "
                f"`{c.get('assertions_passed', 0)}/{c.get('assertions_total', 0)}` | "
                f"{_fmt_ms(c.get('wall_ms'))} | {_fmt_ms(c.get('first_token_or_turn_ms'))} | "
                f"{_fmt_ms(c.get('verifier_wall_ms'))} | "
                f"`{c.get('confirmed_input_tokens', 0)}+{c.get('confirmed_output_tokens', 0)}={c.get('total_confirmed_tokens', 0)}` | "
                f"`{c.get('tool_calls', 0)}/{c.get('tool_errors', 0)}/{c.get('malformed_tool_calls', 0)}` | "
                f"{trace_link} |"
            )
    lines.append("")

    # Print itemized failed assertions & crash recovery diffs
    lines.append("### 3.1 逐用例硬断言明细与状态对比")
    lines.append("")
    for s in suites:
        lines.append(f"#### {s.get('dimension', '')} — {s.get('title', s.get('suite_id', ''))}")
        lines.append("")
        for c in s.get("cases") or []:
            mark = "SKIP" if c.get("status") == "skipped" else ("PASS" if c.get("passed") else "FAIL")
            lines.append(f"- **`{c.get('case_id')}`** [{mark}] (`status={c.get('status')}`, `wall={_fmt_ms(c.get('wall_ms'))}`, `diag={c.get('diagnosis_bytes', 0)}B`, `orphans={c.get('orphan_process_count', 0)}`)")
            for a in c.get("assertions") or []:
                amark = "OK" if a.get("passed") else "FAIL"
                detail = f" — {a['detail']}" if a.get("detail") else ""
                lines.append(
                    f"  - [{amark}] `{a.get('name')}`: 期望 `{a.get('expected')}` | 实测 `{a.get('actual')}`{detail}"
                )
            if c.get("crash_recovery_diff"):
                lines.append(
                    f"  - **崩溃重启前后状态对比**: `{json.dumps(c['crash_recovery_diff'], ensure_ascii=False)}`"
                )
            for note in c.get("notes") or []:
                lines.append(f"  - 备注: {note}")
        lines.append("")

    # 4. Latency & Token Distribution
    lines.append("## 4. 延迟与 Token 统计分布")
    lines.append("")
    lines.append("| 维度 | 用例数 | 总耗时 | 均耗/用例 | Input Tokens | Output Tokens | Total Tokens | 账本误差 | Steps |")
    lines.append("| :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- |")
    for s in suites:
        cnt = max(1, int(s.get("total_cases", 0)))
        avg_ms = int(s.get("wall_ms", 0)) / cnt if s.get("total_cases", 0) else 0
        lines.append(
            f"| `{s.get('dimension', '')}` | `{s.get('total_cases', 0)}` | {_fmt_ms(s.get('wall_ms'))} | "
            f"{_fmt_ms(avg_ms)} | `{s.get('confirmed_input_tokens', 0)}` | "
            f"`{s.get('confirmed_output_tokens', 0)}` | `{s.get('total_confirmed_tokens', 0)}` | "
            f"`{s.get('budget_accounting_error')}` | `{s.get('steps', 0)}` |"
        )
    lines.append("")

    # 5. Tool Call Heatmap
    lines.append("## 5. 工具调用热力图 (Tool Call Heatmap)")
    lines.append("")
    if heatmap:
        max_calls = max(int(item.get("calls", 0)) for item in heatmap)
        lines.append("| 工具名称 | 调用次数 | 错误次数 | 错误率 | 频次热力图 |")
        lines.append("| :--- | :--- | :--- | :--- | :--- |")
        for item in heatmap:
            calls = int(item.get("calls", 0))
            bar = _ascii_bar(calls, max_calls, width=24)
            lines.append(
                f"| `{item.get('tool')}` | `{calls}` | `{item.get('errors', 0)}` | "
                f"`{item.get('error_rate', 0.0):.1%}` | `{bar}` |"
            )
    else:
        lines.append("_本次运行未记录到工具调用。_")
    lines.append("")

    # 6. Root-Cause Friction Attribution
    lines.append("## 6. 失败与摩擦根因归因分析")
    lines.append("")
    lines.append("### 6.1 四维根因归因分布")
    lines.append("")
    lines.append("| 根因归因维度 | 事件数 | 占比 | 涉及套件 | 细分摩擦类别 |")
    lines.append("| :--- | :--- | :--- | :--- | :--- |")
    for rc_key, label in ROOT_CAUSE_LABELS.items():
        bucket = rc_breakdown.get(rc_key) or {}
        cats = ", ".join(f"{k}({v})" for k, v in (bucket.get("categories") or {}).items()) or "-"
        suites_str = ", ".join(bucket.get("suites") or []) or "-"
        lines.append(
            f"| **{label}** | `{bucket.get('count', 0)}` | `{bucket.get('share', 0.0):.1%}` | "
            f"`{suites_str}` | `{cats}` |"
        )
    lines.append("")

    lines.append("### 6.2 Top-N 摩擦根因聚类")
    lines.append("")
    if top_friction:
        lines.append("| 排名 | 摩擦类别 | 主导根因 | 次数 | 占比 | 涉及用例 | 示例详情 |")
        lines.append("| :--- | :--- | :--- | :--- | :--- | :--- | :--- |")
        for item in top_friction:
            rc_label = ROOT_CAUSE_LABELS.get(item.get("dominant_root_cause", ""), item.get("dominant_root_cause", ""))
            cases_str = ", ".join(item.get("cases") or [])
            sample = str(item.get("sample_detail", "")).replace("|", "\\|")
            lines.append(
                f"| #{item.get('rank')} | `{item.get('category')}` | {rc_label} | "
                f"`{item.get('count')}` | `{item.get('share', 0.0):.1%}` | `{cases_str}` | {sample} |"
            )
    else:
        lines.append("_0 摩擦事件（全部用例零摩擦、零错误通过）。_")
    lines.append("")

    # 7. Raw Trace Index
    lines.append("## 7. 原始 Trace 与报告索引")
    lines.append("")
    if out_dir is not None:
        lines.append(f"- 结构化报告 JSON: [report.json](file://{(out_dir / 'report.json').resolve()})")
    else:
        lines.append("- 结构化报告 JSON: `report.json`")
    for s in suites:
        for c in s.get("cases") or []:
            tpath = c.get("trace_path")
            if not tpath:
                continue
            if out_dir is not None:
                abs_t = (out_dir / tpath).resolve()
                lines.append(
                    f"- `{s.get('dimension')}` / `{c.get('case_id')}`: [{tpath}](file://{abs_t})"
                )
            else:
                lines.append(f"- `{s.get('dimension')}` / `{c.get('case_id')}`: `{tpath}`")
    lines.append("")
    return "\n".join(lines)


def write_reports(
    out_dir: Path,
    report: dict[str, Any],
    *,
    scrubber: SecretScrubber,
) -> tuple[Path, Path]:
    out_dir.mkdir(parents=True, exist_ok=True)
    clean_report = scrubber.scrub_obj(report)
    json_path = out_dir / "report.json"
    md_path = out_dir / "report.md"

    json_text = scrubber.scrub_text(json.dumps(clean_report, indent=2, ensure_ascii=False) + "\n")
    json_path.write_text(json_text, encoding="utf-8")

    md_text = scrubber.scrub_text(render_markdown_report(clean_report, out_dir=out_dir))
    md_path.write_text(md_text, encoding="utf-8")
    return json_path, md_path
