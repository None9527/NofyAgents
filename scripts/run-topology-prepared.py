#!/usr/bin/env python3
"""Execute the exact prepared numeric-v2 plan using a synthetic local provider only."""
from __future__ import annotations

import argparse
import importlib.util
from pathlib import Path
import subprocess
import sys

from live_eval import topology_execution


def main():
    root = Path(__file__).resolve().parents[1]
    spec = importlib.util.spec_from_file_location("topology_live", root / "scripts/run-topology-live.py")
    runner = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(runner)
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--plan-dir", required=True)
    parser.add_argument("--plan-digest", required=True)
    parser.add_argument("--out-dir", required=True)
    parser.add_argument("--nofyd-bin", default=str(root / "target/debug/nofyd"))
    parser.add_argument("--synthetic-local", action="store_true", required=True)
    args = parser.parse_args()
    try:
        return topology_execution.execute(args, runner.trial)
    except (RuntimeError, ValueError, KeyError, OSError, subprocess.SubprocessError):
        # Validation can involve private artifact material; do not print input
        # values or subprocess output. A post-admission error is retained in
        # the private output report, never retried automatically.
        print("Prepared topology preflight or execution setup refused", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
