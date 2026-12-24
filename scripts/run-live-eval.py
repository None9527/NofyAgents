#!/usr/bin/env python3
"""One-click self-bootstrapping Live-LLM comprehensive evaluation runner (S1-S8).

Bootstraps an isolated private 0700 state_dir, launches real `nofyd` + sibling
`nofy-proc-daemon`, configures `presets/main-agent` against any real OpenAI-compatible
LLM endpoint, executes selected S1-S8 suites end-to-end, guarantees zero lingering
processes on exit, and writes sanitized `report.json`, Chinese `report.md`, and
per-case JSONL traces to `--out-dir`.
"""
from __future__ import annotations

import argparse
import json
from pathlib import Path
import signal
import subprocess
import sys
import time
from typing import Any

ROOT = Path(__file__).resolve().parents[1]
SCRIPTS_DIR = Path(__file__).resolve().parent
if str(SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPTS_DIR))

from live_eval.client import NofyHttpClient
from live_eval.daemon import DEFAULT_API_KEY_REF, NofyDaemonManager
from live_eval.main_agent import normalize_base_url
from live_eval.report import assemble_report, build_suite_summary, write_reports, write_trace_jsonl
from live_eval.security import SecretScrubber
from live_eval.suites import LiveEvalContext, SUITE_DISPATCH
from live_eval.telemetry import CaseTelemetry

DEFAULT_MANIFEST = ROOT / "benchmarks" / "live" / "manifest.json"
DEFAULT_NOFYD_BIN = ROOT / "target" / "debug" / "nofyd"
DEFAULT_NOFY_BIN = ROOT / "target" / "debug" / "nofy"
DEFAULT_OUT_DIR = Path("/tmp/nofy-live-eval-report")


def git_head_short(repo_root: Path = ROOT) -> str:
    res = subprocess.run(
        ["git", "rev-parse", "--short", "HEAD"],
        cwd=str(repo_root),
        text=True,
        capture_output=True,
        check=False,
    )
    return res.stdout.strip() if res.returncode == 0 else "unknown"


def load_manifest(path: Path) -> dict[str, Any]:
    data = json.loads(path.read_text(encoding="utf-8"))
    if not isinstance(data, dict) or not isinstance(data.get("suites"), list):
        raise ValueError(f"invalid live eval manifest: {path}")
    return data


def select_suites(manifest: dict[str, Any], raw_selector: str) -> list[dict[str, Any]]:
    suites = manifest.get("suites") or []
    cleaned = raw_selector.strip()
    if not cleaned or cleaned.lower() == "all":
        return list(suites)
    wanted = [tok.strip().upper() for tok in cleaned.split(",") if tok.strip()]
    by_id = {str(s.get("suite_id", "")).upper(): s for s in suites}
    by_slug = {str(s.get("slug", "")).upper(): s for s in suites}
    selected: list[dict[str, Any]] = []
    seen: set[str] = set()
    for tok in wanted:
        entry = by_id.get(tok) or by_slug.get(tok)
        if entry is None:
            valid = ", ".join(sorted(by_id.keys()))
            raise ValueError(f"unknown suite selector `{tok}` (valid: all, {valid})")
        sid = str(entry["suite_id"])
        if sid not in seen:
            selected.append(entry)
            seen.add(sid)
    return selected


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Run Nofy S1-S8 comprehensive Live-LLM evaluation suite with full telemetry and Chinese report."
    )
    parser.add_argument(
        "--base-url",
        default="http://127.0.0.1:30000/v1",
        help="OpenAI-compatible LLM base URL (default: http://127.0.0.1:30000/v1).",
    )
    parser.add_argument(
        "--model",
        default="qwen4-35b-a3b",
        help="Target LLM model ID (default: qwen4-35b-a3b).",
    )
    parser.add_argument(
        "--api-key-env",
        default=None,
        help="Optional environment variable holding the LLM API key (never written to disk or logs).",
    )
    parser.add_argument(
        "--allow-private",
        action="store_true",
        help="Allow non-loopback private network LLM endpoints (loopback is always allowed with HTTP opt-in).",
    )
    parser.add_argument(
        "--suites",
        default="all",
        help="Comma-separated suite IDs (e.g. S1,S2,S6) or `all` (default: all).",
    )
    parser.add_argument(
        "--out-dir",
        default=str(DEFAULT_OUT_DIR),
        help=f"Output directory for report.json, report.md, and traces/ (default: {DEFAULT_OUT_DIR}).",
    )
    parser.add_argument(
        "--concurrency",
        type=int,
        default=1,
        help="Conservative runner concurrency hint (default: 1 for single-GPU local models).",
    )
    parser.add_argument(
        "--nofyd-bin",
        default=str(DEFAULT_NOFYD_BIN),
        help="Path to nofyd binary (sibling nofy-proc-daemon must reside in the same directory).",
    )
    parser.add_argument(
        "--nofy-bin",
        default=str(DEFAULT_NOFY_BIN),
        help="Path to nofy CLI binary.",
    )
    parser.add_argument(
        "--manifest",
        default=str(DEFAULT_MANIFEST),
        help="Path to benchmarks/live/manifest.json.",
    )
    parser.add_argument(
        "--case-timeout-sec",
        type=float,
        default=None,
        help="Optional global timeout override (seconds) for individual cases/polls.",
    )
    parser.add_argument(
        "--keep-state",
        action="store_true",
        help="Retain temporary state_dir on disk after stopping all processes (debug only).",
    )
    return parser.parse_args(argv)


