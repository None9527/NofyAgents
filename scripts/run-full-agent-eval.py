#!/usr/bin/env python3
"""Operator entrypoint for the new shared-authority real-model evaluation."""
from __future__ import annotations

import argparse
import contextlib
import hashlib
import json
import os
from pathlib import Path
import secrets
import selectors
import subprocess
import sqlite3
import sys
import time
import urllib.request

from live_eval.client import NofyHttpClient
from live_eval.context_quality_runner import run_context_quality
from live_eval.daemon import NofyDaemonManager
from live_eval.main_agent import deploy_main_agent_project, main_agent_preset_version
from live_eval.longitudinal_runner import run_longitudinal
from live_eval.autonomy_runner import run_autonomy
from live_eval.snapshot_cold_runner import run_snapshot_cold
from live_eval.security import SecretScrubber
from live_eval.telemetry import measured_run_stats
from live_eval.physical_call_receipts import measured_physical_calls, physical_dispatch_matches

ROOT = Path(__file__).resolve().parents[1]
LOCAL_KEY_ENV = "NOFY_EVAL_GATEWAY_TOKEN"
UPSTREAM_NAMES = ("NOFY_RSI_LIVE_BASE_URL", "NOFY_RSI_LIVE_API_KEY")
REQUEST_LIMIT = 1500
WINDOW_SECONDS = 21600

PILOT = [
    {"id": "direct-stream", "prompt": "Calculate (37 * 19) + 104. Do not use tools. Return only the integer.",
     "expected": "807", "mode": "direct"},
    {"id": "tool-json", "prompt": "Read pilot_input.json in this workspace. Return exactly the raw JSON object containing product=units*price and tag copied from the file; no fences or other text.",
     "expected": {"product": 391, "tag": "pilot-amber-41"}, "mode": "tool"},
    {"id": "delegate", "prompt": "This is a child execution protocol test, not an autonomy task. Actually launch two attached child tasks to calculate 19*23 and 17*31 independently, inspect their results, then return exactly the JSON object with left, right, and sum as integers.",
     "expected": {"left": 437, "right": 527, "sum": 964}, "mode": "delegate"},
]


def canonical(value):
    return json.dumps(value, ensure_ascii=False, sort_keys=True, separators=(",", ":"))


def write_once(path, value):
    with path.open("x", encoding="utf-8") as fh:
        fh.write(canonical(value) + "\n")
        fh.flush()
        os.fsync(fh.fileno())


