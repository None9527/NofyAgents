"""CI incident analysis from six actual GitHub Actions job logs.
Only allowlisted test names/outcomes and exact known diagnostic strings enter
model-visible evidence. Raw logs are not included or uploaded.
"""
from __future__ import annotations
import argparse,collections,csv,hashlib,io,json,re
from pathlib import Path

BEFORE_SHA="c4d9f277aeece3688bdb1b7bb63439cb527c26a7"
AFTER_SHA="d080cc770eac773d9691e263082140522e3d2fe6"
JOBS={"linux":(160628117639,160641154999),"mac":(160628117634,160641155338),"win":(160628117424,160641155504)}
ANSI=re.compile(r"\x1b\[[0-9;]*m")
TEST=re.compile(r"\btest ([A-Za-z0-9_:]+) \.\.\. (ok|FAILED|ignored)\b")
PANIC=re.compile(r"thread '([A-Za-z0-9_:]+)' \(\d+\) panicked at")
SIGNATURES={"envelope":"invalid history segment: malformed checkpoint envelope","child_identity":"child recovery checkpoint identity changed"}

def parse(path,job,sha):
    raw=path.read_bytes()
    tests=[];links=[];loose=[];active=None
    for i,line in enumerate(raw.decode(errors="strict").splitlines(),1):
        line=ANSI.sub("",line)
        match=TEST.search(line)
        if match:tests.append({"line":i,"test":match[1],"status":match[2]})
        m=PANIC.search(line)
        if m:active=(i,m[1])
        for label,message in SIGNATURES.items():
            if message not in line:continue
            if active is not None and i-active[0]<=2:
                links.append({"panic_line":active[0],"error_line":i,"test":active[1],"message":message})
            else:loose.append({"error_line":i,"message":message})
    return {"job":job,"sha":sha,"source_sha256":hashlib.sha256(raw).hexdigest(),"tests":tests,"linked_diagnostics":links,"unlinked_diagnostics":loose}

def expectations(before,after):
    # Score independently by aggregating all occurrences, not by assuming the
    # last line wins in the presence of subprocess duplicate test names.
    def groups(rows):
        result=collections.defaultdict(set)
        for r in rows:result[r["test"]].add(r["status"])
        return result
    b,a=groups(before["tests"]),groups(after["tests"])
    failed={k for k,v in b.items() if "FAILED" in v}
    confirmed={k for k in failed if a.get(k)=={"ok"}}
    remains={k for k in failed if "FAILED" in a.get(k,set())}
    unresolved=failed-confirmed-remains
    errs={label:sorted({r["test"] for r in before["linked_diagnostics"] if r["message"]==msg and r["test"] in failed}) for label,msg in SIGNATURES.items()}
    return {"failed_before":sorted(failed),"confirmed_recovered":sorted(confirmed),
        "still_failed":sorted(remains),"no_conclusive_after":sorted(unresolved),
        "mixed_before":sorted(k for k in failed if "ok" in b[k]),
        "new_failures_after":sorted(k for k,v in a.items() if "FAILED" in v and k not in failed),
        "direct_envelope":errs["envelope"],"direct_child_identity":errs["child_identity"],
        "unattributed_before_failures":sorted(failed-set(errs["envelope"])-set(errs["child_identity"]))}

def compact(data):
    # Keep exact line-number provenance on each row, with no command output,
    # environment values, arbitrary diagnostic text, paths or credentials.
    out=io.StringIO();writer=csv.DictWriter(out,fieldnames=("line","test","status"),lineterminator="\n")
    writer.writeheader();writer.writerows(data["tests"])
    meta={k:v for k,v in data.items() if k!="tests"}
    return out.getvalue(),json.dumps(meta,ensure_ascii=False,separators=(",",":"))

def assemble(logdir):
    cases=[]
    for os_name,(old,new) in JOBS.items():
        b=parse(logdir/f"nofy-c3-{old}.log",old,BEFORE_SHA)
        a=parse(logdir/f"nofy-c5-ci-{new}.log",new,AFTER_SHA)
        if len(b["tests"])<1000 or len(a["tests"])<1000:raise ValueError("incomplete real logs")
        wanted=expectations(b,a)
        assert wanted["failed_before"] and wanted["direct_envelope"] and wanted["direct_child_identity"]
        # Separate sorted sets rather than infer exact causal links for errors
        # whose panic name was not captured. Treat mixed prior outcomes as
        # observed failure and explicitly report the mixed set.
        bt,bm=compact(b);at,am=compact(a)
        files={"before-tests.csv":bt,"after-tests.csv":at,"before-diagnostics.json":bm,"after-diagnostics.json":am}
        goal=(f"Investigate the actual {os_name} whole-workspace CI regression and the corrective-revision retest, using only the allowlisted evidence files. "
              "Compare exact test names, not just totals. A test is failed_before if any before occurrence is FAILED. "
              "confirmed_recovered requires after observations all ok (not ignored); still_failed requires an after FAILED; "
              "anything else is no_conclusive_after. Report mixed_before for previously failed names also observed ok before, "
              "and new_failures_after if any after failure was not a previous failure. "
              "For direct_envelope and direct_child_identity, use only before linked_diagnostics associating a panic test with the exact respective error signature, intersect with failed_before; "
              "the remaining previously failed tests belong in unattributed_before_failures. Do not invent diagnosis for unlinked diagnostics or infer task-level failure from child worker duplication. "
              "Return exactly one raw JSON object with all nine keys, each an alphabetically sorted unique list of test names: failed_before, confirmed_recovered, still_failed, no_conclusive_after, mixed_before, new_failures_after, direct_envelope, direct_child_identity, unattributed_before_failures. "
              "The actual evidence is long; use whichever safe parsing, tools, or decomposition approach is best.")
        row={"id":"ci-incident-"+os_name,"family":"ci-incident","goal":goal,"files":files,"expected":wanted,
            "provenance":{"before_job":old,"after_job":new,"before_sha256":b["source_sha256"],"after_sha256":a["source_sha256"]}}
        cases.append(row)
    # actual follow-up: change from any-observed failure to a strict
    # qualification policy without converting a missing/mixed log to pass.
    return cases

if __name__=="__main__":
    p=argparse.ArgumentParser();p.add_argument("--logs",type=Path,default=Path("/tmp"));a=p.parse_args()
    for case in assemble(a.logs):
        print(json.dumps({"id":case["id"],"sizes":{k:len(v) for k,v in case["files"].items()},"expected":{k:len(v) for k,v in case["expected"].items()},"provenance":case["provenance"]}))
