"""Trusted operator execution of one exact prepared numeric topology plan.

This adapter is restricted to isolated, credential-free loopback simulations.
It is not a paid-provider execution grant or a new Runtime execution loop.
"""
from __future__ import annotations

import hashlib
import json
import os
from pathlib import Path
import stat
import subprocess
import uuid
from urllib.parse import urlsplit

from . import controlled_topology as control, topology_plan
from .security import SecretScrubber

MARKER = "execution-intent.json"
# This is the fixed leaf coding registry, not an extensible provider policy.
# A different module family requires a separately reviewed experiment.
LEAF_FACTORIES = {"policy.approval", "prompt.static", "policy.on_tools", "binding.cwd",
                  "tool.process", "resource.process_sandbox", "resource.artifact",
                  "resource.directory", "context.rules", "resource.process_local",
                  "policy.tool_scope", "resource.budget", "governance.budget",
                  "resource.model_connection", "model.programmed", "resource.model_protocol",
                  "prompt.document"}
RESULT_LIMIT = 16 * 1024 * 1024


def sync_directory(path):
    descriptor = os.open(path, os.O_RDONLY | getattr(os, "O_DIRECTORY", 0))
    try:
        os.fsync(descriptor)
    finally:
        os.close(descriptor)


def write_bytes(path, payload):
    fd = os.open(path, os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o600)
    with os.fdopen(fd, "wb") as stream:
        stream.write(payload)
        stream.flush()
        os.fsync(stream.fileno())
    sync_directory(path.parent)


def write_json(path, value):
    write_bytes(path, (json.dumps(value, ensure_ascii=False, indent=2) + "\n").encode())


def require_private_directory(path):
    st = path.stat()
    if (not stat.S_ISDIR(st.st_mode) or st.st_uid != os.getuid()
            or stat.S_IMODE(st.st_mode) & 0o077):
        raise ValueError("prepared execution requires an owner-private directory")


def synthetic_environment():
    # Explicitly do not inherit credentials, proxy variables, case Host
    # configuration, or externally supplied registry/loader overrides.
    allowed = {"PATH", "HOME", "USER", "LOGNAME", "LANG", "LC_ALL", "LC_CTYPE", "TMPDIR",
               "TZ", "SYSTEMROOT", "WINDIR", "USERPROFILE"}
    env = {key: value for key, value in os.environ.items() if key in allowed}
    env["NO_PROXY"] = "127.0.0.1,::1"
    env["no_proxy"] = env["NO_PROXY"]
    return env


def local_provider(snapshot, plan):
    _, profile = topology_plan.artifact(snapshot, plan["profile"]["file"])
    if (profile.get("credential_authority") != "local" or profile.get("credential_env")
            or profile.get("seed_projects") or profile.get("evolution_profiles")):
        raise ValueError("synthetic execution does not grant credentials, projects or evolution")
    urls = set()
    for arm in control.ARMS:
        _, deployment = topology_plan.artifact(snapshot, plan["arms"][arm]["file"])
        if deployment.get("runtime_sources") != []:
            raise ValueError("synthetic execution forbids remote runtime acquisition")
        doc = deployment["system"]["document"]
        modules = doc["modules"]
        if any(module["factory"] not in LEAF_FACTORIES for module in modules):
            raise ValueError("synthetic execution requires the frozen leaf coding registry")
        if any(program.get("document", {}).get("modules") for program in doc["programs"].values()):
            raise ValueError("unexpected inline fixture module")
        connections = [m["config"] for m in modules if m["factory"] == "resource.model_connection"]
        if len(connections) != 1 or connections[0].get("header_credentials") != {}:
            raise ValueError("synthetic execution requires one credential-free model connection")
        url = connections[0]["base_url"]
        parsed = urlsplit(url)
        if (parsed.scheme != "http" or parsed.hostname not in ("127.0.0.1", "::1")
                or parsed.port is None or parsed.username is not None or parsed.password is not None
                or parsed.query or parsed.fragment or parsed.path.rstrip("/") != "/v1"):
            raise ValueError("synthetic execution requires a literal loopback HTTP model endpoint")
        urls.add(url)
    if len(urls) != 1:
        raise ValueError("synthetic arms must share one local provider")
    return next(iter(urls))