class GatewaySession:
    def __init__(self, state: Path, *, request_limit=REQUEST_LIMIT, observe_context=False, observe_shape=False, port=0, allow_loopback_http=False):
        self.state = state
        self.request_limit=request_limit
        self.port=port
        self.observe_context=observe_context
        self.observe_shape=observe_shape
        self.allow_loopback_http=allow_loopback_http
        self.model = os.environ["NOFY_RSI_LIVE_MODEL"]
        self.token = secrets.token_hex(32)
        self.base_url = None
        self.proc = None

    def __enter__(self):
        for n in UPSTREAM_NAMES:
            if not os.environ.get(n):
                raise RuntimeError("missing authorized provider environment")
        env = os.environ.copy()
        env[LOCAL_KEY_ENV] = self.token
        # Only the dedicated gateway process gets the original credentials.
        for n in UPSTREAM_NAMES:
            os.environ.pop(n, None)
        os.environ[LOCAL_KEY_ENV] = self.token
        try:
            self.proc = subprocess.Popen(
                [sys.executable, "-B", "-m", "live_eval.campaign_gateway",
                 "--state-dir", str(self.state / "authority"),
                 "--request-limit", str(self.request_limit), "--window-seconds", str(WINDOW_SECONDS), "--port", str(self.port)]
                + (["--observe-context"] if self.observe_context else [])
                 + (["--observe-shape"] if self.observe_shape else [])
                 + (["--allow-loopback-http"] if self.allow_loopback_http else []),
                cwd=ROOT / "scripts", env=env, stdout=subprocess.PIPE,
                stderr=subprocess.DEVNULL, text=True,
            )
            with selectors.DefaultSelector() as sel:
                sel.register(self.proc.stdout, selectors.EVENT_READ)
                if not sel.select(timeout=10):
                    raise RuntimeError("campaign gateway startup timed out")
                ready = json.loads(self.proc.stdout.readline())
            if ready.get("state") != "ready" or type(ready.get("port")) is not int:
                raise RuntimeError("campaign gateway did not start")
            self.base_url = f"http://127.0.0.1:{ready['port']}/v1"
            return self
        except BaseException:
            self.close()
            raise
        finally:
            for n in UPSTREAM_NAMES:
                env.pop(n, None)

    def summary(self):
        req = urllib.request.Request(
            self.base_url.removesuffix("/v1") + "/campaign/status",
            headers={"Authorization": "Bearer " + self.token},
        )
        # The gateway is explicitly loopback, never use a system proxy.
        opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
        with opener.open(req, timeout=10) as resp:
            return json.load(resp)

    def context_receipts(self, before, after):
        if not self.observe_context:
            raise RuntimeError("campaign has no actual provider context observer")
        lo,hi=before["admitted_attempts"],after["admitted_attempts"]
        # Read by exact durable attempt ID interval; verify coverage and
        # settled state instead of assuming a context match reached provider.
        db_path=self.state/"authority"/"dispatch.sqlite3"
        with contextlib.closing(sqlite3.connect(db_path.as_uri()+"?mode=ro",uri=True)) as db:
            rows=db.execute("SELECT a.id,a.status,a.request_digest,c.matches,a.admitted,a.finished FROM attempt a JOIN context_receipt_v1 c ON a.id=c.attempt_id WHERE a.id>? AND a.id<=? ORDER BY a.id",(lo,hi)).fetchall()
        if [r[0] for r in rows]!=list(range(lo+1,hi+1)):
            raise RuntimeError("incomplete context receipt interval")
        if any(r[1] not in ("completed","rejected") or r[5] is None for r in rows):
            raise RuntimeError("context receipt has unsettled provider outcome")
        return [{"id":r[0],"status":r[1],"request_digest":r[2],"matches":json.loads(r[3]),"admitted_ms":int(r[4]*1000),"finished_ms":int(r[5]*1000)} for r in rows]

    def assert_open(self):
        row = self.summary()
        states = row["states"]
        if states.get("unknown", 0) or states.get("usage_unknown", 0) or states.get("admitted", 0):
            raise RuntimeError("campaign has unsettled or uncertain dispatch evidence")
        if row["admitted_attempts"] >= row["request_limit"]:
            raise RuntimeError("campaign request limit reached")
        if row["deadline"] is not None and time.time() >= row["deadline"]:
            raise RuntimeError("campaign deadline reached")
        return row

    def close(self):
        if self.proc and self.proc.poll() is None:
            self.proc.terminate()
            try:
                self.proc.wait(timeout=10)
            except subprocess.TimeoutExpired:
                self.proc.kill()
                self.proc.wait()
        if self.proc and self.proc.stdout:
            self.proc.stdout.close()
        os.environ.pop(LOCAL_KEY_ENV, None)

    def __exit__(self, *_):
        self.close()


def phase_dir(state, name, manifest):
    out = state / name
    out.mkdir(mode=0o700)
    write_once(out / "manifest.json", manifest)
    write_once(out / "admission.json", {"manifest_sha256": hashlib.sha256(canonical(manifest).encode()).hexdigest(),
                                      "started_at": time.time()})
    return out


def task_result(client, gateway, manifest_case, deploy, out, scrubber, *, session_id=None):
    before = gateway.assert_open()
    t0 = time.monotonic()
    cid = manifest_case["id"]
    # Persist the intent before admitting work; a crashed phase cannot silently rerun.
    write_once(out / (cid + ".intent.json"), {"case": cid, "release": deploy["release"],
                                             "gateway_before": before})
    payload = {"session_id": session_id, "text": manifest_case["prompt"]} if session_id else {
        "system": deploy["system"], "release": deploy["release"], "program": "main",
        "text": manifest_case["prompt"]}
    if "approval_mode" in manifest_case:
        # An isolated operator-selected mode is distinct from a model asking
        # to approve its own child command. Never infer this from the prompt.
        payload["approval_mode"] = manifest_case["approval_mode"]
    sent = client.expect_ok(client.session_send(payload), cid)
    rid = str(sent["run_id"])
    write_once(out / (cid + ".run.json"), {"run_id": rid, "session_id": sent.get("session_id")})
    return finish_task_result(client, gateway, manifest_case, deploy, out, scrubber,
                              rid=rid, session_id=sent.get("session_id"), before=before, t0=t0)


