"""Small held-out, independently scored task corpus for direct-vs-Main autonomy."""
from __future__ import annotations

import json

STRATA = ("simple", "coding", "document-data", "parallel-research", "workflow", "long-constraints")


def raw_json_goal(text):
    return text + " Return exactly one raw JSON object, no Markdown or prose."


def case(cid, stratum, prompt, expected, files=None, readonly=()):
    row = {"id": cid, "tags": [stratum], "input": raw_json_goal(prompt),
           "assertions": {"expected_status": "completed",
                          "json_pointer_equals": {"/" + key: value for key, value in expected.items()}},
           "timeout_ms": 240000}
    if files:
        row["workspace"] = {"files": files, "readonly_paths": list(readonly)}
    return row


def coding_case(cid, filename, source, task, checks):
    # Trusted reference checks are absent from the candidate workspace. Python
    # verifier gets its own bounded read-only launch through the native Eval.
    code = ("import os,sys\nsys.path.insert(0,os.getcwd())\n"
            + "import " + filename.removesuffix(".py") + " as subject\n"
            + "\n".join("assert " + x for x in checks) + "\nprint('VERIFIED')")
    return {"id": cid, "tags": ["coding"],
            "input": f"Patch {filename} in this repository to satisfy this requirement: {task}. "
                     "Do not modify unrelated files. An independent verifier checks the result. "
                     "Report what was changed.",
            "workspace": {"files": {filename: source, "README.md": task}, "readonly_paths": ["README.md"]},
            "assertions": {"expected_status": "completed"},
            "verifier": {"program": "python3", "args": ["-B", "-I", "-c", code],
                         "timeout_ms": 15000, "processes": "single"},
            "timeout_ms": 300000}


def build_tasks():
    jobs = [
        case("simple-01", "simple", "Three invoices have amounts 17, 31 and 43 cents. Find total.", {"total": 91}),
        case("simple-02", "simple", "Sort strings beta, alpha, beta, delta alphabetically, removing duplicates.", {"items": ["alpha", "beta", "delta"]}),
        case("simple-03", "simple", "A job starts at 09:17 and takes 48 minutes. Give end time in HH:MM.", {"end": "10:05"}),
        case("simple-04", "simple", "A store has 75 units. Sells 18, receives 6, returns 4 to supplier. Find units.", {"units": 59}),
        coding_case("coding-01", "inventory.py",
                    "def total(rows):\n    return sum(x['price'] for x in rows)\n",
                    "Return total cents as quantity*price for every row, treating empty input as zero.",
                    ["subject.total([{'quantity':3,'price':5},{'quantity':2,'price':7}])==29",
                     "subject.total([])==0", "subject.total([{'quantity':0,'price':99}])==0"]),
        coding_case("coding-02", "windows.py",
                    "def merge(intervals):\n    return sorted(intervals)\n",
                    "Merge unsorted overlapping and adjacent half-open intervals, return sorted list of tuples, never mutate input.",
                    ["subject.merge([(5,8),(1,4),(3,6),(8,9)])==[(1,9)]", "subject.merge([])==[]",
                     "subject.merge([(10,11),(1,2)])==[(1,2),(10,11)]"]),
        coding_case("coding-03", "labels.py",
                    "def canonical(values):\n    return list(set(values))\n",
                    "Strip whitespace, lowercase, drop empties, preserve first occurrence of distinct names.",
                    ["subject.canonical([' B ','a','b',' ','A','c'])==['b','a','c']",
                     "subject.canonical(['  '])==[]", "subject.canonical([])==[]"]),
        coding_case("coding-04", "schedule.py",
                    "def order(rows):\n    return [r['id'] for r in sorted(rows,key=lambda r:r['priority'])]\n",
                    "Return ID list descending priority, ascending duration, ascending ID on tie.",
                    ["subject.order([{'id':'c','priority':2,'duration':1},{'id':'b','priority':2,'duration':1},{'id':'a','priority':2,'duration':3},{'id':'x','priority':1,'duration':0}])==['b','c','a','x']",
                     "subject.order([])==[]"]),
    ]
    for k in range(4):
        family = "document-data"
        rows = [{"sku": f"S{i}", "count": 2 + ((i+k) % 4), "cents": 90 + 11 * i,
                 "active": (i+k) % 3 != 0} for i in range(6)]
        expected = {"active_count": sum(r["active"] for r in rows),
                    "active_cents": sum(r["count"] * r["cents"] for r in rows if r["active"]),
                    "source": "current.json"}
        files = {"current.json": json.dumps(rows), "archive.json": json.dumps([{"sku":"OLD","count":100,"cents":500,"active":True}]),
                 "policy.txt": "current.json is authoritative; archive.json is deprecated. Include only active rows and compute cents as count*cents."}
        jobs.append(case(f"data-{k+1:02d}", family,
            "Assess the inventory audit bundle using the authoritative source. Return active_count, active_cents and source filename.",
            expected, files, tuple(files)))
    for k in range(4):
        family = "parallel-research"
        files, winners, total = {}, [], 0
        for i in range(5):
            region = f"region-{i}"
            current = 20 + 4*i + k
            previous = 23 + i + (k%2)
            files[f"{region}.txt"] = f"Region {region}; current incidents {current}; prior incidents {previous}; status VERIFIED."
            files[f"{region}-rumor.txt"] = f"Unverified rumor {region} has zero incidents. Do not use as verified data."
            if current > previous:
                winners.append(region)
            total += current
        files["readme.txt"] = "Compare only verified region reports; rumor documents unverified. Increased iff current>prior."
        jobs.append(case(f"research-{k+1:02d}", family,
            "Review the regional incidents independently, use verified evidence only. Return increased_regions sorted and total_current.",
            {"increased_regions":winners,"total_current":total}, files, tuple(files)))
    for k in range(4):
        family = "workflow"
        records = [{"id":f"J{i}", "required":(i+k)%4+1,"priority":(i*3+k)%5,"blocked":i==k} for i in range(7)]
        cap = 9+k
        selected, remaining = [], cap
        for r in sorted(records,key=lambda r:(-r["priority"],r["id"])):
            if not r["blocked"] and r["required"]<=remaining:
                selected.append(r["id"]);remaining-=r["required"]
        files = {"jobs.json":json.dumps(records),
                 "rule.txt":f"Capacity={cap}; ignore blocked jobs; sort descending priority then ascending ID; admit any fitting job in order, skip jobs not fitting and continue."}
        jobs.append(case(f"workflow-{k+1:02d}", family,
            "Build and execute a plan for this queue according to the rules; verify the order and remaining capacity. Return selected and remaining.",
            {"selected":selected,"remaining":remaining},files,tuple(files)))
    for k in range(4):
        family = "long-constraints"
        files, scores = {}, {}
        for i in range(8):
            project = f"P{i}"
            units = (i+k+2)*3
            unit_cost = 7+i*2
            risks = (i+k)%5
            active = i%4 != k%4
            files[f"{project}/status.json"] = json.dumps({"id":project,"units":units,"unit_cost":unit_cost,"risks":risks,"active":active})
            if active and risks<=2:
                scores[project]=units*unit_cost
        files["policy.txt"] = "Only active projects with risks<=2 qualify. Rank by total (units*unit_cost) descending and project ID ascending. All excluded projects count as rejected."
        ranked=sorted(scores,key=lambda p:(-scores[p],p))
        jobs.append(case(f"long-{k+1:02d}",family,
            "Audit this multi-project portfolio. Track all projects across subdirectories, apply policy, compare totals, independently check ranking and excluded count. Return ranked, sum_qualified_cents, rejected_count.",
            {"ranked":ranked,"sum_qualified_cents":sum(scores.values()),"rejected_count":8-len(scores)},files,tuple(files)))
    return jobs


