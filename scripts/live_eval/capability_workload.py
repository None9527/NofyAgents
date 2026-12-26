"""B3 offline corpus: nontrivial repeatable transformations with independent oracles.

The corpus supplies current raw inputs and a task contract, not a prescribed
implementation or candidate tool. Expected results belong to the evaluator.
No live requests, deployment, or promotion are performed by this module.
"""
from __future__ import annotations

import json
import random

DOMAINS = ("ledger", "data-quality", "policy-timeline", "build-dag")
SPLITS = {"train": (101, 102, 103), "guard": (201, 202, 203), "fresh": (301, 302, 303)}

CONTRACTS = {
    "ledger": (
        "Process payment events as of cutoff. Ignore events with posted_at > cutoff. "
        "Identical event_id repeats are duplicates and must be counted once. Sort eligible "
        "unique events by (posted_at,event_id). A charge increases account balance; refund "
        "decreases it. A reversal negates the amount of an earlier eligible charge or refund "
        "with the same account, once only per original. Ignore invalid reversals. Return "
        "{balances:{account:integer_cents}, invalid_reversals:[event_id,...]} with invalid IDs in processing order."
    ),
    "data-quality": (
        "Join orders to customer events using the exact pair (tenant,customer_id), preserving "
        "leading zeros. Choose the latest customer record at or before cutoff by (updated_at,seq). "
        "A deleted latest row does not fall back to an older row. Return "
        "{joined:[{order_id,segment}], unmatched:[order_id]} preserving input order within each array. "
        "An unmatched order includes a missing or deleted customer."
    ),
    "policy-timeline": (
        "Select the governing policy for each query independently. Only official records with "
        "published_at <= known_at and effective_at <= event_at are eligible; scope must equal "
        "the query scope or '*'. Prefer exact scope over '*', then greatest effective_at, "
        "then published_at, then revision (string). Return {decisions:[{id,revision,limit}]} "
        "in query order. If none eligible use null revision and limit. Never use draft or future records."
    ),
    "build-dag": (
        "Produce deterministic build batches in dependency order. Pre-existing cache hits are "
        "already complete and not scheduled. For each batch select up to capacity currently ready "
        "jobs in lexicographic ID order; a dependency scheduled in this batch is not ready until "
        "the next. If no ready job remains but unscheduled jobs exist, return those IDs in sorted "
        "blocked list. Return {batches:[[id,...],...],blocked:[id,...]}."
    ),
}


def raw_case(domain: str, seed: int) -> dict:
    rng = random.Random(seed)
    if domain == "ledger":
        events = []
        for i in range(8):
            acc = f"a{i % 3}"
            ev = {"event_id": f"e{i:02}", "account": acc, "kind": "charge" if i % 2 else "refund",
                  "cents": rng.randrange(15, 300), "posted_at": i + 1}
            events.append(ev)
        events += [dict(events[2]),
                   {"event_id": "r10", "account": "a1", "kind": "reversal", "original": "e01", "posted_at": 10},
                   {"event_id": "r11", "account": "a1", "kind": "reversal", "original": "e01", "posted_at": 11},
                   {"event_id": "r12", "account": "a0", "kind": "reversal", "original": "e01", "posted_at": 12},
                   {"event_id": "r13", "account": "a2", "kind": "reversal", "original": "e02", "posted_at": 13},
                   {"event_id": "r14", "account": "a2", "kind": "reversal", "original": "missing", "posted_at": 14}]
        rng.shuffle(events)
        return {"cutoff": [11, 13, 14][seed % 3], "events": events}
    if domain == "data-quality":
        customers = []
        segments = ["bronze", "silver", "gold"]
        for tenant in ("east", "west"):
            for customer in ("001", "1", "007"):
                for n in range(3):
                    customers.append({"tenant":tenant,"customer_id":customer,"updated_at": n+1,
                                      "seq":n, "segment":rng.choice(segments),
                                      "deleted":n==2 and tenant=="east" and customer=="001"})
        customers.append({"tenant":"west","customer_id":"007","updated_at":2,"seq":99,
                          "segment":"override","deleted":False})
        rng.shuffle(customers)
        keys=[("east","001"),("west","001"),("east","1"),("west","007"),("east","999"),("west","1")]
        orders=[{"order_id":f"order-{seed}-{i}","tenant":t,"customer_id":c} for i,(t,c) in enumerate(keys)]
        rng.shuffle(orders)
        return {"cutoff":2+seed%2,"customers":customers,"orders":orders}
    if domain == "policy-timeline":
        policies = [
            {"revision":"global-1","scope":"*","published_at":1,"effective_at":2,"official":True,"limit":rng.randrange(50,100)},
            {"revision":"global-2","scope":"*","published_at":4,"effective_at":5,"official":True,"limit":rng.randrange(100,200)},
            {"revision":"north-1","scope":"north","published_at":3,"effective_at":4,"official":True,"limit":rng.randrange(200,300)},
            {"revision":"north-backdated","scope":"north","published_at":8,"effective_at":5,"official":True,"limit":rng.randrange(300,400)},
            {"revision":"north-draft","scope":"north","published_at":1,"effective_at":6,"official":False,"limit":999},
            {"revision":"north-next","scope":"north","published_at":7,"effective_at":10,"official":True,"limit":rng.randrange(400,500)},
        ]
        rng.shuffle(policies)
        conditions=[("north",3,5),("north",7,7),("north",8,7),("north",8,11),("south",4,5),("south",1,1)]
        queries=[{"id":f"query-{seed}-{i}","scope":s,"known_at":k,"event_at":e} for i,(s,k,e) in enumerate(conditions)]
        rng.shuffle(queries)
        return {"policies":policies,"queries":queries}
    if domain == "build-dag":
        ids=[f"j{i:02}" for i in range(11)]
        deps={id_:rng.sample(ids[:i],rng.randrange(min(3,i)+1)) for i,id_ in enumerate(ids)}
        if seed%3==0:
            deps["j00"]=["j01"];deps["j01"]=["j00"]
        elif seed%3==1:
            deps["j09"]=["missing"]
        cached=["j02","j04"] if seed%2==0 else ["j03"]
        jobs=[{"id":id_,"depends_on":dep} for id_,dep in deps.items()]
        rng.shuffle(jobs)
        return {"capacity":2+seed%2,"cached":cached,"jobs":jobs}
    raise ValueError("unknown domain")