def finish_task_result(client, gateway, manifest_case, deploy, out, scrubber, *,
                       rid, session_id, before, t0, wall_prefix_ms=0):
    """Read a newly submitted or already-admitted isolated run exactly once."""
    cid = manifest_case["id"]
    kwargs = {}
    if manifest_case.get("confined_approval_workspace"):
        from live_eval.confined_workspace_smoke import fixture_root_scope
        kwargs["approval_scope"] = lambda approval: fixture_root_scope(
            approval, manifest_case["confined_approval_workspace"])
    if manifest_case.get("watch_running_approvals"):
        kwargs["watch_running_approvals"] = True
    result, timed_out = client.wait_run_settled(
        rid, timeout_sec=manifest_case.get("timeout_sec",300),
        auto_approve=manifest_case.get("approval_policy") == "auto_approve_effects",
        **kwargs,
    )
    events = client.collect_run_events(rid)
    stats = measured_run_stats(client, rid, events)
    after = gateway.summary()
    observed = (result.get("outcome") or {}).get("output", "")
    expected = manifest_case["expected"]
    match = False
    if isinstance(expected, dict):
        try:
            match = json.loads(observed) == expected
        except (ValueError, TypeError):
            pass
    elif isinstance(observed, str):
        match = observed.strip() == expected
    mode = manifest_case.get("mode")
    # Logical model_started events omit context samples and internal repair
    # attempts. Compare the exact reconciled native physical ledger against
    # the independent gateway; missing or unreconciled data must fail.
    try:
        physical_calls = measured_physical_calls(stats)
    except ValueError:
        physical_calls = None
    checks = {"goal": match, "terminal": result.get("status") == "completed" and not timed_out,
              "ledger": stats["budget_accounting_error"] == 0,
              "confirmed_usage": stats["confirmed_input_tokens"] == after["confirmed_input_tokens"] - before["confirmed_input_tokens"]
              and stats["confirmed_output_tokens"] == after["confirmed_output_tokens"] - before["confirmed_output_tokens"],
              "physical_dispatch": physical_dispatch_matches(stats, before, after),
              "settled_gateway": not any(after["states"].get(s, 0) for s in ("unknown", "usage_unknown", "admitted"))}
    if mode == "direct":
        checks["direct_no_tool"] = stats["tool_calls"] == 0 and stats["model_calls"] == 1 and physical_calls == 1
    if mode == "tool":
        checks["observed_read"] = "read_file" in stats["successful_tools"]
    if mode == "delegate":
        checks["two_child_runs"] = len(stats["subagent_run_ids"]) >= 2
    record = {"case": cid, "passed": all(checks.values()), "checks": checks, "physical_model_calls": physical_calls,
              "wall_ms": wall_prefix_ms + int(1000 * (time.monotonic() - t0)), "result": result, "stats": stats,
              "release": deploy["release"], "events": events, "session_id": session_id,
              "gateway_before": before, "gateway_after": after}
    write_once(out / (cid + ".result.json"), scrubber.scrub_obj(record))
    print(canonical({"case": cid, "passed": record["passed"], "checks": checks,
                     "logical_model_calls": stats["model_calls"], "physical_model_calls": physical_calls, "tokens": stats["total_confirmed_tokens"],
                     "status": result.get("status")}), flush=True)
    return record