def invoke_retaining_case(command, env, out, prefix, timeout):
    # A watchdog is not proof of cancellation or closure. Unlike
    # subprocess.run(timeout=...), never SIGKILL the CLI on expiration.
    stdout_path = out / (prefix + "-native.stdout")
    stderr_path = out / (prefix + "-native.stderr")
    with os.fdopen(os.open(stdout_path, os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o600), "wb") as stdout, \
         os.fdopen(os.open(stderr_path, os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o600), "wb") as stderr:
        child = subprocess.Popen(command, env=env, stdin=subprocess.DEVNULL,
                                 stdout=stdout, stderr=stderr, start_new_session=True)
        write_json(out / (prefix + "-process.json"), {"pid": child.pid, "trial": prefix})
        try:
            rc = child.wait(timeout=timeout)
        except subprocess.TimeoutExpired:
            raise RuntimeError("case watchdog elapsed; native process disposition unknown; no retry") from None
    with stdout_path.open("rb") as stream:
        raw = stream.read(RESULT_LIMIT + 1)
    if len(raw) > RESULT_LIMIT:
        raise RuntimeError("native score output exceeds bound; inspect retained evidence")
    return subprocess.CompletedProcess(command, rc, raw.decode("utf-8"), "")


def native_preflight(binary, snapshot, plan, env):
    profile = snapshot / plan["profile"]["file"]
    ids = plan["train"] + plan["holdout"]
    cases = [snapshot / plan["cases"][cid]["file"] for cid in ids]
    for arm in control.ARMS:
        command = [binary, "case-host-preflight", "--profile-file", str(profile),
                   "--deployment", str(snapshot / plan["arms"][arm]["file"]),
                   "--program", "main"]
        for case_path in cases:
            command.extend(("--case-file", str(case_path)))
        run = subprocess.run(command, env=env, cwd=snapshot, capture_output=True, text=True, timeout=30)
        if run.returncode != 0:
            raise RuntimeError("native locked-release preflight failed")
        expected = {"profile": plan["profile"]["identity"], "release": plan["arms"][arm]["release"],
                    "program": "main", "case_ids": ids,
                    "native_case_budget_ceiling": plan["native_case_ceiling"]}
        if json.loads(run.stdout) != expected:
            raise ValueError("native preregistration identity mismatch")
    if (snapshot / "case-hosts").exists():
        raise RuntimeError("preflight unexpectedly created a case authority")


