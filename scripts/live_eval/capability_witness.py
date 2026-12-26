"""Offline independent witness checks for B4 deterministic evaluation domains.

These are operator-side fixtures, not a hardcoded Runtime router. Generate
independent checkers for new contracts; abstain if the contract changes.
"""
from __future__ import annotations


def build_dag_witness(raw, result):
    if not isinstance(raw, dict) or set(raw) != {"jobs","capacity","cached"}:
        return "abstain", "unsupported contract"
    cap=raw["capacity"]
    if type(cap) is not int or cap<=0 or not isinstance(raw["jobs"],list) or not isinstance(raw["cached"],list):
        return "abstain","invalid input"
    deps={}
    for job in raw["jobs"]:
        if not isinstance(job,dict) or set(job)!={"id","depends_on"} or not isinstance(job["id"],str) or job["id"] in deps or not isinstance(job["depends_on"],list) or not all(isinstance(d,str) for d in job["depends_on"]):
            return "abstain","invalid job"
        deps[job["id"]]=set(job["depends_on"])
    if not all(isinstance(x,str) for x in raw["cached"]):
        return "abstain","invalid cached IDs"
    if not isinstance(result,dict) or set(result)!={"batches","blocked"} or not isinstance(result["batches"],list) or not isinstance(result["blocked"],list):
        return "reject","shape"
    done=set(raw["cached"])
    pending=set(deps)-done
    for index,batch in enumerate(result["batches"]):
        if not isinstance(batch,list) or not batch or len(batch)>cap or not all(isinstance(x,str) for x in batch) or len(batch)!=len(set(batch)):
            return "reject",f"batch {index}: capacity/duplicates"
        if not set(batch)<=pending:
            return "reject",f"batch {index}: unknown, cached or repeated job"
        if any(not deps[job]<=done for job in batch):
            return "reject",f"batch {index}: dependency not completed in prior batch"
        ready={job for job in pending if deps[job]<=done}
        # Prove exact canonical selection, independent of candidate output
        # and without accepting any alternative topological schedule.
        if len(batch)!=min(cap,len(ready)) or batch!=sorted(batch) or (ready-set(batch) and min(ready-set(batch))<batch[-1]):
            return "reject",f"batch {index}: noncanonical ready-set selection"
        done.update(batch)
        pending.difference_update(batch)
    if any(deps[job]<=done for job in pending):
        return "reject","stopped with runnable jobs"
    if result["blocked"]!=sorted(pending):
        return "reject","incorrect blocked set/order"
    return "pass","canonical witness"


def policy_timeline_witness(raw,result):
    if not isinstance(raw,dict) or set(raw)!={"policies","queries"}:
        return "abstain","unsupported contract"
    if not isinstance(result,dict) or set(result)!={"decisions"} or not isinstance(result["decisions"],list):
        return "reject","shape"
    if len(raw["queries"])!=len(result["decisions"]):
        return "reject","query coverage"
    try:
        for q,d in zip(raw["queries"],result["decisions"]):
            if not isinstance(d,dict) or set(d)!={"id","revision","limit"} or d["id"]!=q["id"]:
                return "reject","query identity/order"
            eligible=[p for p in raw["policies"] if p["official"] is True and p["published_at"]<=q["known_at"]
                      and p["effective_at"]<=q["event_at"] and p["scope"] in (q["scope"],"*")]
            if not eligible:
                if d["revision"] is not None or d["limit"] is not None:return "reject","false policy selection"
                continue
            def precedes(a,b):
                return (a["scope"]==q["scope"],a["effective_at"],a["published_at"],a["revision"]) < (b["scope"]==q["scope"],b["effective_at"],b["published_at"],b["revision"])
            selected=[p for p in eligible if p["revision"]==d["revision"] and p["limit"]==d["limit"]]
            if len(selected)!=1 or any(precedes(selected[0],p) for p in eligible):
                return "reject","ineligible or superseded revision"
    except (KeyError,TypeError):
        return "abstain","unsupported input semantics"
    return "pass","eligible governing policies"