def run_pilot(args, gateway):
    manifest = {"protocol": "nofy.full-agent-eval/v1", "stage": "pilot",
                "model": gateway.model, "preset_version": main_agent_preset_version(), "cases": PILOT,
                "fixture": {"units": 17, "price": 23, "tag": "pilot-amber-41"}}
    out = phase_dir(args.state_dir, "pilot", manifest)
    scrubber = SecretScrubber()
    scrubber.register(gateway.token)
    daemon = NofyDaemonManager(repo_root=ROOT, nofyd_bin=args.nofyd_bin, nofy_bin=args.nofy_bin,
                               api_key_env=LOCAL_KEY_ENV, scrubber=scrubber, concurrency=4,
                               keep_state=True)
    rows = []
    try:
        client = NofyHttpClient(daemon.start(), daemon.token, scrubber=scrubber)
        write_once(out / "host.json", {"state_dir": str(daemon.state_dir),
                                       "workspace": str(daemon.omni_ws_dir)})
        write_once(daemon.omni_ws_dir / "pilot_input.json", manifest["fixture"])
        dep = deploy_main_agent_project(client, project_id="full-eval-pilot",
                                        system_name="full-eval-pilot", base_url=gateway.base_url,
                                        model=gateway.model, workspace_dir=daemon.omni_ws_dir,
                                        has_api_key=True, api_key_ref=daemon.api_key_ref,
                                        settings_overrides={"max_concurrency": 4})
        for case in PILOT:
            row = task_result(client, gateway, case, dep, out, scrubber)
            rows.append({"case": row["case"], "passed": row["passed"], "checks": row["checks"]})
            # Halt on measurement errors, not on a model's business-task mismatch.
            if not all(row["checks"][k] for k in ("ledger", "confirmed_usage", "physical_dispatch", "settled_gateway")):
                break
    finally:
        cleanup = daemon.cleanup()
        write_once(out / "cleanup.json", cleanup)
    summary = {"passed": len(rows) == len(PILOT) and all(r["passed"] for r in rows)
               and cleanup["remaining_orphans"] == 0,
               "cases": rows, "gateway": gateway.summary(), "cleanup": cleanup}
    write_once(out / "summary.json", summary)
    return 0 if summary["passed"] else 1


def run_rsi_phase(args, gateway):
    from live_eval.longitudinal_rsi import profile_for_longitudinal_data, deployment_cases
    profile, seed, task = profile_for_longitudinal_data("rsi-live-target")
    previous = json.loads((args.state_dir / "longitudinal-memory-v2" / "summary.json").read_text())
    if not previous.get("complete"):
        raise RuntimeError("complete longitudinal memory wave comparison required before this RSI phase")
    # The optimizer receives only current documented policy corrections and
    # the fixed campaign grant, not withheld inputs or gold labels. Previous
    # phase training metrics are retained operator-side to assess reuse.
    projected = args.phase == "rsi-projected"
    compact = args.phase in ("rsi-compact","rsi-projected")
    phase_name = args.phase
    if compact:
        control = json.loads((args.state_dir / "rsi-longitudinal/results/rsi-report.json").read_text())
        if control.get("status") != "accepted_and_independently_verified":
            raise RuntimeError("compact builder comparison requires a measured accepted control")
    out = phase_dir(args.state_dir, phase_name, {"protocol":"nofy.full-agent-eval/v1",
        "stage":"knowledge-to-artifact", "compact_builder":compact,"projected_release_view":projected, "model":gateway.model, "profile":profile,
        "seed":seed, "task":task, "deployment_cases":deployment_cases(),
        "training_wave_metrics":[x for x in previous["wave_metrics"] if x["wave"] < 4]})
    cmd = [sys.executable, "-B", str(ROOT / "scripts/run-rsi-live.py"),
           "--full-eval-contract", "--task", "longitudinal-data",
           "--base-url", gateway.base_url, "--model", gateway.model,
           "--api-key-env", LOCAL_KEY_ENV, "--nofyd-bin", str(args.nofyd_bin),
           "--nofy-bin", str(args.nofy_bin), "--out-dir", str(out / "results"), "--timeout", "1800"]
    if compact:
        cmd.append("--compact-builder")
    if projected:
        cmd.append("--projected-release-view")
    before = gateway.assert_open()
    with (out / "console.log").open("x") as log:
        result = subprocess.run(cmd, stdout=log, stderr=subprocess.STDOUT)
    after = gateway.summary()
    write_once(out / "gateway-result.json", {"before":before,"after":after,"exit_code":result.returncode})
    print(canonical({"phase":phase_name,"exit_code":result.returncode,"gateway":after}), flush=True)
    return result.returncode


