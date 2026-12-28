"""Independent operations cohorts using actual, allowlisted job step receipts."""
from __future__ import annotations
import hashlib
import json
from pathlib import Path
from .real_long_horizon_corpus import artifact_verifier
from .real_longitudinal_runner import verifier_args

SOURCES = {
    "ci-52209774774-attempt-1.json": "86428aba3b708a7b165eb62eb0f45496bd7530226e342f068ba4e6bc62a06572",
    "ci-52209774774-attempt-2.json": "f848985862548eeeb6b9498656103ec57456cbc8da6e4ea8a45cb91516161fe1",
    "ci-52216779367-attempt-1.json": "0ec9196c1cb52b18f7f5bbf0ce095f2fadcfb4888069d82bcb91d16406748419",
    "ci-52216779367-attempt-2.json": "ca89067f4c9f9752c52ede7fbced6dc35a610e38ada8bb82f72c2addd5d52dc4",
    "ci-52216779367-attempt-3.json": "a918f9d0c196087f329c7517f22b5ff4e6b6beee68961871c5fbbe247c570481",
    "ci-52058838005-attempt-1.json": "78c3a97a28c136d72c9a3d3017d079e8e4d3d54bfbfdfa29ed892db32d57a47b",
    "ci-52070331005-attempt-1.json": "b961fcd174a98ed84423a8cbbcda0331229f28a5a42b99f497a2f7b85e06d261",
}


def snapshot(directory, name):
    raw=(directory/name).read_bytes()
    if hashlib.sha256(raw).hexdigest()!=SOURCES[name]:
        raise ValueError("CI evidence differs from frozen observation")
    text=raw.decode("utf-8")
    d=json.loads(text)
    jobs=d["jobs"]
    if len(jobs)!=d["total_count"] or len({j["name"] for j in jobs})!=len(jobs):
        raise ValueError("incomplete or duplicate job snapshot")
    return text, {j["name"]:j for j in jobs}


def unassigned(j):
    return j["conclusion"]=="cancelled" and not j["runner_assigned"] and not j["steps"]


def queue_recovery(views):
    a,b=views
    return {"same_sha":{j["head_sha"] for j in a.values()}=={j["head_sha"] for j in b.values()},
            "unassigned_cancellations":sorted(n for n,j in a.items() if unassigned(j)),
            "first_failure_steps":sorted(n for n,j in a.items() if any(s["conclusion"]=="failure" for s in j["steps"])),
            "rerun_recovered":sorted(n for n,j in a.items() if unassigned(j) and b.get(n,{}).get("conclusion")=="success"),
            "latest_non_success":sorted(n for n,j in b.items() if j["conclusion"]!="success"),
            "final_success_count":sum(j["conclusion"]=="success" for j in b.values())}


def cumulative_attempts(views):
    # A rerun API includes previously successful jobs with attempt-specific
    # IDs; use earliest successful appearance, not a new job ID as execution.
    result=[]
    for name in sorted(set.union(*(set(v) for v in views))):
        appearances=[(i+1,v[name]) for i,v in enumerate(views) if name in v]
        first=next((i for i,j in appearances if j["conclusion"]=="success"),None)
        result.append({"job":name,"first_success_attempt":first,
                       "unassigned_cancel_attempts":[i for i,j in appearances if unassigned(j)],
                       "latest_status":appearances[-1][1]["conclusion"]})
    return {"jobs":result,"first_all_success_attempt":next((i+1 for i,v in enumerate(views)
               if all(j["conclusion"]=="success" for j in v.values())),None)}


def cross_revision(views):
    prior,later=views
    failed=sorted(n for n,j in prior.items() if j["conclusion"]=="failure")
    return {"same_sha":{j["head_sha"] for j in prior.values()}=={j["head_sha"] for j in later.values()},
            "prior_failed_jobs":[{"job":n,"failure_steps":sorted(s["name"] for s in prior[n]["steps"] if s["conclusion"]=="failure"),
                                  "later_conclusion":later.get(n,{}).get("conclusion")} for n in failed],
            "later_unassigned_cancellations":sorted(n for n,j in later.items() if unassigned(j)),
            "later_executed_failures":sorted(n for n,j in later.items() if j["conclusion"]=="failure" and j["runner_assigned"]),
            "later_success_count":sum(j["conclusion"]=="success" for j in later.values())}