def oracle(domain: str, raw: dict) -> dict:
    if domain=="ledger":
        signed = {}; reversed_ids=set(); balances={}; invalid=[]; seen=set()
        for e in sorted(raw["events"],key=lambda x:(x["posted_at"],x["event_id"])):
            eid=e["event_id"];account=e["account"]
            if e["posted_at"]>raw["cutoff"] or eid in seen: continue
            seen.add(eid)
            if e["kind"]=="reversal":
                origin=e["original"]
                if origin not in signed or signed[origin][0]!=account or origin in reversed_ids:
                    invalid.append(eid);continue
                delta=-signed[origin][1];reversed_ids.add(origin)
            else:
                delta=e["cents"] if e["kind"]=="charge" else -e["cents"]
                signed[eid]=(account,delta)
            balances[account]=balances.get(account,0)+delta
        return {"balances":balances,"invalid_reversals":invalid}
    if domain=="data-quality":
        joined=[];unmatched=[]
        for order in raw["orders"]:
            eligible=[c for c in raw["customers"] if c["tenant"]==order["tenant"] and
                      c["customer_id"]==order["customer_id"] and c["updated_at"]<=raw["cutoff"]]
            current=max(eligible,key=lambda c:(c["updated_at"],c["seq"]),default=None)
            if current is None or current["deleted"]:unmatched.append(order["order_id"])
            else:joined.append({"order_id":order["order_id"],"segment":current["segment"]})
        return {"joined":joined,"unmatched":unmatched}
    if domain=="policy-timeline":
        out=[]
        for q in raw["queries"]:
            candidates=[p for p in raw["policies"] if p["official"] and p["scope"] in ("*",q["scope"])
                        and p["published_at"]<=q["known_at"] and p["effective_at"]<=q["event_at"]]
            rank=lambda p:(p["scope"]==q["scope"],p["effective_at"],p["published_at"],p["revision"])
            current=max(candidates,key=rank,default=None)
            out.append({"id":q["id"],"revision":current["revision"] if current else None,
                        "limit":current["limit"] if current else None})
        return {"decisions":out}
    if domain=="build-dag":
        done=set(raw["cached"]);pending={j["id"]:set(j["depends_on"]) for j in raw["jobs"] if j["id"] not in done}
        batches=[]
        while pending:
            ready=sorted(i for i,d in pending.items() if d<=done)[:raw["capacity"]]
            if not ready:break
            batches.append(ready);done.update(ready)
            for i in ready:del pending[i]
        return {"batches":batches,"blocked":sorted(pending)}
    raise ValueError("unknown domain")


def corpus():
    for domain in DOMAINS:
        for split,seeds in SPLITS.items():
            for seed in seeds:
                raw=raw_case(domain,seed)
                yield {"id":f"{domain}-{seed}","domain":domain,"split":split,
                       "contract":CONTRACTS[domain],"raw":raw,"expected":oracle(domain,raw)}


def eval_case(row):
    # Do not pass the expected result in the prompt or in any workspace file.
    return {"id":row["id"],"tags":[row["domain"],row["split"]],
            "input":row["contract"]+"\nCurrent input:\n"+json.dumps(row["raw"],separators=(",",":"))+
                    "\nReturn only the requested JSON object.",
            "assertions":{"expected_status":"completed","json_pointer_equals":{"":row["expected"]}}}
