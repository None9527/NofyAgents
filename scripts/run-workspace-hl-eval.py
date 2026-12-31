#!/usr/bin/env python3
"""Workspace-Native Heuristic Learning ("Beyond Gradients") Closed-Loop Eval Driver.

Proves Workspace-Native HL with ZERO new kernel abstractions:
- Main Agent evolves a real standalone Python software system (`triagekit.py`,
  regression tests under `tests/`, failure replay records under `replays/`, and
  consolidated `README.md`) inside an isolated workspace using existing workspace
  tools and Stage F async `run_command`.
- Judged strictly by an independent read-only external oracle that executes the
  compiled/evolved Python artifact against hidden held-out inputs at ZERO LLM tokens.

Modes:
  --mode dry-run    Validate workload disjointness, zero-gold-leakage, and print
                    an operator-ready command for an authorized real-model campaign.
  --mode calibrate  Run all positive/negative calibration controls (known-bad,
                    baseline-v1, evolved-v2, compressed-v3, obfuscated-cheat).
  --mode offline    Run full 3-wave (+ Wave-1 failure->replay->fix) closed-loop
                    campaign against a 100% deterministic loopback scripted provider
                    routed through the real `live_eval.campaign_gateway` (0 paid calls).
  --mode live       Operator-authorized real-model campaign (requires explicit
                    `--authorize-live`, `--nofyd-bin`, `--nofy-bin`, `--state-dir`,
                    and `NOFY_RSI_LIVE_*` environment variables).
"""
from __future__ import annotations

import argparse
import json
import os
from pathlib import Path
import sys
import tempfile

SCRIPTS_DIR = Path(__file__).resolve().parent
if str(SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPTS_DIR))

from live_eval.workspace_hl_runner import (  # noqa: E402
    run_calibration,
    run_dry_run,
    run_live_campaign,
    run_offline_closed_loop,
)


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--mode",
        choices=("dry-run", "calibrate", "offline", "live"),
        default="dry-run",
        help="Execution mode (default: dry-run; live requires --authorize-live).",
    )
    parser.add_argument(
        "--state-dir",
        type=Path,
        default=None,
        help="Private output directory for receipts & gateway ledger (auto-temp in offline mode if omitted).",
    )
    parser.add_argument(
        "--executor",
        choices=("auto", "loopback", "nofyd"),
        default="auto",
        help="Offline executor backend: auto uses nofyd if built else loopback confined executor.",
    )
    parser.add_argument("--nofyd-bin", type=Path, default=None, help="Path to built nofyd binary.")
    parser.add_argument("--nofy-bin", type=Path, default=None, help="Path to built nofy CLI binary.")
    parser.add_argument(
        "--native-sandbox",
        action="store_true",
        help="In calibrate mode, use NativeSandboxOracle via real nofyd instead of IsolatedSubprocessOracle.",
    )
    parser.add_argument(
        "--keep-state",
        action="store_true",
        help="Preserve isolated workspace/state directories after offline completion.",
    )
    parser.add_argument(
        "--request-limit",
        type=int,
        default=240,
        help="Campaign gateway physical request ceiling for live mode.",
    )
    parser.add_argument(
        "--observer-seconds",
        type=int,
        default=480,
        help="Per-turn observer timeout in seconds for live mode.",
    )
    parser.add_argument(
        "--authorize-live",
        action="store_true",
        help="Explicit operator authorization gate required for --mode live.",
    )
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    os.umask(0o077)
    args = parse_args(argv)

    if args.mode == "dry-run":
        report = run_dry_run()
        print(json.dumps(report, indent=2, sort_keys=True))
        return 0 if report.get("ok") else 1

    if args.mode == "calibrate":
        report = run_calibration(
            nofyd_bin=args.nofyd_bin,
            nofy_bin=args.nofy_bin,
            use_native_sandbox=args.native_sandbox,
        )
        print(json.dumps(report, indent=2, sort_keys=True))
        return 0 if report.get("ok") else 1

    if args.mode == "offline":
        temp_owner: tempfile.TemporaryDirectory[str] | None = None
        state_dir = args.state_dir
        if state_dir is None:
            temp_owner = tempfile.TemporaryDirectory(prefix="nofy-workspace-hl-offline-")
            state_dir = Path(temp_owner.name) / "run"
        try:
            report = run_offline_closed_loop(
                state_dir,
                executor_mode=args.executor,
                nofyd_bin=args.nofyd_bin,
                nofy_bin=args.nofy_bin,
                keep_state=args.keep_state,
            )
            print(json.dumps(report, indent=2, sort_keys=True))
            return 0 if report.get("ok") else 1
        finally:
            if temp_owner is not None and not args.keep_state:
                temp_owner.cleanup()

    # --mode live
    if not args.authorize_live:
        print(
            json.dumps(
                {
                    "ok": False,
                    "mode": "live",
                    "error": "live mode requires explicit --authorize-live operator flag; no paid API call was made",
                },
                indent=2,
            )
        )
        return 2
    if args.state_dir is None or args.nofyd_bin is None or args.nofy_bin is None:
        print(
            json.dumps(
                {
                    "ok": False,
                    "mode": "live",
                    "error": "live mode requires --state-dir, --nofyd-bin, and --nofy-bin",
                },
                indent=2,
            )
        )
        return 2
    report = run_live_campaign(
        args.state_dir,
        nofyd_bin=args.nofyd_bin,
        nofy_bin=args.nofy_bin,
        request_limit=args.request_limit,
        observer_seconds=args.observer_seconds,
    )
    print(json.dumps(report, indent=2, sort_keys=True))
    return 0 if report.get("ok") else 1


if __name__ == "__main__":
    raise SystemExit(main())
