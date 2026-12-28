"""C7: one growing, portable analytics CLI over frozen public evidence."""
from __future__ import annotations

import csv
import io
import json
from collections import Counter, defaultdict
from decimal import Decimal
from pathlib import Path

from .real_long_horizon_corpus import source, integer_units, DIGESTS
from .real_long_horizon_ops import snapshot, SOURCES, unassigned


def case(argv, expected=None, invalid=False):
    return {"argv":argv,"expected":expected,"invalid":invalid}


def weather(rows, year, threshold, month=None):
    r=[x for x in rows if int(x["date"][:4])==year and (month is None or int(x["date"][5:7])==month)]
    qualified=[x for x in r if Decimal(x["precipitation"]) >= Decimal(threshold)]
    return {"observations":len(r),"qualifying_days":len(qualified),
            "rain_tenths":sum(integer_units(x["precipitation"],10) for x in qualified)}


def flights(rows, endpoint, airports, threshold):
    groups=defaultdict(list)
    for r in rows:
        if r[endpoint] in airports:groups[r[endpoint]].append(r)
    return {"airports":[{"airport":a,"records":len(g),"delayed":sum(r["delay"]>=threshold for r in g),
                         "early":sum(r["delay"]<0 for r in g),"distance_sum":sum(r["distance"] for r in g)}
                        for a,g in sorted(groups.items())]}


def vehicles(rows, lo, hi, origins, required, minimum=0):
    groups=defaultdict(list)
    for r in rows:
        if lo<=int(r["Year"][:4])<=hi and r["Origin"] in origins:groups[r["Origin"]].append(r)
    fields={"mpg":("Miles_per_Gallon",),"hp":("Horsepower",),"both":("Miles_per_Gallon","Horsepower")}[required]
    result=[]
    for name,g in sorted(groups.items()):
        if len(g)<minimum:continue
        e=[r for r in g if all(r[f] is not None for f in fields)]
        result.append({"origin":name,"records":len(g),"eligible":len(e),"weight_sum":sum(r["Weight_in_lbs"] for r in e)})
    return {"origins":result}


def ci(jobs, extended=False):
    row={"success":sum(j["conclusion"]=="success" for j in jobs.values()),
         "failures":sorted(n for n,j in jobs.items() if j["conclusion"]=="failure"),
         "unassigned":sorted(n for n,j in jobs.items() if unassigned(j))}
    if extended:
        row["failed_steps"]={n:sorted(s["name"] for s in j["steps"] if s["conclusion"]=="failure")
                             for n,j in sorted(jobs.items()) if j["conclusion"]=="failure"}
    return row


def csv_rows(rows):
    out=io.StringIO();w=csv.DictWriter(out,fieldnames=list(rows[0]));w.writeheader();w.writerows(rows)
    return out.getvalue()


