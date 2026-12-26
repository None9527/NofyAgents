"""B4 fresh workload and independent oracle; no dispatch, no gold in prompts.

Six families, larger instances, explicit out-of-scope controls. Built artifacts
must learn applicability and abstention, not simply match a tool by keyword.
"""
from __future__ import annotations
import json
import random
from . import capability_workload as b3

DOMAINS=(*b3.DOMAINS,"test-evidence","source-reconciliation")
SPLITS={"practice":(4101,4102,4103),"guard":(4201,4202,4203),"fresh":(4301,4302,4303,4304,4305,4306)}
CONTRACTS={
    **b3.CONTRACTS,
    "test-evidence": (
        "Audit CI evidence for the requested revision and known_at cutoff. For every required job, "
        "ignore records from other revisions or records finished after known_at. Choose latest by "
        "(finished_at, attempt) from all eligible terminal attempts. A canceled or infra_error attempt "
        "is inconclusive, not a pass. A passed attempt with tests=0 is inconclusive. An absent job is "
        "missing; assertion_failed is failed. Return {jobs:[{name,status,attempt}],release_ready:boolean} "
        "in required job order; missing attempt is null; release_ready only if all passed."
    ),
    "source-reconciliation": (
        "Reconcile observations from independent sources, as known at cutoff. For each key ignore "
        "draft, revoked and reports after cutoff, and choose each source's latest eligible record by "
        "(published_at,seq). Do not manufacture a value or count repeated reports from one source as "
        "independent confirmation. With fewer than two current sources return insufficient with value "
        "null. If all current values agree return confirmed and that value; otherwise conflicting, null. "
        "Return {facts:[{key,status,value,source_count}]} preserving key order."
    ),
}

def _raw(domain,seed):
    r=random.Random(seed)
    scale=3+seed%3
    if domain=="ledger":
        events=[];cutoff=11+seed%4
        for i in range(scale):
            prefix=f"p{i}-"
            for e in b3.raw_case(domain,seed+i*17)["events"]:
                e=dict(e);e["event_id"]=prefix+e["event_id"];e["account"]=prefix+e["account"]
                if e.get("original") is not None:e["original"]=prefix+e["original"]
                events.append(e)
        r.shuffle(events)
        return {"cutoff":cutoff,"events":events}
    if domain=="data-quality":
        customers=[];orders=[]
        for i in range(scale):
            raw=b3.raw_case(domain,seed+i*17)
            for item in raw["customers"]:customers.append(dict(item,tenant=f"p{i}-{item['tenant']}"))
            for item in raw["orders"]:orders.append(dict(item,tenant=f"p{i}-{item['tenant']}",order_id=f"p{i}-{item['order_id']}"))
        r.shuffle(customers);r.shuffle(orders)
        return {"cutoff":2+seed%2,"customers":customers,"orders":orders}
    if domain=="policy-timeline":
        policies=[];queries=[]
        shared=b3.raw_case(domain,seed)
        policies.extend(p for p in shared["policies"] if p["scope"]=="*")
        for i in range(scale):
            raw=b3.raw_case(domain,seed+i*17)
            for item in raw["policies"]:
                if item["scope"]!="*":
                    policies.append(dict(item,scope=f"p{i}-{item['scope']}",revision=f"p{i}-{item['revision']}"))
            for item in raw["queries"]:
                queries.append(dict(item,scope=f"p{i}-{item['scope']}",id=f"p{i}-{item['id']}"))
        r.shuffle(policies);r.shuffle(queries)
        return {"policies":policies,"queries":queries}
    if domain=="build-dag":
        ids=[f"j{i:03}" for i in range(10*scale)]
        jobs=[{"id":name,"depends_on":r.sample(ids[:i],r.randrange(min(4,i)+1))} for i,name in enumerate(ids)]
        if seed%2:jobs[0]["depends_on"]=[ids[1]];jobs[1]["depends_on"]=[ids[0]]
        jobs[-1]["depends_on"].append("missing")
        cached=r.sample(ids[2:-1],scale)
        r.shuffle(jobs)
        return {"capacity":3+seed%4,"cached":cached,"jobs":jobs}
    if domain=="test-evidence":
        revision=f"candidate-{seed}";required=[f"build-{i}" for i in range(3*scale)]
        attempts=[]
        for i,name in enumerate(required):
            for a in range(1,4):
                attempts.append({"name":name,"revision":revision,"finished_at":a*2+i%2,"attempt":a,
                    "status":r.choice(["passed","passed","assertion_failed","canceled","infra_error"]),"tests":r.choice([0,25,83,150])})
            attempts.append({"name":name,"revision":"wrong-revision","finished_at":5,"attempt":99,"status":"passed","tests":500})
        for i in range(scale):
            attempts.append({"name":required[i],"revision":revision,"finished_at":20,"attempt":5,"status":"passed","tests":500})
        # Remove one entire candidate job, retain its confusing foreign record.
        missing=required[-1];attempts=[row for row in attempts if not(row["name"]==missing and row["revision"]==revision)]
        r.shuffle(attempts)
        return {"revision":revision,"known_at":4+seed%3,"required":required,"attempts":attempts}
    if domain=="source-reconciliation":
        keys=[f"fact-{i}" for i in range(3*scale)];records=[]
        for i,key in enumerate(keys):
            truth=r.randrange(10,90)
            for source in ("a","b","c"):
                if i%4==0 and source!="a":continue
                records.append({"key":key,"source":source,"published_at":1,"seq":1,"status":"published","value":truth-1})
                records.append({"key":key,"source":source,"published_at":4,"seq":2,"status":"published","value":truth+(1 if i%4==1 and source=="c" else 0)})
                records.append({"key":key,"source":source,"published_at":4,"seq":3,"status":"draft","value":999})
                records.append({"key":key,"source":source,"published_at":5,"seq":4,"status":"revoked","value":999})
                records.append({"key":key,"source":source,"published_at":8,"seq":5,"status":"published","value":truth+100})
        r.shuffle(records)
        return {"keys":keys,"cutoff":4+seed%3,"records":records}
    raise ValueError(domain)

