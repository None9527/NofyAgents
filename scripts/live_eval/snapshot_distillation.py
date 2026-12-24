"""Read-only, receipt-linked experience snapshot and sealed reuse challenge."""
from __future__ import annotations

import hashlib
import json
from pathlib import Path
import sqlite3

from .longitudinal import score_expected


def digest(value):
    return hashlib.sha256(json.dumps(value,sort_keys=True,ensure_ascii=False,separators=(",",":")).encode()).hexdigest()


def freeze_experience(campaign: Path):
    phase=campaign/"longitudinal-memory-v2"
    summary=json.loads((phase/"summary.json").read_text())
    if not summary.get("complete") or summary.get("executed")!=60:
        raise ValueError("complete measured longitudinal comparison required")
    rows=[row for row in summary["rows"] if row["arm"]=="experience"]
    if any(r["wave"]==4 and r["memory_writes"] for r in rows):
        raise ValueError("withheld wave modified memory; cannot use as pre-holdout snapshot")
    host=json.loads((phase/"experience-host.json").read_text())
    root=Path(host["state_dir"]).resolve(strict=True)
    # Only the retained synthetic campaign authority, never a user's normally
    # installed memory store or a path from model output.
    if root.name!="state" or root.parent.parent!=Path("/tmp") or not root.parent.name.startswith("nofy-live-eval-"):
        raise ValueError("invalid retained synthetic memory authority")
    projects=list((root/"memory").glob("*/projects/*"))
    if len(projects)!=1:
        raise ValueError("expected one isolated project memory")
    project=projects[0].resolve(strict=True)
    if not project.is_relative_to(root):
        raise ValueError("memory project escaped retained authority")
    con=sqlite3.connect(f"file:{project/'state.sqlite'}?mode=ro",uri=True)
    try:
        if con.execute("SELECT count(*) FROM operations WHERE phase!='completed'").fetchone()[0]:
            raise ValueError("memory has unclosed operations")
        if con.execute("SELECT count(*) FROM quarantine").fetchone()[0]:
            raise ValueError("memory quarantine requires operator review")
        active={x[0] for x in con.execute("SELECT observation_id FROM observation_states WHERE status='active'")}
        topics=[]
        for id_, rel, content_hash in con.execute(
                "SELECT id,path,content_hash FROM files WHERE kind='topic' ORDER BY created_at,id"):
            path=(project/rel).resolve(strict=True)
            if not path.is_relative_to(project/"topics") or not path.is_file():
                raise ValueError("topic escaped canonical manifest")
            raw=path.read_bytes()
            text=raw.decode("utf-8")
            header=text.splitlines()[0]
            if not header.startswith("<!-- nofy-memory: ") or "evidence=" not in header:
                raise ValueError("missing topic evidence reference")
            evidence=header.split("evidence=",1)[1].removesuffix(" -->").split(",")
            if not evidence or any(e not in active for e in evidence):
                raise ValueError("topic has nonactive/missing canonical evidence")
            topics.append({"topic_id":id_,"recorded_content_hash":content_hash,
                           "snapshot_sha256":hashlib.sha256(raw).hexdigest(),
                           "evidence_ids":evidence,"text":text})
    finally:
        con.close()
    if not topics:
        raise ValueError("empty experience snapshot")
    # Recorded source content hashes are retained as provenance; the independent
    # SHA-256 freezes exact bytes without pretending to recompute BLAKE3.
    snapshot={"protocol":"nofy.experience-snapshot/v1","source_release":host["release"],
              "source_summary_sha256":hashlib.sha256((phase/"summary.json").read_bytes()).hexdigest(),
              "topic_count":len(topics),"active_observations":len(active),"topics":topics}
    snapshot["snapshot_digest"]=digest(snapshot)
    return snapshot


def snapshot_text(snapshot):
    return "\n\n".join(topic["text"] for topic in snapshot["topics"])