def execute(args, trial_fn):
    if os.name != "posix" or not args.synthetic_local:
        raise ValueError("currently only explicit POSIX synthetic-local execution is supported")
    source = Path(args.plan_dir)
    if source.is_symlink():
        raise ValueError("prepared plan directory cannot be a symlink")
    source = source.resolve(strict=True)
    require_private_directory(source)
    if os.path.lexists(source / MARKER):
        raise ValueError("prepared directory already has an execution intent; no retry")
    plan = topology_plan.verify(source, args.plan_digest)
    local_provider(source, plan)
    # No generated/reinterpreted release, case, or profile. Take one bounded
    # exact snapshot, then reverify the approved digest and every copied byte.
    out = Path(args.out_dir).resolve()
    if source == out or source in out.parents or out in source.parents:
        raise ValueError("prepared and execution directories must be separate")
    out.mkdir(mode=0o700, exist_ok=False)
    require_private_directory(out)
    sync_directory(out.parent)
    snapshot = out / "frozen"
    snapshot.mkdir(mode=0o700)
    sync_directory(out)
    filenames = ["topology-plan.json", plan["profile"]["file"],
                 *(arm["file"] for arm in plan["arms"].values()),
                 *(case["file"] for case in plan["cases"].values())]
    for filename in filenames:
        write_bytes(snapshot / filename, topology_plan.read_artifact(source, filename))
    plan = topology_plan.verify(snapshot, args.plan_digest)
    scrubber = SecretScrubber([local_provider(snapshot, plan)])
    env = synthetic_environment()
    args.nofyd_bin = str(Path(args.nofyd_bin).resolve(strict=True))
    native_preflight(args.nofyd_bin, snapshot, plan, env)
    # Exclusive point of no return. No resume, no replay, no automatic
    # recovery across an unknown boundary. This marker is local to the
    # prepared directory; it is not a distributed cross-copy lease.
    execution_id = uuid.uuid4().hex
    campaign = {"schema": "nofy.topology-execution-intent/v1", "execution_id": execution_id,
                "plan_digest": args.plan_digest, "execution_directory": str(out),
                "mode": "synthetic_local", "budget": plan["budget"], "activation": False}
    write_json(source / MARKER, campaign)
    write_json(out / MARKER, campaign)
    # The snapshot is inspection material, not another executable plan.
    write_json(snapshot / MARKER, campaign)
    report = {"status": "incomplete", "mode": "prepared_numeric_v2_synthetic_local",
              "execution_id": execution_id, "prepared_plan_digest": args.plan_digest,
              "native_preflight": True, "activation": None, "budget_ceiling": plan["budget"],
              "releases": {arm: value["release"] for arm, value in plan["arms"].items()},
              "profile": plan["profile"]["identity"], "arm_order": plan["arm_order"],
              "rows": {arm: {} for arm in control.ARMS}, "holds": {}, "slots": []}
    authorities = set()
    profile = snapshot / plan["profile"]["file"]
    selected = None

    def dispatch(cid, arm, stage):
        index = len(report["slots"]) + 1
        if index > plan["budget"]["max_case_authorities"]:
            raise ValueError("case authority ceiling exhausted")
        if stage == "training":
            order = [(case_id, owner) for case_id in plan["train"] for owner in plan["arm_order"][case_id]]
            if index > len(order) or order[index - 1] != (cid, arm):
                raise ValueError("unexpected training slot")
        elif (stage != "holdout" or selected is None or arm != selected
              or index <= plan["budget"]["training_executions"]
              or plan["holdout"][index - plan["budget"]["training_executions"] - 1] != cid):
            raise ValueError("unexpected holdout slot")
        case_entry, case = topology_plan.artifact(snapshot, plan["cases"][cid]["file"])
        if case_entry["sha256"] != plan["cases"][cid]["sha256"]:
            raise ValueError("fixture changed before dispatch")
        deployment = snapshot / plan["arms"][arm]["file"]
        # Reverify all snapshot bytes before each dispatch (including profile).
        topology_plan.verify(snapshot, args.plan_digest)
        trial_id = f"numeric-v2-{execution_id}-{index:02d}"
        intent = {"index": index, "stage": stage, "case_id": cid, "arm": arm, "trial": trial_id,
                  "release": report["releases"][arm], "profile": report["profile"],
                  "fixture_sha256": case_entry["sha256"], "plan_digest": args.plan_digest,
                  "native_case_budget_ceiling": plan["native_case_ceiling"]}
        write_json(out / f"slot-{index:02d}-intent.json", intent)
        slot = {"intent": intent, "disposition": "unknown"}
        report["slots"].append(slot)
        row = trial_fn(args, out, case, arm, report["releases"][arm], profile, env, scrubber,
                       prepared={"case_path": snapshot / case_entry["file"], "deployment_path": deployment,
                                 "trial_id": trial_id, "ceiling": plan["native_case_ceiling"],
                                 "profile_id": report["profile"], "invoke": invoke_retaining_case,
                                 "write_result": write_json})
        evidence = row["case_evidence"]
        if evidence["authority"] in authorities:
            raise ValueError("reused case authority")
        authorities.add(evidence["authority"])
        if row["trial_disposition"] == "scored" and (
                row.get("strict_boundary_at_score", "missing") is not None
                or not row.get("original_score_digest")
                or row.get("usage_evidence_complete") is not True):
            raise ValueError("scored case lacks verified native closure")
        result_path = out / (cid + "-" + arm + "-result.json")
        receipt = {"index": index, "authority": evidence["authority"], "run_id": row["run_id"],
                   "status": row["trial_disposition"], "quality_passed": row["passed"],
                   "original_score_digest": row.get("original_score_digest"),
                   "result_sha256": hashlib.sha256(result_path.read_bytes()).hexdigest()}
        write_json(out / f"slot-{index:02d}-receipt.json", receipt)
        slot["disposition"] = row["trial_disposition"]
        slot["receipt"] = receipt
        if stage == "training":
            report["rows"][arm][cid] = row
        else:
            report["holds"][cid] = row
        if row["trial_disposition"] != "scored":
            report["status"] = "incomplete_retained_case"
            report["retained_case"] = {"case": cid, "arm": arm, "disposition": row["trial_disposition"]}
            return False
        return True

    try:
        for cid in plan["train"]:
            for arm in plan["arm_order"][cid]:
                if not dispatch(cid, arm, "training"):
                    return 1
        train = [topology_plan.artifact(snapshot, plan["cases"][cid]["file"])[1]
                 for cid in plan["train"]]
        report["summary"] = control.summarize(report["rows"], train)
        selected = control.selection(report["summary"], report["rows"])
        report["qualified_for_holdout"] = selected
        write_json(out / "training-selection.json", {"plan_digest": args.plan_digest,
                   "selected_arm": selected, "training_slots": len(report["slots"])})
        if selected is None:
            report["status"] = "no_qualified_candidate"
            return 0
        for cid in plan["holdout"]:
            if not dispatch(cid, selected, "holdout"):
                return 1
        report["status"] = ("candidate_holdout_qualified_not_activated"
                            if all(row["passed"] and row.get("usage_evidence_complete") is True
                                   and control.fan_in_span(row, selected) is not None
                                   for row in report["holds"].values())
                            else "candidate_holdout_rejected")
        return 0
    except (RuntimeError, ValueError, KeyError, IndexError, OSError, subprocess.SubprocessError) as error:
        report["status"] = ("incomplete_unknown_slot" if report["slots"]
                            and report["slots"][-1]["disposition"] == "unknown" else "incomplete")
        report["error"] = scrubber.scrub_text(error)
        return 1
    finally:
        write_json(out / "topology-report.json", scrubber.scrub_obj(report))
        print("Prepared topology status:", report["status"])
