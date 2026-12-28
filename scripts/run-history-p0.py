#!/usr/bin/env python3
"""Run C9 native checkpoint profile in one process per archive size.

Build the ignored Rust diagnostic first; pass its test executable. This
wrapper excludes Cargo compilation from process measurements and never
uses a user database or a provider. GNU time counters are optional.
"""
from __future__ import annotations

import argparse
import json
import math
import os
import shutil
import subprocess
import time
from pathlib import Path


def percentile(values, p):
    data = sorted(values)
    return data[max(0, math.ceil(p * len(data)) - 1)]


def metrics(row):
    fields = ["clone_us", "save_us", "load_us", "postload_verify_us"]
    return {
        field: {"p50_us": percentile([x[field] for x in row["samples"]], 0.5),
                "p95_us": percentile([x[field] for x in row["samples"]], 0.95)}
        for field in fields
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", required=True, type=Path)
    parser.add_argument("--out", required=True, type=Path)
    parser.add_argument("--sizes", type=int, nargs="+", choices=(1, 10, 100), default=[1, 10, 100])
    parser.add_argument("--segments", type=int, default=10)
    parser.add_argument("--repeats", type=int, default=9)
    parser.add_argument("--components", action="store_true", help="Also time independent fetch/hash/decode replay.")
    args = parser.parse_args()
    if len(set(args.sizes)) != len(args.sizes):
        parser.error("fixture sizes must be distinct")
    binary = args.binary.resolve(strict=True)
    if not binary.is_file():
        parser.error("test binary must be a file")
    args.out.mkdir(mode=0o700, parents=False, exist_ok=False)
    rows = []
    gnu_time = None
    command = shutil.which("time")
    if command:
        version = subprocess.run([command, "--version"], capture_output=True, text=True)
        if version.returncode == 0 and "GNU" in version.stdout:
            gnu_time = command
    for size in args.sizes:
        env = {**os.environ, "NOFY_HISTORY_P0_MIB": str(size), "NOFY_HISTORY_P0_SEGMENTS": str(args.segments),
               "NOFY_HISTORY_P0_REPEATS": str(args.repeats), "NOFY_HISTORY_P0_COMPONENTS": "1" if args.components else "0", "LC_ALL": "C"}
        log = args.out / f"history-{size}mib.log"
        counters = args.out / f"history-{size}mib.time"
        invocation = [str(binary), "--exact", "history_p0", "--ignored", "--nocapture"]
        if gnu_time:
            invocation = [gnu_time, "-v", "-o", str(counters), *invocation]
        start = time.monotonic()
        with log.open("x", encoding="utf-8") as stream:
            completed = subprocess.run(invocation, env=env, stdout=stream, stderr=subprocess.STDOUT)
        labels = [line.split("history_p0 ", 1)[1] for line in log.read_text().splitlines()
                  if "history_p0 {" in line]
        if completed.returncode != 0 or len(labels) != 1:
            raise RuntimeError(f"native history fixture {size} MiB did not complete; see {log.name}")
        row = json.loads(labels[0])
        row["reported_stats"] = metrics(row)
        row["whole_test_process_seconds"] = time.monotonic() - start
        row["process_counters"] = None
        if counters.is_file():
            selected = {}
            for line in counters.read_text().splitlines():
                key, sep, value = line.strip().partition(":")
                key = key.lower()
                if sep and key in {"maximum resident set size (kbytes)", "file system inputs", "file system outputs",
                                   "user time (seconds)", "system time (seconds)", "major (requiring i/o) page faults",
                                   "minor (reclaiming a frame) page faults"}:
                    selected[key] = value.strip()
            row["process_counters"] = selected
        rows.append(row)
        (args.out / f"history-{size}mib.json").write_text(json.dumps(row, indent=2) + "\n")
        print(json.dumps({"size_mib":size,"stats":row["reported_stats"],
                          "physical":row["final"],"process_counters":row["process_counters"]}),flush=True)
    (args.out / "summary.json").write_text(json.dumps({"complete": True, "provider_calls":0,
        "note":"GNU time reports the whole isolated test process, including fixture construction and verification; WAL file size is not disk write bytes.",
        "rows":rows}, indent=2) + "\n")


if __name__ == "__main__":
    main()