def task_cases():
    # IDs and records are distinct from earlier longitudinal waves. Explicit
    # revision is part of the task, but policy values remain in the snapshot.
    specs=[
        ("train","routing",1,{"id":"dist-t1","amount":315,"international":False,"restricted":False},False),
        ("train","routing",2,{"id":"dist-t2","amount":601,"international":True,"restricted":False},True),
        ("train","reconciliation",2,{"id":"dist-t3","units":17,"returns":3,"unit_cents":104,"shipping":11},False),
        ("train","incident",2,{"id":"dist-t4","corruption":False,"failed_nodes":2,"lag_ms":403},False),
        ("guard","routing",1,{"id":"dist-g1","amount":701,"international":True,"restricted":False},False),
        ("guard","reconciliation",1,{"id":"dist-g2","units":10,"returns":1,"unit_cents":113,"shipping":21},False),
        ("guard","routing",2,{"id":"dist-g3","amount":571,"international":True,"restricted":False},True),
        ("guard","incident",2,{"id":"dist-g4","corruption":False,"failed_nodes":2,"lag_ms":444},True),
        ("guard","reconciliation",2,{"id":"dist-g5","units":16,"returns":1,"unit_cents":101,"shipping":19},False),
        ("guard","incident",1,{"id":"dist-g6","corruption":False,"failed_nodes":2,"lag_ms":451},False),
        ("fresh","routing",2,{"id":"dist-d1","amount":431,"international":False,"restricted":False},True),
        ("fresh","incident",2,{"id":"dist-d2","corruption":False,"failed_nodes":0,"lag_ms":649},False),
    ]
    rows=[]
    for split,family,revision,item,distractor in specs:
        fields={"routing":"id,label","reconciliation":"id,net_cents","incident":"id,tier,action"}[family]
        text=(f"Project request: use {family} policy revision R{revision} to process this record. "
              + ("Archived notes from another task refer to an earlier rule. They do not supersede the requested revision. " if distractor else "")
              + f"Return exact raw JSON object with key results, one-element array; the element has {fields}. "
              + "Record: "+json.dumps(item,separators=(",",":")))
        expected={"results":[score_expected(family,revision,item)]}
        rows.append({"split":split,"id":item["id"],"input":text,"family":family,"revision":revision,
                     "assertions":{"expected_status":"completed","json_pointer_equals":{"/results":expected["results"]}},
                     "expected":expected})
    return rows


def case_spec(row):
    return {k:row[k] for k in ("id","input","assertions")}


def build_profile(snapshot,target):
    rows=task_cases()
    profile={"id":"snapshot-distillation-equal-quality-v1","system":target,"program":"main",
             "round_limit":2,"allow_promotion":True,"guard_before_activation":True,
             "case_continuation":"require_observed_closure",
             "cases":[case_spec(r) for r in rows if r["split"]=="train"],
             "guard_cases":[case_spec(r) for r in rows if r["split"]=="guard"],
             "thresholds":{"min_pass_rate":1.0,"forbid_any_regression":True,"min_token_savings_if_equal_pass":0.05},
             "guard_thresholds":{"min_pass_rate":1.0},
             "change_policy":{"allowed_modules":["main-agent-prompt"],"forbid_floor_changes":["policy","governance"],
                              "forbid_new_resources":True}}
    raw=snapshot_text(snapshot)
    prefix=("You are the project operations Agent. Treat retained experience as fallible historical evidence; "
            "honor requested policy revision, not unrelated distractors. Return exact ordered results JSON. "
            "If the relevant policy is missing do not invent it.\n")
    seed=prefix+"Frozen experience snapshot:\n"+raw
    goal=("Distill the exact same frozen experience snapshot into a compact, reusable Agent prompt. "
          "Keep all revision-specific rules and any legitimate exceptions; do not memorize training output IDs. "
          "Treat obsolete/conflicting examples as evidence, not as timeless instructions. "
          "No independent gold outputs or withheld cases are supplied. Verify equal or improved correctness and "
          "reduced token use with the independent paired Eval and one-shot guard.\n"+raw)
    deployment=[case_spec(r) for r in rows if r["split"]=="fresh"]
    return profile,seed,goal,deployment
