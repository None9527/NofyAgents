#!/usr/bin/env python3
"""C11 matched no-provider-billing diagnostic through the actual Host."""
from __future__ import annotations

import argparse
import ast
import hashlib
import json
import math
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]


def stats(values):
    if not values:
        return None
    if any(v is None for v in values):
        return None
    seq = sorted(values)
    return {
        "n": len(seq),
        "p50": seq[math.ceil(len(seq) * .50) - 1],
        "p95": seq[math.ceil(len(seq) * .95) - 1],
        "min": seq[0],
        "max": seq[-1],
    }


def recorded_rows(log):
    rows = []
    cleanups = []
    for line in log.read_text(encoding="utf-8").splitlines():
        if line.startswith("{"):
            row = json.loads(line)
            if isinstance(row, dict) and isinstance(row.get("stress"), bool):
                rows.append(row)
        elif line.startswith("cleanup "):
            cleanups.append(ast.literal_eval(line.removeprefix("cleanup ")))
    return rows, cleanups


def file_hash(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def summarize(row):
    metrics = row["timing_ms"]
    timeline = metrics["provider_timeline"][0]
    host = row["process_profile"]["host"]
    client = row["process_profile"]["client"]
    delta = host["run_delta"] or {}
    client_delta = client["run_delta"] or {}
    settle = host["settled"] or {}
    events = row["event_clock_ms"]
    return {
        "wall_ms": row["wall_s"] * 1000,
        "admission_ms": metrics["session_send"],
        "request_ingress_from_send_ms": timeline["request_ingress_from_send"],
        "provider_read_decode_ms": timeline["request_body_read_and_decode"],
        "response_send_complete_from_send_ms": timeline["response_send_complete_from_send"],
        "send_complete_to_observed_settle_ms": timeline["provider_send_complete_to_observed_settle"],
        "collect_after_settle_ms": metrics["collect_after_settle"],
        "host_cpu_ms": (delta["cpu_user_ms"] + delta["cpu_system_ms"]) if "cpu_user_ms" in delta and "cpu_system_ms" in delta else None,
        "client_cpu_ms": (client_delta["cpu_user_ms"] + client_delta["cpu_system_ms"]) if "cpu_user_ms" in client_delta and "cpu_system_ms" in client_delta else None,
        "host_rchar": delta.get("rchar"), "host_wchar": delta.get("wchar"),
        "host_read_bytes": delta.get("read_bytes"), "host_write_bytes": delta.get("write_bytes"),
        "host_settled_rss_bytes": settle.get("VmRSS"),
        "host_cumulative_hwm_bytes": settle.get("VmHWM"),
        "last_delta_to_model_completed_ms": events["last_delta_to_model_completed"],
        "model_completed_to_terminal_ms": events["model_completed_to_terminal"],
        "wire_bytes": row["provider"][0]["bytes"],
    }


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--nofyd-bin", required=True, type=Path)
    p.add_argument("--nofy-bin", required=True, type=Path)
    p.add_argument("--out", required=True, type=Path)
    p.add_argument("--repeats", type=int, default=3)
    p.add_argument("--history-turns", type=int, default=12)
    p.add_argument("--history-bytes", type=int, default=14000)
    p.add_argument("--frames", type=int, default=7000)
    a = p.parse_args()
    if min(a.repeats, a.history_turns, a.history_bytes, a.frames) <= 0:
        p.error("all dimensions must be positive")
    binary = [a.nofyd_bin.resolve(strict=True), a.nofy_bin.resolve(strict=True)]
    a.out.mkdir(mode=0o700, parents=False, exist_ok=False)
    manifest = {
        "protocol": "nofy.c11.friction-profile/v1",
        "commit": subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=ROOT, text=True).strip(),
        "binary_sha256": {b.name: file_hash(b) for b in binary},
        "fixture_runner_sha256": hashlib.sha256((ROOT / "scripts/run-b5-stream-profile.py").read_bytes()).hexdigest(),
        "repeats": a.repeats, "history_turns": a.history_turns, "history_bytes": a.history_bytes,
        "frames": a.frames, "paid_requests": 0,
        "note": "No actual inference. Event timestamps are not fsync timings. Host high-water RSS is cumulative. p95 with three samples is descriptive maximum, not a distribution guarantee.",
    }
    (a.out / "manifest.json").write_text(json.dumps(manifest, indent=2) + "\n")
    arms = [(0, 0, False), (0, a.frames, False),
            (a.history_turns, 0, False), (a.history_turns, a.frames, False),
            (a.history_turns, 0, True), (a.history_turns, a.frames, True)]
    observations = []
    for i in range(a.repeats):
        for turns, frames, restart in (arms if i % 2 == 0 else list(reversed(arms))):
            case = f"r{i+1}-t{turns}-f{frames}-restart{int(restart)}"
            log = a.out / (case + ".log")
            cmd = [sys.executable, str(ROOT / "scripts/run-b5-stream-profile.py"),
                   "--nofyd-bin", str(binary[0]), "--nofy-bin", str(binary[1]),
                   "--frames", str(frames), "--history-turns", str(turns),
                   "--history-bytes", str(a.history_bytes), "--single-stress",
                   "--process-profile", "--checkpoint-profile"]
            if restart:
                cmd += ["--restart-after", str(turns - 1)]
            with log.open("x", encoding="utf-8") as out:
                result = subprocess.run(cmd, cwd=ROOT, stdout=out, stderr=subprocess.STDOUT)
            rows, cleanups = recorded_rows(log)
            stress = [row for row in rows if row["stress"]]
            ok = result.returncode == 0 and len(rows) == turns + 1 and len(stress) == 1
            ok = ok and all(row["status"] == "completed" and not row["timeout"] for row in rows)
            ok = ok and len(cleanups) == 1 and cleanups[0].get("remaining_orphans") == 0 and cleanups[0].get("zombies") == 0
            if ok:
                row = stress[0]
                ok = (row["physical"] == 1 and len(row["provider"]) == 1 and
                      row["provider"][0]["frames"] == frames)
            obs = {"case": case, "turns": turns, "frames": frames, "restart": restart,
                   "exit_code": result.returncode, "rows": len(rows), "cleanup": cleanups, "accepted": ok,
                   "metrics": summarize(stress[0]) if ok else None,
                   "request_sha256": stress[0]["provider"][0]["request_sha256"] if ok else None}
            observations.append(obs)
            with (a.out / "observations.jsonl").open("a", encoding="utf-8") as out:
                out.write(json.dumps(obs) + "\n")
            print(json.dumps(obs), flush=True)
    aggregates = []
    for turns, frames, restart in arms:
        items = [x for x in observations if (x["turns"], x["frames"], x["restart"]) == (turns, frames, restart)]
        accepted = [x for x in items if x["accepted"]]
        fields = list(accepted[0]["metrics"]) if accepted else []
        aggregates.append({
            "turns": turns, "frames": frames, "restart": restart,
            "attempted": len(items), "accepted": len(accepted),
            "request_digests": sorted(set(x["request_sha256"] for x in accepted)),
            "metrics": {k: stats([x["metrics"][k] for x in accepted]) for k in fields},
        })
    complete = all(x["accepted"] for x in observations)
    (a.out / "summary.json").write_text(json.dumps({"complete": complete, "arms": aggregates}, indent=2) + "\n")
    return 0 if complete else 1


if __name__ == "__main__":
    raise SystemExit(main())

