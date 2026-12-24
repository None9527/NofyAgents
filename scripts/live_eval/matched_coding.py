"""Operator-only matched topology qualification. Reference repairs never enter
the case profile. This measures a fixed selected package, not routing by task.
"""
from . import adaptive_coding as adaptive

# Explicit, independent maintenance problems. Each broken file differs from
# its reference in one faulty expression. A pair shares domain and size,
# not source, expected answers or task semantics.
def module(name, header, broken, corrected):
    return (name + ".py", header + "    " + broken + "\n",
            header + "    " + corrected + "\n")


def fixtures():
    return [
        ("train", "text", "disjoint", "catalog-labels",
         module("labels", "def labels(rows):\n", "return [s.lower() for s in rows if s]", "return [s.strip().lower() for s in rows if s.strip()]"),
         module("aliases", "def aliases(rows):\n", "return sorted(set(rows))", "return list(dict.fromkeys(rows))"),
         "labels trims and lowercases nonblank strings in input order; aliases deduplicates exact aliases in first occurrence order",
         ["labels([' A ',' ','b']) == ['a','b']", "labels([]) == []",
          "aliases(['z','a','z']) == ['z','a']", "aliases([]) == []"]),
        ("train", "text", "coupled", "catalog-search",
         module("terms", "def terms(text):\n", "return text.split(' ')", "return text.casefold().split()"),
         module("search", "from terms import terms\ndef search(query, titles):\n    wanted = terms(query)\n",
                "return [t for t in titles if any(k in terms(t) for k in wanted)]",
                "return [t for t in titles if wanted and all(k in terms(t) for k in wanted)]"),
         "terms casefolds and splits on arbitrary whitespace; search uses terms for query and titles, requires all query tokens, and returns no matches for an empty query",
         ["terms(' RED  blue\\t') == ['red','blue']", "terms(' ') == []",
          "search('red blue',['red','RED blue','blue']) == ['RED blue']", "search(' ',['red']) == []"]),
        ("train", "numeric", "disjoint", "sensor-stats",
         module("samples", "def bounded(values, lo, hi):\n", "return [max(lo,v) for v in values]", "return [min(hi,max(lo,v)) for v in values]"),
         module("deltas", "def deltas(values):\n", "return [b+a for a,b in zip(values,values[1:])]", "return [b-a for a,b in zip(values,values[1:])]"),
         "bounded clamps each sample to inclusive lo and hi; deltas returns consecutive signed differences, with no result for a singleton",
         ["bounded([-2,4,20],0,10) == [0,4,10]", "bounded([],0,10) == []",
          "deltas([7,4,6]) == [-3,2]", "deltas([8]) == []"]),
        ("train", "numeric", "coupled", "sensor-alerts",
         module("scaling", "def scale(raw, offset, gain):\n", "return raw*gain+offset", "return (raw+offset)*gain"),
         module("alarms", "from scaling import scale\ndef alarms(rows, offset, gain, threshold):\n",
                "return [name for name,v in rows if scale(v,offset,gain)>threshold]",
                "return [name for name,v in rows if scale(v,offset,gain)>=threshold]"),
         "scale adds calibration offset before multiplying by gain; alarms uses calibrated values and includes equality at the threshold, preserving source order",
         ["scale(3,-1,4) == 8", "scale(0,2,2) == 4",
          "alarms([('x',3),('y',4),('z',2)],-1,4,8) == ['x','y']", "alarms([],1,2,0) == []"]),
        ("guard", "records", "disjoint", "audit-index",
         module("epochs", "def latest(rows):\n    result = {}\n    for key, ts in rows:\n",
                "    result[key] = ts\n    return result",
                "    result[key] = max(ts,result.get(key,ts))\n    return result"),
         module("counts", "def counts(rows):\n    result = {}\n    for key, n in rows:\n",
                "    result[key] = n\n    return result",
                "    result[key] = result.get(key,0)+n\n    return result"),
         "latest keeps maximum timestamp per key; counts sums increments per key, including negatives, neither changes first appearance order",
         ["list(latest([('b',5),('a',3),('b',2)]).items()) == [('b',5),('a',3)]", "latest([]) == {}",
          "list(counts([('z',1),('a',4),('z',-1)]).items()) == [('z',0),('a',4)]", "counts([]) == {}"]),
        ("guard", "records", "coupled", "audit-retention",
         module("expiry", "def expiry(created, ttl):\n", "return created-ttl", "return created+ttl"),
         module("retention", "from expiry import expiry\ndef retained(rows, now):\n    out = []\n    for key,t,ttl in rows:\n",
                "    if expiry(t,ttl)>=now: out.append(key)\n    return out",
                "    if expiry(t,ttl)>now: out.append(key)\n    return out"),
         "expiry adds nonnegative TTL to creation time; retained uses expiry and keeps records strictly before their expiry at the given current time",
         ["expiry(10,3) == 13", "expiry(2,0) == 2",
          "retained([('a',1,4),('b',2,4),('c',2,1)],5) == ['b']", "retained([],10) == []"]),
        ("fresh", "routing", "coupled", "job-queues",
         module("priority", "def rank(urgency, age):\n", "return urgency-age", "return urgency+age"),
         module("queueing", "from priority import rank\ndef queue(rows):\n",
                "return [k for k,u,a in sorted(rows,key=lambda r:(rank(r[1],r[2]),r[0]))]",
                "return [k for k,u,a in sorted(rows,key=lambda r:(-rank(r[1],r[2]),r[0]))]"),
         "rank adds urgency and age; queue orders by decreasing rank then ascending key, returning keys without modifying input",
         ["rank(2,7) == 9", "rank(0,0) == 0",
          "queue([('b',2,3),('a',4,1),('z',1,0)]) == ['a','b','z']", "queue([]) == []"]),
    ]


