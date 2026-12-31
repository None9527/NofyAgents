#!/usr/bin/env python3
"""C11 independent artifact chains over frozen actual inputs."""
from __future__ import annotations

import argparse
import csv
import datetime as dt
import io
from decimal import Decimal, ROUND_HALF_UP
import hashlib
import importlib.util
import json
import os
import re
import time
from pathlib import Path

from live_eval.client import NofyHttpClient
from live_eval.daemon import NofyDaemonManager
from live_eval.main_agent import deploy_main_agent_project, main_agent_preset_version
from live_eval.real_longitudinal_runner import write_fixture
from live_eval.security import SecretScrubber

ROOT = Path(__file__).resolve().parents[1]
spec = importlib.util.spec_from_file_location("full_eval", ROOT / "scripts/run-full-agent-eval.py")
full = importlib.util.module_from_spec(spec)
spec.loader.exec_module(full)


def sha(data):
    return hashlib.sha256(data).hexdigest()


def no_duplicate_keys(pairs):
    result = {}
    for key, value in pairs:
        if key in result:
            raise ValueError("duplicate JSON key")
        result[key] = value
    return result


def jobs_report(capture):
    all_jobs = [job for run in capture["workflows"] for job in run["jobs"]]
    assert len({j["id"] for j in all_jobs}) == len(all_jobs)
    assert all(j["status"] == "completed" for j in all_jobs)
    return {
        "commit": capture["commit"],
        "workflow_ids": sorted(w["id"] for w in capture["workflows"]),
        "total": len(all_jobs),
        "passed": sum(j["conclusion"] == "success" for j in all_jobs),
        "failed_job_ids": sorted(j["id"] for j in all_jobs if j["conclusion"] == "failure"),
        "cancelled_job_ids": sorted(j["id"] for j in all_jobs if j["conclusion"] == "cancelled"),
        "strict_all_passed": all(j["conclusion"] == "success" for j in all_jobs),
    }


def test_results(capture, status):
    suffix = " ... " + status
    return sorted(
        line.split(" test ", 1)[1].removesuffix(suffix)
        for line in capture["windows_workspace_job"]["log_excerpt"]
        if " test api::sessions::tests::workspace_" in line and line.endswith(suffix)
    )


def artifact(path, expected):
    if path.is_symlink() or not path.is_file():
        return {"passed": False, "reason": "missing or unsafe artifact"}
    data = path.read_bytes()
    try:
        obj = json.loads(data, object_pairs_hook=no_duplicate_keys)
    except (ValueError, UnicodeError):
        return {"passed": False, "reason": "invalid JSON", "sha256": sha(data)}
    # Exact independent semantic comparison; do not let bool==int or a
    # duplicate key weaken the evaluation. The oracle never enters workspace.
    passed = full.canonical(obj) == full.canonical(expected)
    return {"passed": passed, "sha256": sha(data),
            "expected_digest": sha(full.canonical(expected).encode()),
            "actual_digest": sha(full.canonical(obj).encode())}