def run_snapshot_phase(args, gateway):
    from live_eval.snapshot_distillation import build_profile, digest, snapshot_text
    snapshot_path=args.state_dir/"experience-snapshot.json"
    snapshot=json.loads(snapshot_path.read_text())
    if snapshot["snapshot_digest"]!=digest({k:v for k,v in snapshot.items() if k!="snapshot_digest"}):
        raise RuntimeError("private retained snapshot changed")
    profile,seed,task,deployment=build_profile(snapshot,"rsi-live-target")
    out=phase_dir(args.state_dir,"rsi-snapshot",{"protocol":"nofy.full-agent-eval/v1",
        "stage":"same-snapshot-equal-quality-compaction","model":gateway.model,
        "snapshot_digest":snapshot["snapshot_digest"],"topic_count":snapshot["topic_count"],
        "snapshot_chars":len(snapshot_text(snapshot)),"profile":profile,
        "deployment_cases":deployment,
        "baseline":"frozen full snapshot, same model and tool rights",
        "candidate":"model distilled artifact from exact same snapshot; paired sealed replay after gate"})
    cmd=[sys.executable,"-B",str(ROOT/"scripts/run-rsi-live.py"),
         "--full-eval-contract","--compact-builder","--task","snapshot-distillation",
         "--snapshot-file",str(snapshot_path),"--base-url",gateway.base_url,"--model",gateway.model,
         "--api-key-env",LOCAL_KEY_ENV,"--nofyd-bin",str(args.nofyd_bin),
         "--nofy-bin",str(args.nofy_bin),"--out-dir",str(out/"results"),"--timeout","1800"]
    before=gateway.assert_open()
    with (out/"console.log").open("x") as log:
        result=subprocess.run(cmd,stdout=log,stderr=subprocess.STDOUT)
    after=gateway.summary()
    write_once(out/"gateway-result.json",{"before":before,"after":after,"exit_code":result.returncode})
    print(canonical({"phase":"rsi-snapshot","exit_code":result.returncode,"gateway":after}),flush=True)
    return result.returncode


def run_code_rsi_phase(args, gateway):
    out = phase_dir(args.state_dir, "rsi-code", {"protocol":"nofy.full-agent-eval/v1",
        "stage":"matched-code-optimization", "model":gateway.model,
        "contract":"four independent training defects, three guard defects, two clean deployments; no regression and positive quality or equal-quality cost gain",
        "native_budget":"none; shared operator gateway"})
    cmd = [sys.executable, "-B", str(ROOT / "scripts/run-rsi-live.py"),
           "--full-eval-contract", "--compact-builder", "--task", "code",
           "--base-url", gateway.base_url, "--model", gateway.model,
           "--api-key-env", LOCAL_KEY_ENV, "--nofyd-bin", str(args.nofyd_bin),
           "--nofy-bin", str(args.nofy_bin), "--out-dir", str(out / "results"), "--timeout", "1800"]
    before = gateway.assert_open()
    with (out / "console.log").open("x") as log:
        result = subprocess.run(cmd, stdout=log, stderr=subprocess.STDOUT)
    after = gateway.summary()
    write_once(out / "gateway-result.json", {"before":before,"after":after,"exit_code":result.returncode})
    print(canonical({"phase":"rsi-code","exit_code":result.returncode,"gateway":after}), flush=True)
    return result.returncode