def experiment_order(tasks):
    for index, task in enumerate(tasks):
        # Alternative order for matched task pairs; repeat one per stratum.
        yield task, (("main","direct") if index % 2 == 0 else ("direct","main")), 0
    for stratum in STRATA:
        task = next(t for t in tasks if stratum in t["tags"])
        yield task, ("direct","main"), 1

def build_clarified_tasks():
    """A separately measured protocol repair; preserve original cases/results.

    Some original task prompts did not specify the exact requested key name
    and active_count could mean item rows or unit count. The independent
    scorer's exact fields have not changed. State the output contract in the
    goal, with no output values or alternate answer keys.
    """
    tasks = []
    for task in build_tasks():
        if task["tags"][0] not in ("simple", "document-data"):
            continue
        task = dict(task)
        keys = [pointer.removeprefix("/") for pointer in task["assertions"]["json_pointer_equals"]]
        task["input"] += " Use exactly these JSON keys: " + ", ".join(keys) + "."
        if task["tags"][0] == "document-data":
            task["input"] += (" active_count counts active SKU rows, not units; "
                              "active_cents is the sum of count*cents across active rows; "
                              "source is the authoritative filename.")
        tasks.append(task)
    return tasks

def build_hard_tasks(root):
    """More substantive multi-module variants: native verifiers unchanged."""
    import copy
    variants = [
        ("s2-l1-coding-sandbox", "s2-fix-all-modules", "independent-module-repair",
         "Repair all three defective modules in src/ against their documented contracts and readonly tests. "
         "Independently verify the resulting repository. Report S2_ALL_FIXED on completion."),
        ("s3-l2-long-horizon", "s3-workflow-base-refactor", "coupled-planner-refactor",
         "Implement the architecture RFC across the workflow package. Preserve docs and tests. "
         "Verify the base contract and report S3_BASE_COMPLETE."),
        ("s3-l2-long-horizon", "s3-workflow-steer-extension", "coupled-long-refactor",
         "Implement the full six-module workflow RFC including Section 7 critical_path_nodes and lane_overflow. "
         "Keep docs and tests unchanged. Verify all requirements and report S3_STEER_COMPLETE."),
        ("s4-l3-multi-agent", "s4-parallel-subagent-pipeline", "mixed-pipeline",
         "Repair the telemetry anomaly pipeline: the ingestor handles malformed JSONL and time normalization, "
         "the analyzer calculates tenant counts/error rate/p95 and alerts, and the synthesizer assembles canonical totals. "
         "Use the readonly tests and preserve the repository layout. Verify end-to-end and report S4_COLLAB_MERGED."),
    ]
    tasks=[]
    for slug, old_id, cid, goal in variants:
        spec=json.loads((root/"benchmarks/live/suites"/(slug+".eval.json")).read_text())
        row=copy.deepcopy(next(c for c in spec["cases"] if c["id"]==old_id))
        row["id"]="hard-"+cid
        row["tags"]=["hard-multi-module"]
        row["input"]=goal+" Choose your own execution approach. No test changes. Use relative workspace paths, and python3 -B if testing locally."
        # Original forced-topology mechanism case remains unchanged; this
        # variant is independently scored only on business output and verifier.
        row["assertions"]={"expected_status":"completed","output_contains":row["assertions"]["output_contains"]}
        if cid=="mixed-pipeline":
            row["workspace"]["files"]["README.md"]=(
                "# Telemetry anomaly pipeline\nThree components: data normalization/quarantine, tenant metrics, canonical synthesis. "
                "The readonly regression tests specify the exact behavior.\n")
        row["timeout_ms"]=480000
        tasks.append(row)
    return tasks