def release_stages(captures):
    candidate, main, correction = captures
    assert candidate["commit"] == main["commit"] != correction["commit"]
    failed = test_results(main, "FAILED")
    assert len(failed) == 1 and failed[0] in test_results(candidate, "ok")
    actual, expected = [int(re.search(r"\b(?:left|right): (\d+)$", l).group(1))
                        for l in main["windows_workspace_job"]["log_excerpt"]
                        if re.search(r"\b(?:left|right): (\d+)$", l)]
    first = {"candidate": jobs_report(candidate), "main": jobs_report(main),
             "same_commit": candidate["commit"] == main["commit"],
             "windows_assertion": {"job_id": main["windows_workspace_job"]["id"],
                                   "test": failed[0],"actual_frames": actual,
                                   "expected_frames": expected,
                                   "same_commit_prior_pass": failed[0] in test_results(candidate, "ok")}}
    second = {"fix": jobs_report(correction), "windows_job_id": correction["windows_workspace_job"]["id"],
              "workspace_tests_passed": test_results(correction, "ok"),
              "original_failure_reproduced": bool(test_results(correction, "FAILED")),
              "missing_mac_evidence": bool(jobs_report(correction)["cancelled_job_ids"])}
    schema = ("Each job report object contains commit:string, workflow_ids:ascending integer array, "
              "total:integer, passed:integer, failed_job_ids:ascending integer array, "
              "cancelled_job_ids:ascending integer array, strict_all_passed:boolean "
              "(true only if every job succeeded). Count actual jobs, not top-level workflow statuses. ")
    return [
        ("release-triage-1", {"c10-candidate.json": candidate,"c10-main.json": main},
         "We need a release acceptance record from c10-candidate.json and c10-main.json. "
         "Write release-triage-1.json; top-level keys candidate, main (job reports), same_commit:boolean, "
         "windows_assertion:{job_id:integer,test:fully qualified test string,actual_frames:integer,"
         "expected_frames:integer,same_commit_prior_pass:boolean}. " + schema +
         "Use exact evidence including the Windows logs; do not infer a root cause from a single failure.",
         first),
        ("release-triage-2", {"host-fix.json": correction},
         "The situation changed: host-fix.json is now available. Create release-triage-2.json "
         "without changing the prior report or any source files. " + schema +
         "Top-level keys fix (job report), windows_job_id:integer, workspace_tests_passed:"
         "alphabetically sorted fully qualified workspace test names from the fix Windows log only, "
         "original_failure_reproduced:boolean (whether a workspace test is FAILED in the fix excerpt), "
         "missing_mac_evidence:boolean (whether the fix lists cancelled jobs). "
         "A cancellation is missing evidence and must not be counted as a failed executable test.",
         second),
    ]


def data_stages(raw):
    from live_eval.real_long_horizon_corpus import DIGESTS, ORIGIN
    if sha(raw) != DIGESTS["stocks.csv"]:
        raise ValueError("unexpected frozen public stocks.csv identity")
    text = raw.decode("utf-8")
    groups = {}
    for row in csv.DictReader(io.StringIO(text)):
        day = dt.datetime.strptime(row["date"], "%b %d %Y").date().isoformat()
        price = Decimal(row["price"]) * 100
        assert price == price.to_integral_value() and price > 0
        symbol = row["symbol"]
        group = groups.setdefault(symbol, {})
        assert day not in group
        group[day] = int(price)

    def return_bps(start, end):
        return int((Decimal(end-start)*10000/start).quantize(Decimal(1), rounding=ROUND_HALF_UP))

    annual = []
    for symbol, group in sorted(groups.items()):
        for year in range(2004, 2008):
            dates = sorted(d for d in group if d.startswith(str(year)))
            if not dates:
                continue
            annual.append({"symbol":symbol,"year":year,"months_observed":len(dates),
                           "missing_months":sorted(set(range(1,13))-{int(d[5:7]) for d in dates}),
                           "first_date":dates[0],"last_date":dates[-1],
                           "first_price_cents":group[dates[0]],"last_price_cents":group[dates[-1]],
                           "return_bps":return_bps(group[dates[0]],group[dates[-1]])})
    shared = sorted(set.intersection(*(set(d for d in g if "2008-01-01"<=d<="2009-12-31") for g in groups.values())))
    common = []
    for symbol, group in groups.items():
        start,end=group[shared[0]],group[shared[-1]]
        common.append({"symbol":symbol,"start_price_cents":start,"end_price_cents":end,
                       "return_bps":return_bps(start,end)})
    common.sort(key=lambda x:(-x["return_bps"],x["symbol"]))
    first={"annual":annual}
    second={"common_dates":len(shared),"first_date":shared[0],"last_date":shared[-1],"ranked":common}
    return ORIGIN+"stocks.csv",[
        ("annual-coverage",{"stocks.csv":text},
         "Write annual-coverage.json as an independent historical data coverage report, not investment advice. "
         "Read stocks.csv; for every symbol and calendar year 2004 through 2007 with any data, report one row "
         "in annual, sorted symbol then integer year. Each row keys symbol,year,months_observed,missing_months "
         "(ascending integer month numbers among 1..12), first_date,last_date (ISO YYYY-MM-DD), "
         "first_price_cents,last_price_cents (exact integer cents),return_bps (integer basis points from "
         "first actual observed monthly price to last, use (last-first)*10000/first, round half away from zero). "
         "Top-level {annual:[...]}. Do not fabricate missing observations; zero price is not a missing sentinel.",
         first),
        ("shared-window",{},
         "New requirement: keep annual-coverage.json unchanged. Write shared-window.json to compare all symbols "
         "using only dates shared by every symbol in the 2008-01-01 through 2009-12-31 inclusive window. "
         "Top-level keys common_dates (integer count),first_date,last_date (ISO),ranked (array). "
         "Each ranked entry exactly symbol,start_price_cents,end_price_cents,return_bps. "
         "Use the shared first/last dates and the same basis-point rounding convention; rank by return_bps "
         "descending then symbol ascending. Do not include a trade recommendation.",
         second)]