def run_structure_phase(args, gateway):
    out = phase_dir(args.state_dir, "rsi-structure", {"protocol":"nofy.full-agent-eval/v1",
        "stage":"matched-structural-optimization", "model":gateway.model,
        "contract":"frozen three-agent workflow vs independently authored two-agent workflow; paired train and one-shot guard; clean independent deploy",
        "native_budget":"none; shared operator gateway"})
    cmd = [sys.executable, "-B", str(ROOT / "scripts/run-structure-live.py"),
           "--full-eval-contract", "--optimize", "--base-url", gateway.base_url, "--model", gateway.model,
           "--api-key-env", LOCAL_KEY_ENV, "--nofyd-bin", str(args.nofyd_bin),
           "--nofy-bin", str(args.nofy_bin), "--out-dir", str(out / "results"), "--timeout", "1800"]
    before = gateway.assert_open()
    with (out / "console.log").open("x") as log:
        result = subprocess.run(cmd, stdout=log, stderr=subprocess.STDOUT)
    after = gateway.summary()
    write_once(out / "gateway-result.json", {"before":before,"after":after,"exit_code":result.returncode})
    print(canonical({"phase":"rsi-structure","exit_code":result.returncode,"gateway":after}), flush=True)
    return result.returncode


def run_regression(args, gateway):
    targeted = args.phase.startswith("context-regression")
    selection = "S3" if targeted else "all"
    manifest = {"protocol":"nofy.full-agent-eval/v1", "stage":selection, "model":gateway.model,
                "preset_version":main_agent_preset_version(),
                "suite_manifest_sha256": hashlib.sha256((ROOT / "benchmarks/live/manifest.json").read_bytes()).hexdigest()}
    out = phase_dir(args.state_dir, args.phase, manifest)
    cmd = [sys.executable, "-B", str(ROOT / "scripts/run-live-eval.py"),
           "--base-url", gateway.base_url, "--model", gateway.model,
           "--api-key-env", LOCAL_KEY_ENV, "--nofyd-bin", str(args.nofyd_bin),
           "--nofy-bin", str(args.nofy_bin), "--out-dir", str(out / "results"),
           "--suites", selection, "--concurrency", "1", "--keep-state"]
    before = gateway.assert_open()
    with (out / "console.log").open("x") as log:
        result = subprocess.run(cmd, stdout=log, stderr=subprocess.STDOUT)
    after = gateway.summary()
    write_once(out / "gateway-result.json", {"before":before,"after":after,"exit_code":result.returncode})
    print(canonical({"phase":"regression","exit_code":result.returncode,"gateway":after}), flush=True)
    return result.returncode


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--state-dir", required=True, type=Path)
    parser.add_argument("--nofyd-bin", required=True, type=Path)
    parser.add_argument("--nofy-bin", required=True, type=Path)
    parser.add_argument("--phase", choices=["pilot", "longitudinal", "diagnose-memory", "longitudinal-v2", "rsi-longitudinal", "rsi-compact", "rsi-projected", "rsi-structure", "rsi-snapshot", "snapshot-cold", "rsi-code", "regression", "context-regression", "context-regression-v2", "l7-organized-neutral", "l7-organized-wrong", "l7-fragmented-neutral", "l7-fragmented-wrong", "l7-fragmented-wrong-v2", "l7-fragmented-wrong-v3", "l7-fragmented-wrong-v4", "l7-fragmented-wrong-v5", "l8-task-experience", "l9-cross-task-experience", "l10-evidence-context", "l11-capability-evolution", "l11-capability-evolution-v2", "l11-capability-evolution-v3", "autonomy", "autonomy-clarified", "autonomy-hard", "resource-advisory", "real-corpus", "real-longitudinal", "real-long-horizon", "real-continuity", "real-steer", "project-convergence", "workspace-friction"], required=True)
    parser.add_argument("--request-limit",type=int,default=REQUEST_LIMIT,help="Explicit operator campaign ceiling")
    parser.add_argument("--recovery-author-state",type=Path,help="Private prior author Host state for the exact v3 continuation")
    parser.add_argument("--observe-context",action="store_true",help="Record only actual provider request context marker digest/length")
    parser.add_argument("--reference-root",type=Path)
    parser.add_argument("--ci-logs",type=Path)
    parser.add_argument("--prior-c5-state",type=Path,action="append",default=[],
                        help="Read-only prior C5 campaign state; exclude every previously admitted case pair")
    parser.add_argument("--native-preflight",type=Path)
    parser.add_argument("--memory-preflight",type=Path)
    parser.add_argument("--codec-profile",type=Path)
    parser.add_argument("--segmented-profile",type=Path)
    parser.add_argument("--c6-cohort", choices=["data","software","operations"], default="data")
    parser.add_argument("--c6-steer-variant", choices=["flight","vehicle"], default="flight")
    parser.add_argument("--allow-loopback-http",action="store_true", help="Use a local literal loopback HTTP inference route")
    parser.add_argument("--public-dir", type=Path)
    parser.add_argument("--prior-c6-state",type=Path,action="append",default=[])
    parser.add_argument("--case-timeout-ms", type=int, default=1800000)
    parser.add_argument("--observer-seconds", type=int, default=2100)
    parser.add_argument("--eval-max-output-tokens", type=int, default=32768)
    parser.add_argument("--eval-reasoning-effort", default=None)
    args = parser.parse_args(argv)
    if args.phase=="l11-capability-evolution-v3" and args.recovery_author_state is None:
        parser.error("L11 v3 requires exact retained author state")
    if args.phase=="l10-evidence-context" and not args.observe_context:
        parser.error("L10 requires per-admission actual provider context receipts")
    if args.phase=="real-longitudinal" and not all((args.reference_root,args.ci_logs,args.native_preflight,args.memory_preflight)):
        parser.error("real-longitudinal requires explicit frozen references, CI evidence and both preflight reports")
    if args.phase=="real-long-horizon" and (not all((args.reference_root if args.c6_cohort=="software" else args.public_dir,args.native_preflight,args.memory_preflight))
            or args.eval_max_output_tokens <= 0 or args.case_timeout_ms <= 0 or args.observer_seconds*1000 <= args.case_timeout_ms):
        parser.error("real-long-horizon requires frozen public sources and native controls; observer must outlast case deadline")
    os.umask(0o077)
    args.state_dir = args.state_dir.resolve()
    args.state_dir.mkdir(mode=0o700, parents=True, exist_ok=True)
    if args.state_dir.stat().st_mode & 0o077:
        raise RuntimeError("campaign state directory is not private")
    with GatewaySession(args.state_dir,request_limit=args.request_limit,observe_context=args.observe_context,allow_loopback_http=args.allow_loopback_http) as gateway:
        gateway.assert_open()
        if args.phase == "pilot":
            return run_pilot(args, gateway)
        if args.phase == "real-longitudinal":
            from live_eval.real_longitudinal_runner import run_real_longitudinal
            return run_real_longitudinal(args,gateway,root=ROOT,key_env=LOCAL_KEY_ENV,phase_dir=phase_dir,write_once=write_once,task_result=task_result)
        if args.phase == "real-long-horizon":
            from live_eval.real_long_horizon_runner import run_real_long_horizon
            return run_real_long_horizon(args,gateway,root=ROOT,key_env=LOCAL_KEY_ENV,phase_dir=phase_dir,write_once=write_once,task_result=task_result)
        if args.phase == "real-continuity":
            from live_eval.real_long_horizon_continuity import run_real_continuity
            if not args.public_dir or args.observer_seconds<=0 or args.eval_max_output_tokens<=0:
                raise ValueError("real-continuity requires frozen public sources and explicit positive observation policy")
            return run_real_continuity(args,gateway,root=ROOT,key_env=LOCAL_KEY_ENV,phase_dir=phase_dir,write_once=write_once,task_result=task_result)
        if args.phase == "real-steer":
            from live_eval.real_long_horizon_continuity import run_real_steer
            if not args.public_dir or args.observer_seconds<=0 or args.eval_max_output_tokens<=0:
                raise ValueError("real-steer requires frozen public sources and positive observation policy")
            return run_real_steer(args,gateway,root=ROOT,key_env=LOCAL_KEY_ENV,phase_dir=phase_dir,write_once=write_once,finish_task_result=finish_task_result)
        if args.phase == "workspace-friction":
            from live_eval.workspace_friction_runner import run_workspace_friction
            if not args.public_dir or args.observer_seconds<=0 or args.eval_max_output_tokens<=0:
                raise ValueError("workspace-friction requires frozen public sources")
            return run_workspace_friction(args,gateway,root=ROOT,key_env=LOCAL_KEY_ENV,phase_dir=phase_dir,write_once=write_once,task_result=task_result)
        if args.phase == "project-convergence":
            from live_eval.project_convergence_runner import run_project_convergence
            if not args.public_dir or args.observer_seconds<=0 or args.eval_max_output_tokens<=0:
                raise ValueError("project-convergence requires frozen public sources")
            return run_project_convergence(args,gateway,root=ROOT,key_env=LOCAL_KEY_ENV,phase_dir=phase_dir,write_once=write_once,task_result=task_result)
        if args.phase == "real-corpus":
            if not all((args.reference_root,args.codec_profile,args.segmented_profile)):
                raise ValueError("real-corpus requires explicit frozen source and measurement paths")
            return run_autonomy(args,gateway,root=ROOT,key_env=LOCAL_KEY_ENV,
                                phase_dir=phase_dir,write_once=write_once,task_result=task_result)
        pilot = json.loads((args.state_dir / "pilot" / "summary.json").read_text())
        if not pilot.get("passed"):
            raise RuntimeError("real pilot did not pass")
        if args.phase in ("rsi-longitudinal", "rsi-compact", "rsi-projected"):
            return run_rsi_phase(args, gateway)
        if args.phase == "rsi-structure":
            return run_structure_phase(args, gateway)
        if args.phase == "rsi-code":
            return run_code_rsi_phase(args, gateway)
        if args.phase == "rsi-snapshot":
            return run_snapshot_phase(args, gateway)
        if args.phase == "snapshot-cold":
            return run_snapshot_cold(args,gateway,root=ROOT,key_env=LOCAL_KEY_ENV,
                                     phase_dir=phase_dir,write_once=write_once)
        if args.phase in ("regression", "context-regression", "context-regression-v2"):
            return run_regression(args, gateway)
        if args.phase=="l8-task-experience":
            from live_eval.task_experience import run_task_experience
            return run_task_experience(args,gateway,root=ROOT,key_env=LOCAL_KEY_ENV,phase_dir=phase_dir,write_once=write_once)
        if args.phase=="l9-cross-task-experience":
            from live_eval.cross_task_experience import run_cross_task
            return run_cross_task(args,gateway,root=ROOT,key_env=LOCAL_KEY_ENV,phase_dir=phase_dir,write_once=write_once)
        if args.phase=="l10-evidence-context":
            from live_eval.evidence_context import run_evidence_context
            return run_evidence_context(args,gateway,root=ROOT,key_env=LOCAL_KEY_ENV,phase_dir=phase_dir,write_once=write_once)
        if args.phase=="l11-capability-evolution-v3":
            from live_eval.capability_evolution_runner import run_capability_evolution_v3
            return run_capability_evolution_v3(args,gateway,root=ROOT,key_env=LOCAL_KEY_ENV,phase_dir=phase_dir,write_once=write_once)
        if args.phase in ("l11-capability-evolution","l11-capability-evolution-v2"):
            from live_eval.capability_evolution_runner import run_capability_evolution
            return run_capability_evolution(args,gateway,root=ROOT,key_env=LOCAL_KEY_ENV,phase_dir=phase_dir,write_once=write_once)
        if args.phase.startswith("l7-"):
            return run_context_quality(args, gateway, root=ROOT, key_env=LOCAL_KEY_ENV, phase_dir=phase_dir, write_once=write_once)
        if args.phase in ("autonomy","autonomy-clarified","autonomy-hard","resource-advisory"):
            return run_autonomy(args, gateway, root=ROOT, key_env=LOCAL_KEY_ENV,
                                phase_dir=phase_dir, write_once=write_once)
        return run_longitudinal(args, gateway, root=ROOT, key_env=LOCAL_KEY_ENV, phase_dir=phase_dir, task_result=task_result, write_once=write_once)


if __name__ == "__main__":
    raise SystemExit(main())
