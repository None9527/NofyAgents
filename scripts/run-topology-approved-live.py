#!/usr/bin/env python3
"""Execute one explicitly authorized, bounded, mirrored topology campaign."""
from __future__ import annotations

import argparse
import importlib.util
from pathlib import Path
import subprocess
import sys

from live_eval import topology_execution


def main():
    root = Path(__file__).resolve().parents[1]
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--approved-live", action="store_true", required=True)
    parser.add_argument("--preflight-only", action="store_true")
    parser.add_argument("--plan-dir", required=True)
    parser.add_argument("--plan-digest", required=True)
    parser.add_argument("--approval-dir", required=True)
    parser.add_argument("--out-dir")
    parser.add_argument("--nofyd-bin", default=str(root / "target/debug/nofyd"))
    args = parser.parse_args()
    try:
        if args.preflight_only:
            if args.out_dir is not None:
                raise ValueError("static preflight does not create an execution directory")
            topology_execution.validate_live_preflight(args)
            print("Approved live topology static preflight passed; no dispatch")
            return 0
        if not args.out_dir:
            raise ValueError("execution directory required")
        spec = importlib.util.spec_from_file_location("topology_live", root / "scripts/run-topology-live.py")
        runner = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(runner)
        return topology_execution.execute(args, runner.trial, approved_live=True)
    except (RuntimeError, ValueError, KeyError, OSError, subprocess.SubprocessError):
        # Do not print secrets, private provider details or subprocess output.
        print("Approved live topology preflight or setup refused", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