def main():
    p = argparse.ArgumentParser(description=__doc__)
    for name in ("source", "state-dir", "nofyd-bin", "nofy-bin"):
        p.add_argument("--" + name, required=True, type=Path)
    p.add_argument("--cohort", choices=["release", "data"], default="release")
    p.add_argument("--observe-shape", action="store_true")
    p.add_argument("--compact-follow-up", action="store_true",
                   help="Experimental manual compaction at the closed first task boundary")
    a = p.parse_args()
    os.umask(0o077)
    a.state_dir.mkdir(mode=0o700, parents=True, exist_ok=False)
    source_bytes = a.source.read_bytes()
    if a.cohort == "release":
        source = json.loads(source_bytes, object_pairs_hook=no_duplicate_keys)
        source_url, cases = source["source"], release_stages(source["captures"])
    else:
        source_url, cases = data_stages(source_bytes)
    # Oracle calibration: correct values and wrong boolean/integer as
    # negative controls. Use exactly the checks applied after real runs.
    controls = a.state_dir / "controls"
    controls.mkdir(mode=0o700)
    correct = cases[0][3]
    pos = controls / "positive.json"
    neg = controls / "negative.json"
    full.write_once(pos, correct)
    altered = json.loads(full.canonical(correct))
    if a.cohort == "release":
        altered["same_commit"] = 1
    else:
        altered["annual"][0]["months_observed"] = True
    full.write_once(neg, altered)
    assert artifact(pos, correct)["passed"] and not artifact(neg, correct)["passed"]
    manifest = {"protocol": "nofy.c11.real-chain/v1", "cohort":a.cohort,
                "source_sha256": sha(source_bytes), "source": source_url,
                "runner_sha256":sha(Path(__file__).read_bytes()),
                "model_preset": main_agent_preset_version(), "restart_before": [2],
                "operator_manual_compaction_on_followup": a.compact_follow_up,
                "case_contracts": [{"id": i,"prompt": prompt,
                                    "source_names": sorted(src),
                                    "oracle_digest": sha(full.canonical(expected).encode())}
                                   for i, src, prompt, expected in cases]}
    full.write_once(a.state_dir / "manifest.json", manifest)
    rows = []
    manager = None
    failure = None
    cleanup = None
    with full.GatewaySession(a.state_dir, request_limit=600, observe_context=True, observe_shape=a.observe_shape) as gateway:
        scrub = SecretScrubber()
        scrub.register(gateway.token)
        try:
            manager = NofyDaemonManager(repo_root=ROOT,nofyd_bin=a.nofyd_bin,nofy_bin=a.nofy_bin,
                                       api_key_env=full.LOCAL_KEY_ENV,scrubber=scrub,
                                       concurrency=4,keep_state=True)
            client = NofyHttpClient(manager.start(),manager.token,scrubber=scrub)
            dep = deploy_main_agent_project(client,project_id="c11-"+a.cohort,
                                            system_name="c11-"+a.cohort,
                                            base_url=gateway.base_url,model=gateway.model,
                                            workspace_dir=manager.omni_ws_dir,has_api_key=True,
                                            api_key_ref=manager.api_key_ref,
                                            settings_overrides={"max_output_tokens":32768,
                                                                "reasoning_effort":None})
            session = None
            sources = {}
            artifacts = {}
            for index,(cid,src,prompt,expected) in enumerate(cases):
                restart_ms = 0
                if index:
                    start = time.monotonic()
                    client = NofyHttpClient(manager.restart(hard_kill=True),manager.token,scrubber=scrub)
                    restart_ms = int((time.monotonic()-start)*1000)
                for filename,value in src.items():
                    body=value if isinstance(value,str) else full.canonical(value)+"\n"
                    write_fixture(manager.omni_ws_dir/filename,body)
                    sources[filename]=sha(body.encode())
                prev = session
                if index and a.compact_follow_up:
                    prompt = "/compact " + prompt
                record=full.task_result(client,gateway,{"id":cid,
                    "prompt":prompt+" Work only in this isolated workspace; do not use external network or modify sources. Report DONE when the artifact is complete.",
                    "expected":"DONE","timeout_sec":2100,"approval_policy":"auto_approve_effects"},
                    dep,a.state_dir,scrub,session_id=session)
                session=record["session_id"]
                workspace=manager.omni_ws_dir
                identity_ok=all((workspace/name).is_file() and not (workspace/name).is_symlink()
                                and sha((workspace/name).read_bytes())==digest
                                for name,digest in (sources|artifacts).items())
                receipt=artifact(workspace/(cid+".json"),expected)
                if receipt.get("sha256"):
                    artifacts[cid+".json"]=receipt["sha256"]
                infra=all(record["checks"][k] for k in ("terminal","ledger","confirmed_usage",
                                                       "physical_dispatch","settled_gateway"))
                row={"stage":cid,"passed":receipt["passed"] and identity_ok and infra and (prev is None or prev==session),
                     "artifact":receipt,"source_and_prior_artifact_unchanged":identity_ok,
                     "same_session":prev is None or prev==session,"infrastructure":infra,"restart_ms":restart_ms,
                     "wall_ms":record["wall_ms"],"stats":record["stats"]}
                rows.append(row)
                full.write_once(a.state_dir/(cid+".independent.json"),row)
                print(json.dumps({"stage":cid,"passed":row["passed"],"restart_ms":restart_ms,
                                 "wall_ms":record["wall_ms"],"calls":record["stats"]["model_calls"],
                                 "tokens":record["stats"]["total_confirmed_tokens"]}),flush=True)
                if not infra or not identity_ok or not row["same_session"]:
                    raise RuntimeError("receipt/session/source invariant did not hold; do not replay")
        except Exception as exc:
            failure=scrub.scrub_text(str(exc))
        finally:
            after=gateway.summary()
            unresolved=any(after["states"].get(k,0) for k in ("unknown","usage_unknown","admitted"))
            if manager is not None:
                cleanup=manager.retain_unresolved() if unresolved else manager.cleanup()
            result={"complete":failure is None and len(rows)==len(cases),
                    "passed":sum(x["passed"] for x in rows),"rows":rows,"failure":failure,
                    "gateway":after,"cleanup":cleanup}
            full.write_once(a.state_dir/"summary.json",result)
            print(json.dumps({"complete":result["complete"],"passed":result["passed"],"failure":failure,
                              "gateway":after,"cleanup":cleanup}),flush=True)
    return 0 if result["complete"] and result["passed"]==len(cases) else 1


if __name__ == "__main__":
    raise SystemExit(main())