def _print_console_summary(report: dict[str, Any], json_path: Path, md_path: Path) -> None:
    s = report["summary"]
    print(
        f"\nLive-LLM Eval Complete: suites={s['passed_suites']}/{s['total_suites']} "
        f"cases={s['passed_cases']}/{s['total_cases']} ({s['resolved_rate']:.1%}) "
        f"sandbox_verified={s['sandbox_verified']} tokens={s['total_confirmed_tokens']} "
        f"budget_err={s['budget_accounting_error']} malformed={s['malformed_tool_calls']} "
        f"max_diag={s['max_diagnosis_bytes']}B orphans={s['orphan_process_count']} "
        f"wall_ms={s['total_wall_ms']}"
    )
    for suite in report["suites"]:
        print(
            f"  [{suite['dimension']}] {suite['suite_id']}: verdict={suite['verdict']} "
            f"cases={suite['passed_cases']}/{suite['total_cases']} "
            f"tokens={suite['total_confirmed_tokens']} budget_err={suite['budget_accounting_error']} "
            f"tools={suite['tool_calls']} (err={suite['tool_errors']}/mal={suite['malformed_tool_calls']}) "
            f"wall_ms={suite['wall_ms']}"
        )
    print(f"Report JSON : {json_path}")
    print(f"Report MD   : {md_path}")


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    scrubber = SecretScrubber()

    try:
        norm_url = normalize_base_url(args.base_url)
        manifest = load_manifest(Path(args.manifest))
        selected = select_suites(manifest, args.suites)
    except (OSError, ValueError) as exc:
        print(f"live-eval-config-error: {scrubber.scrub_text(exc)}", file=sys.stderr)
        return 2

    out_dir = Path(args.out_dir).resolve()
    out_dir.mkdir(parents=True, exist_ok=True)

    # nofyd worker concurrency must be >= 4 so S4 parallel subagents & S5 in-flight sessions never deadlock,
    # while outer runner suite execution remains strictly sequential when --concurrency 1.
    daemon_worker_concurrency = max(4, int(args.concurrency))

    try:
        daemon = NofyDaemonManager(
            repo_root=ROOT,
            nofyd_bin=Path(args.nofyd_bin),
            nofy_bin=Path(args.nofy_bin),
            scrubber=scrubber,
            api_key_env=args.api_key_env,
            api_key_ref=DEFAULT_API_KEY_REF,
            concurrency=daemon_worker_concurrency,
            keep_state=args.keep_state,
        )
    except RuntimeError as exc:
        print(f"live-eval-init-error: {scrubber.scrub_text(exc)}", file=sys.stderr)
        return 2

    def _signal_handler(signum: int, _frame: Any) -> None:
        daemon.cleanup()
        raise SystemExit(128 + signum)

    prev_sigint = signal.getsignal(signal.SIGINT)
    prev_sigterm = signal.getsignal(signal.SIGTERM)
    signal.signal(signal.SIGINT, _signal_handler)
    signal.signal(signal.SIGTERM, _signal_handler)

    suite_results: list[dict[str, Any]] = []
    cleanup_stats: dict[str, Any] = {}
    t_all = time.monotonic()

    try:
        url = daemon.start(startup_timeout_sec=30.0)
        print(
            f"Bootstrapped isolated nofyd at {url} | model={args.model} | "
            f"base_url={norm_url} | suites={[s['suite_id'] for s in selected]}",
            flush=True,
        )
        client = NofyHttpClient(url, daemon.token, scrubber=scrubber, default_timeout=60.0)
        eval_ctx = LiveEvalContext(
            repo_root=ROOT,
            out_dir=out_dir,
            daemon=daemon,
            client=client,
            scrubber=scrubber,
            base_url=norm_url,
            model=args.model,
            has_api_key=bool(args.api_key_env),
            api_key_ref=DEFAULT_API_KEY_REF,
            allow_private=bool(args.allow_private),
            concurrency=max(1, int(args.concurrency)),
            case_timeout_override=args.case_timeout_sec,
        )

        for spec in selected:
            sid = str(spec["suite_id"]).upper()
            runner_fn = SUITE_DISPATCH.get(sid)
            if runner_fn is None:
                print(f"Skipping unsupported suite_id={sid}", file=sys.stderr)
                suite_results.append(build_suite_summary(spec["slug"], sid, spec["title"], []))
                continue
            print(f"\n>>> Running [{sid}] {spec['title']} ...", flush=True)
            t_s = time.monotonic()
            try:
                res = runner_fn(eval_ctx, spec)
            except Exception as exc:
                err_msg = scrubber.scrub_text(exc)
                err_case = CaseTelemetry(
                    suite_id=sid,
                    case_id=f"{sid.lower()}-suite-setup-error",
                    title=f"{sid} suite setup/orchestration exception",
                    status="error",
                    verdict="error",
                    wall_ms=int((time.monotonic() - t_s) * 1000),
                )
                err_case.add_assertion("suite_orchestration", False, "no unhandled exception", err_msg)
                err_case.trace_path = write_trace_jsonl(
                    out_dir,
                    sid,
                    err_case.case_id,
                    [{"record_type": "error", "message": err_msg}],
                    scrubber=scrubber,
                )
                err_case.finalize()
                res = build_suite_summary(spec["slug"], sid, spec["title"], [err_case])
                print(f"!!! [{sid}] suite error: {err_msg}", file=sys.stderr, flush=True)
            elapsed_s = time.monotonic() - t_s
            suite_results.append(res)
            print(
                f"<<< Finished [{sid}] verdict={res['verdict']} "
                f"({res['passed_cases']}/{res['total_cases']} cases, {elapsed_s:.1f}s, "
                f"tokens={res['total_confirmed_tokens']})",
                flush=True,
            )
    except Exception as exc:
        print(f"live-eval-fatal: {scrubber.scrub_text(exc)}", file=sys.stderr)
        return 1
    finally:
        cleanup_stats = daemon.cleanup()
        signal.signal(signal.SIGINT, prev_sigint)
        signal.signal(signal.SIGTERM, prev_sigterm)

    meta = {
        "model": args.model,
        "base_url": norm_url,
        "api_key_env": args.api_key_env,
        "allow_private": bool(args.allow_private),
        "concurrency": max(1, int(args.concurrency)),
        "suites_requested": args.suites,
        "manifest_path": str(Path(args.manifest).resolve()),
        "git_head": git_head_short(ROOT),
        "runner_wall_ms": int((time.monotonic() - t_all) * 1000),
    }
    report = assemble_report(
        meta=meta,
        suites=suite_results,
        cleanup_stats=cleanup_stats,
        scrubber=scrubber,
    )
    json_path, md_path = write_reports(out_dir, report, scrubber=scrubber)
    _print_console_summary(report, json_path, md_path)

    all_passed = bool(suite_results) and all(s.get("verdict") == "passed" for s in suite_results)
    clean_exit = (
        all_passed
        and report["summary"]["sandbox_verified"] is True
        and report["summary"]["budget_accounting_error"] == 0
        and report["summary"]["diagnosis_within_cap"]
        and report["summary"]["orphan_process_count"] == 0
    )
    return 0 if clean_exit else 1


if __name__ == "__main__":
    raise SystemExit(main())