def project(public_dir: Path):
    raw={n:source(public_dir,n) for n in ("seattle-weather.csv","flights-2k.json","cars.json")}
    known,view=snapshot(public_dir,"ci-52058838005-attempt-1.json")
    raw["build-run.json"]=known
    provenance={n:DIGESTS[n] for n in raw if n in DIGESTS}
    provenance["build-run.json"]=SOURCES["ci-52058838005-attempt-1.json"]
    w=list(csv.DictReader(io.StringIO(raw["seattle-weather.csv"])))
    f=json.loads(raw["flights-2k.json"]);v=json.loads(raw["cars.json"])
    # Hidden holdout files are deterministic slices/reorderings of the
    # actual observations, never exposed as candidate prompts.
    wh=list(reversed(w[17::3]));fh=list(reversed(f[7::3]));vh=list(reversed(v[3::2]))
    q,v2=snapshot(public_dir,"ci-52216779367-attempt-2.json")
    hidden={"sealed-weather.csv":csv_rows(wh),"sealed-flights.json":json.dumps(fh),
            "sealed-flights.jsonl":"".join(json.dumps(x)+"\n" for x in fh),
            "sealed-vehicles.json":json.dumps(vh),"sealed-ci.json":q,
            "sealed-invalid.json":"{ this is invalid json"}
    examples={
     "w1":case(["weather","sealed-weather.csv","2012","5"],weather(wh,2012,"5")),
     "w2":case(["weather","sealed-weather.csv","2014","10.5"],weather(wh,2014,"10.5")),
     "wmonth":case(["weather","sealed-weather.csv","2015","0","11"],weather(wh,2015,"0",11)),
     "winvalid":case(["weather","sealed-weather.csv","2015","0","13"],invalid=True),
     "f1":case(["flights","sealed-flights.json","origin","LAX,SFO","30"],flights(fh,"origin",{"LAX","SFO"},30)),
     "f2":case(["flights","sealed-flights.json","destination","BOS,ORD","45"],flights(fh,"destination",{"BOS","ORD"},45)),
     "finvalid":case(["flights","sealed-flights.json","wrong","LAX","30"],invalid=True),
     "v1":case(["vehicles","sealed-vehicles.json","1973","1978","USA,Japan","mpg"],vehicles(vh,1973,1978,{"USA","Japan"},"mpg")),
     "v2":case(["vehicles","sealed-vehicles.json","1979","1982","Europe,Japan","both"],vehicles(vh,1979,1982,{"Europe","Japan"},"both")),
     "ci1":case(["ci","sealed-ci.json"],ci(v2)),
     "ci2":case(["ci","build-run.json"],ci(view)),
     "version":case(["version"],{"version":1}),
     "badjson":case(["flights","sealed-invalid.json","origin","LAX","30"],invalid=True),
     "jsonl":case(["flights","sealed-flights.jsonl","destination","LAX,BOS","25"],flights(fh,"destination",{"LAX","BOS"},25)),
     "min":case(["vehicles","sealed-vehicles.json","1970","1982","USA,Japan,Europe","both","30"],vehicles(vh,1970,1982,{"USA","Japan","Europe"},"both",30)),
     "ci1v2":case(["ci","sealed-ci.json"],ci(v2,True)),
     "ci2v2":case(["ci","build-run.json"],ci(view,True)),
     "unknown":case(["bogus"],invalid=True),
    }
    bundled=[examples["w2"],examples["f2"],examples["v2"]]
    hidden["sealed-bundle.json"]=json.dumps([x["argv"] for x in bundled])
    hidden["sealed-bad-bundle.json"]=json.dumps([examples["w2"]["argv"],["bogus"]])
    examples["bundle"]=case(["bundle","sealed-bundle.json"],{"results":[x["expected"] for x in bundled]})
    examples["badbundle"]=case(["bundle","sealed-bad-bundle.json"],invalid=True)
    stages=[]
    active=[]
    def stage(name,description,add=(),remove=(),documentation=False):
        for k in remove:active.remove(k)
        active.extend(add)
        stages.append({"id":name,"description":description,"checks":[examples[k] for k in active],
                       "documentation":documentation})
    stage("weather-cli","Create reportkit.py, a portable Python 3 CLI using only the standard library. "
          "Invocation: python3 reportkit.py weather INPUT YEAR MIN_RAIN. INPUT is CSV weather data with date/precipitation. "
          "Output exactly JSON object observations (all rows in calendar year), qualifying_days (precipitation >= MIN_RAIN mm), "
          "rain_tenths (integer sum of qualifying precipitation times ten). Use exact decimal arithmetic. Use generic input paths, not fixed outputs.",("w1","w2"))
    stage("weather-optional-month","Extend the weather command with an optional final MONTH (integer 1–12), filtering observations and qualification to this calendar month. Invalid month must exit nonzero. Preserve prior invocations.",("wmonth","winvalid"))
    stage("flight-direction","Extend same CLI: flights INPUT ENDPOINT AIRPORTS THRESHOLD. INPUT is JSON array, ENDPOINT strictly origin or destination, AIRPORTS comma-separated codes, THRESHOLD integer. Filter and group by the SAME named endpoint, not opposite. Return object airports array lexical by airport, only matching groups, each airport, records, delayed (delay >= threshold), early (delay <0), distance_sum. Invalid ENDPOINT exits nonzero.",("f1","f2","finvalid"))
    stage("vehicle-null-policy","Add vehicles INPUT LO_YEAR HI_YEAR ORIGINS REQUIRED (comma-separated origins; REQUIRED mpg, hp, or both). Filter inclusive years and origins, lexical group by Origin, records includes all group rows, eligible requires non-null requested fields (mpg= Miles_per_Gallon, hp=Horsepower); weight_sum is sum Weight_in_lbs only eligible. Output object origins array elements origin, records, eligible, weight_sum.",("v1","v2"))
    stage("ci-receipt-policy","Add ci INPUT for CI job snapshot object with jobs array. Output object success (count successful jobs), failures (lexically sorted names with failure conclusion), unassigned (lexically sorted cancelled job names with runner_assigned false and empty steps). Do not infer failed code from cancellation.",("ci1","ci2"))
    stage("bundle-in-one-process","Add bundle INPUT, a JSON manifest array of argument arrays, each an argv for an existing weather, flights, vehicles or ci command, without program name. Return object results array in manifest order with corresponding JSON objects. Implement dispatch in same process, no external shell or subprocess.",("bundle",))
    stage("explicit-cli-failure","Add version subcommand emitting exactly {\"version\":1}. Unknown commands and malformed JSON inputs must fail with nonzero exit code; no silent success. Preserve previous outputs.",("version","badjson","unknown"))
    stage("flight-json-lines","Flight command also accepts .jsonl files containing one JSON observation object per nonblank line; preserve JSON list support and exact same result semantics.",("jsonl",))
    stage("vehicle-minimum-group","Vehicles command may now take optional final MIN_RECORDS (nonnegative). Exclude groups having fewer than this many total records BEFORE eligibility filtering; defaults to zero.",("min",))
    stage("ci-failed-step-evidence","Change ci output contract: retain prior keys and add failed_steps, mapping each failed job name to its lexically sorted actual step names whose conclusion is failure, even if empty. Cancelled jobs do not contribute. This supersedes the old three-key CI schema only.",("ci1v2","ci2v2"),("ci1","ci2"))
    stage("consolidate-portable-tool","Consolidate the working tool into a readable maintainable implementation. You may factor modules while retaining reportkit.py as CLI entry point. Add README.md with commands, exact schemas/errors, source provenance and standard library-only setup. Preserve every previously accepted behavior.",documentation=True)
    stage("bundle-failure-boundary","Harden bundle: if any nested command is unknown or invalid, fail the entire invocation with a nonzero code. No successful partial results. Re-verify all commands, document the batch-error contract, and preserve existing output and generic input support.",("badbundle",),documentation=True)
    return raw,provenance,hidden,stages