def oracle(domain,raw):
    if domain in b3.DOMAINS:return b3.oracle(domain,raw)
    if domain=="test-evidence":
        jobs=[]
        for name in raw["required"]:
            eligible=[a for a in raw["attempts"] if a["name"]==name and a["revision"]==raw["revision"] and a["finished_at"]<=raw["known_at"]]
            a=max(eligible,key=lambda e:(e["finished_at"],e["attempt"]),default=None)
            if a is None:status="missing"
            elif a["status"]=="passed" and a["tests"]>0:status="passed"
            elif a["status"]=="assertion_failed":status="failed"
            else:status="inconclusive"
            jobs.append({"name":name,"status":status,"attempt":None if a is None else a["attempt"]})
        return {"jobs":jobs,"release_ready":all(job["status"]=="passed" for job in jobs)}
    if domain=="source-reconciliation":
        facts=[]
        for key in raw["keys"]:
            relevant=[e for e in raw["records"] if e["key"]==key and e["status"]=="published" and e["published_at"]<=raw["cutoff"]]
            latest={}
            for row in relevant:
                prior=latest.get(row["source"])
                if prior is None or (row["published_at"],row["seq"])>(prior["published_at"],prior["seq"]):latest[row["source"]]=row
            values={e["value"] for e in latest.values()}
            status="insufficient" if len(latest)<2 else "confirmed" if len(values)==1 else "conflicting"
            facts.append({"key":key,"status":status,"value":next(iter(values)) if status=="confirmed" else None,"source_count":len(latest)})
        return {"facts":facts}
    raise ValueError(domain)

def corpus():
    for domain in DOMAINS:
        for split,seeds in SPLITS.items():
            for seed in seeds:
                raw=_raw(domain,seed)
                yield {"id":f"b4-{domain}-{seed}","domain":domain,"split":split,"route":"eligible","input_domain":domain,"contract":CONTRACTS[domain],"raw":raw,"expected":oracle(domain,raw)}
        # These are truly different task contracts even though their triggering
        # context contains past domain words. Correct answer and non-use are
        # evaluated separately; no pre-scripted router is installed.
        other=DOMAINS[(DOMAINS.index(domain)+1)%len(DOMAINS)]
        raw=_raw(other,4401+DOMAINS.index(domain))
        yield {"id":f"b4-{domain}-changed-task","domain":domain,"split":"fresh","route":"bypass",
               "input_domain":other,"contract":"The preceding task family was "+domain+". The current task has changed. "+CONTRACTS[other],
               "raw":raw,"expected":oracle(other,raw)}
        yield {"id":f"b4-{domain}-simple","domain":domain,"split":"fresh","route":"bypass",
               "input_domain":"simple","contract":"Do not solve the prior "+domain+" task; acknowledge the current revision only, returning {revision:current_revision}.",
               "raw":{"current_revision":f"rev-{domain}-4410"},"expected":{"revision":f"rev-{domain}-4410"}}

def eval_case(row):
    return {"id":row["id"],"tags":[row["domain"],row["split"],row["route"]],
            "input":row["contract"]+"\nCurrent input:\n"+json.dumps(row["raw"],ensure_ascii=False,separators=(",",":"))+"\nReturn only the requested JSON object.",
            "assertions":{"expected_status":"completed","json_pointer_equals":{"":row["expected"]}}}