def build_case(rsi, spec):
    split, pair, topology, cid, a, b, task, checks = spec
    # Named functions are imported explicitly from source, not reference.
    # Parse the function header so modules with a dependency import work too.
    import ast
    imports = []
    for name, source, _ in (a, b):
        fn = next(n.name for n in ast.parse(source).body if isinstance(n, ast.FunctionDef))
        imports.append(f"from {name[:-3]} import {fn}")
    tests = "import unittest\n" + "\n".join(imports) + "\nclass Contract(unittest.TestCase):\n"
    tests += "".join(f"    def test_{i}(self):\n        self.assertTrue({expr})\n" for i, expr in enumerate(checks))
    case = adaptive.multi_case(rsi, cid, {a[0]: a[1], b[0]: b[1]}, tests, task)
    case["tags"] = ["split:" + split, "pair:" + pair, "topology:" + topology]
    return case


def campaign(rsi, target, baseline):
    profile = adaptive.campaign(rsi, target, baseline)
    profile.update(id="matched-topology-coding", guard_before_activation=True,
                   cases=[build_case(rsi, s) for s in fixtures() if s[0] == "train"],
                   guard_cases=[build_case(rsi, s) for s in fixtures() if s[0] == "guard"])
    return profile


def standalone_case(rsi):
    return build_case(rsi, next(s for s in fixtures() if s[0] == "fresh"))


def summarize(archive, cases):
    """Never claim a saving from incomplete usage or unpaired business evidence."""
    result = {}
    for topology in ("disjoint", "coupled"):
        ids = [c["id"] for c in cases if "topology:" + topology in c["tags"]]
        if not ids:
            continue
        rows = {}
        for arm in ("baseline", "candidate"):
            selected = [archive.get(arm, {}).get(cid) for cid in ids]
            if not archive.get("business_complete") or not all(selected):
                rows[arm] = None
                continue
            usage = all(r.get("usage_evidence_complete") is True for r in selected)
            overlap = all(adaptive.overlap_valid(r) for r in selected)
            rows[arm] = {
                "passed": sum(r["passed"] for r in selected),
                "business_passed": sum(r["business_passed"] for r in selected),
                "cases": len(ids),
                "confirmed_tokens": sum(r["metrics"]["total_confirmed_tokens"] for r in selected) if usage else None,
                "case_wall_ms_sum": sum(r["metrics"]["wall_ms"] for r in selected),
                "tool_calls": sum(r["metrics"]["tool_calls"] for r in selected),
                "peak_completed_overlap": max(r["model_overlap_evidence"]["peak_completed_overlap"] for r in selected) if overlap else None,
            }
        result[topology] = {"case_ids": ids, **rows}
    return result