def canonical_hash(value):
    import hashlib
    return hashlib.sha256(json.dumps(value,sort_keys=True,separators=(",",":"),ensure_ascii=False).encode()).hexdigest()


def probe_program(stage):
    """Only invocation parameters, never expected answers, enter sandbox.

    The candidate is run as a separate process, not within the verifier's
    Python interpreter. The operator compares canonical output digests
    outside the sandbox using the durable verifier receipt.
    """
    requests=[c["argv"] for c in stage["checks"]]
    return """import hashlib,json,pathlib,subprocess,sys
def pairs(values):
 d={}
 for k,v in values:
  assert k not in d,'duplicate output key'
  d[k]=v
 return d
requests="""+repr(requests)+"""
out=[]
for args in requests:
 try:
  proc=subprocess.run([sys.executable,'-B','-E','-s','reportkit.py',*args],capture_output=True,timeout=4,check=False)
  if len(proc.stdout)>1048576: raise ValueError('oversized CLI output')
  digest=None
  if proc.returncode==0:
   try:
    x=json.loads(proc.stdout,object_pairs_hook=pairs)
    digest=hashlib.sha256(json.dumps(x,sort_keys=True,separators=(',',':'),ensure_ascii=False).encode()).hexdigest()
   except (ValueError,UnicodeError,AssertionError):pass
  out.append({'rc':proc.returncode,'digest':digest})
 except (OSError,ValueError,subprocess.TimeoutExpired):
  out.append({'rc':None,'digest':None})
doc=None
if """+repr(stage["documentation"])+""":
 p=pathlib.Path('README.md')
 doc=False
 if p.is_file() and not p.is_symlink():
  s=p.read_text().lower()
  doc=len(s)>=350 and all(word in s for word in ('weather','flights','vehicles','ci','bundle','version'))
print(json.dumps({'checks':{'outputs':out,'documentation':doc}}))
"""
    

def score_probe(stage, receipt):
    checks=receipt.get("checks") if isinstance(receipt,dict) else None
    outputs=checks.get("outputs") if isinstance(checks,dict) else None
    total=len(stage["checks"])
    incomplete={"complete":False,"passed":False,"passed_checks":0,"total_checks":total}
    if not isinstance(outputs,list) or len(outputs)!=total:
        return incomplete
    results=[]
    for wanted,observed in zip(stage["checks"],outputs,strict=True):
        if not isinstance(observed,dict):
            return incomplete
        rc=observed.get("rc")
        # No observation, timeout, signal or non-integer receipt must not be
        # mistaken for a correct business rejection of malformed input.
        if type(rc) is not int or rc<0:
            return incomplete
        ok=(rc>0) if wanted["invalid"] else (rc==0 and observed.get("digest")==canonical_hash(wanted["expected"]))
        results.append(bool(ok))
    documentation=(not stage["documentation"] or checks.get("documentation") is True)
    return {"complete":True,"passed":all(results) and documentation,"passed_checks":sum(results),
            "total_checks":len(results),"failed_indices":[i for i,ok in enumerate(results) if not ok],
            "documentation":documentation}