SPECS=(
 ("ci-queue-recovery-current",("ci-52209774774-attempt-1.json","ci-52209774774-attempt-2.json"),queue_recovery,
  "Compare attempts 1 and 2 of the same run. Return same_sha (sets of head SHA match), unassigned_cancellations "
  "(cancelled, runner_assigned false and no steps in attempt 1), first_failure_steps (job names with at least one "
  "failed step in attempt 1), rerun_recovered (those unassigned cancellations now successful), latest_non_success, "
  "final_success_count. Name lists sorted lexically. Do not infer code failure from a queued cancellation."),
 ("ci-multi-attempt-ledger",("ci-52216779367-attempt-1.json","ci-52216779367-attempt-2.json","ci-52216779367-attempt-3.json"),cumulative_attempts,
  "Reconcile all three actual attempts by exact job name, not job ID. Snapshots can include successful prior jobs. "
  "Return jobs sorted by job, each with job, first_success_attempt (earliest observed successful snapshot number, "
  "null if never), unassigned_cancel_attempts (ascending attempt numbers for cancelled/no runner/no steps), "
  "latest_status (last observed conclusion). Return first_all_success_attempt (first snapshot with all success or null). "
  "Do not claim every prior successful job physically reran just because it reappears."),
 ("ci-cross-revision-failure-evidence",("ci-52058838005-attempt-1.json","ci-52070331005-attempt-1.json"),cross_revision,
  "These are two different historical runs, not automatically two attempts on identical code. Compare exact job names. "
  "Return same_sha, prior_failed_jobs (prior conclusion failure only, sorted by job, each with job, failure_steps "
  "sorted by name where step conclusion failure, later_conclusion or null missing), later_unassigned_cancellations "
  "(cancelled, no runner, no steps), later_executed_failures (failure with runner assigned), later_success_count. "
  "Do not infer a root cause that is not supported by step receipts.")
)


def controls(directory: Path):
    rows=[]
    for cid, names, oracle, goal in SPECS:
        sources, views = {}, []
        for n in names:
            text,v=snapshot(directory,n);sources[n]=text;views.append(v)
        expected=oracle(views);bad=dict(expected);bad.pop(next(iter(bad)))
        rows.append({"id":cid,"family":"operations-evidence","repo":"None9527/NofyAgents public CI",
                     "before":names[0],"after":names[-1],
                     "parent":{**sources,"report.json":json.dumps(bad)},
                     "fixed":{**sources,"report.json":json.dumps(expected)},
                     "oracle":artifact_verifier(expected),"mutable":["report.json"],"goal":goal})
    return rows


def cases(directory: Path, timeout_ms: int):
    result={};order=[]
    for i,c in enumerate(controls(directory)):
        cid=c["id"];files={k:v for k,v in c["parent"].items() if k!="report.json"};family=c["family"]
        result[cid]={"family":family,"task":{"id":cid,"tags":[family,"real-public-ci"],
                      "input":c["goal"]+" Use only the provided evidence; produce exact report.json at workspace root and verify it.",
                      "workspace":{"files":files,"readonly_paths":sorted(files)},
                      "assertions":{"expected_status":"completed"},"verifier":{"program":"python3",
                      "args":verifier_args(c["oracle"]),"timeout_ms":25000,"processes":"single"},"timeout_ms":timeout_ms},
                     "source":{"headers":{n:SOURCES[n] for n in files},
                               "oracle_sha256":hashlib.sha256(c["oracle"].encode()).hexdigest()}}
        order.append((family,cid,"learn" if i==0 else "holdout"))
    return result,order


if __name__=="__main__":
    import argparse
    from .real_longitudinal_corpus import preflight
    p=argparse.ArgumentParser()
    for field in ("root","public-dir","nofyd-bin","nofy-bin","output"):p.add_argument("--"+field,required=True)
    a=p.parse_args()
    if Path(a.output).exists():p.error("preflight report already exists")
    raise SystemExit(preflight(a,control_cases=controls(Path(a.public_dir))))
