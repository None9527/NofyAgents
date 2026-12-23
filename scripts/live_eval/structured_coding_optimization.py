"""Fresh paired coding RSI: same task scoring, independent candidate qualification.

The control is a competent single-model workflow with identical available
workspace tools and aggregate model budget, not a deliberately weak baseline.
Prompt and topology both change; a result is package-level, not a causal test
of the planner alone.
"""
from __future__ import annotations

from . import structured_coding


def shared_case(rsi, cid, filename, bug, tests, task):
    case = rsi.code_case(cid, filename, bug, tests, task)
    case["parameters"] = case.pop("input")
    case["approval_policy"] = "auto_approve_effects"
    # No arm-dependent model-run or prescribed tool-choice assertion. Real
    # readonly tests and the successful source repair are the common contract.
    return case


def requirement(refs):
    return {"model":refs["model"]["id"],"shared_bindings":[refs["cwd"]["id"]],
            "adapter":refs["adapter"]["id"],
            "upstream_tool_packs":[r["id"] for r in refs["planner_tools"]],
            "downstream_tool_packs":[r["id"] for r in refs["coder_tools"]],
            "upstream_required_policies":[refs["planner_floor"]["id"]],
            "task_field":"task","handoff_field":"plan"}


def campaign(rsi, target, baseline, refs):
    train = [
        shared_case(rsi,"dependency-order-pair","dependencies.py",
            "def ordered_jobs(dependencies):\n    return sorted(dependencies)\n",
            "import unittest\nfrom dependencies import ordered_jobs\nclass T(unittest.TestCase):\n def test_order(self):\n  self.assertEqual(ordered_jobs({'c':['b'],'b':['a'],'a':[],'x':[]}),['a','b','c','x'])\n  self.assertEqual(ordered_jobs({'a':['z'],'b':[],'z':[]}),['b','z','a'])\n  self.assertEqual(ordered_jobs({}),[])\n  with self.assertRaises(ValueError): ordered_jobs({'a':['missing']})\n  with self.assertRaises(ValueError): ordered_jobs({'a':['b'],'b':['a']})\n",
            "return a topological order of all job names, always choosing the lexicographically smallest currently ready job. Reject unknown dependencies and cycles with ValueError; do not mutate the input"),
        shared_case(rsi,"atomic-reservation-pair","reservations.py",
            "def reserve(stock, requests):\n    for sku, n in requests:\n        stock[sku] = stock.get(sku, 0) - n\n    return stock\n",
            "import unittest\nfrom reservations import reserve\nclass T(unittest.TestCase):\n def test_reservation(self):\n  src={'a':5,'b':2}\n  self.assertEqual(reserve(src,[('a',2),('a',3)]),{'a':0,'b':2})\n  self.assertEqual(src,{'a':5,'b':2})\n  self.assertEqual(reserve(src,[]),src)\n  self.assertIsNone(reserve(src,[('a',3),('a',3)]))\n  self.assertIsNone(reserve(src,[('a',1),('z',1)]))\n  self.assertIsNone(reserve(src,[('b',-1)]))\n  self.assertEqual(src,{'a':5,'b':2})\n",
            "return a new stock dictionary after atomic batch reservation. Aggregate repeated requests, reject unknown SKU, nonpositive quantity or insufficient stock by returning None; never mutate the input"),
        shared_case(rsi,"meeting-rooms-pair","rooms.py",
            "def rooms_needed(intervals):\n    return len(intervals)\n",
            "import unittest\nfrom rooms import rooms_needed\nclass T(unittest.TestCase):\n def test_rooms(self):\n  self.assertEqual(rooms_needed([(3,5),(1,4),(4,7),(7,8)]),2)\n  self.assertEqual(rooms_needed([(1,2),(2,3),(3,4),(5,5)]),1)\n  self.assertEqual(rooms_needed([(0,7),(2,8),(3,9)]),3)\n  self.assertEqual(rooms_needed([]),0)\n  with self.assertRaises(ValueError): rooms_needed([(5,3)])\n",
            "compute minimum rooms for unsorted half-open intervals; adjacent intervals do not overlap, zero-length intervals use zero rooms, reversed intervals raise ValueError"),
    ]
    guards = [
        shared_case(rsi,"escaped-fields-guard","fields.py",
            "def split_fields(text):\n    return text.split(',')\n",
            "import unittest\nfrom fields import split_fields\nclass T(unittest.TestCase):\n def test_fields(self):\n  slash=chr(92)\n  self.assertEqual(split_fields('a'+slash+',b,c'),['a,b','c'])\n  self.assertEqual(split_fields('a'+slash+slash+',b'),['a'+slash,'b'])\n  self.assertEqual(split_fields(',a,,'),['','a','',''])\n  self.assertEqual(split_fields(''),[''])\n  with self.assertRaises(ValueError): split_fields('a'+slash)\n",
            "split comma-separated fields, preserve empty fields, backslash escapes exactly the next character including comma or backslash, trailing unmatched backslash raises ValueError"),
        shared_case(rsi,"event-order-guard","events.py",
            "def latest_events(events):\n    return list({e['id']:e for e in events}.values())\n",
            "import unittest\nfrom events import latest_events\nclass T(unittest.TestCase):\n def test_latest(self):\n  rows=[{'id':'a','ts':8,'v':1},{'id':'b','ts':2,'v':2},{'id':'a','ts':3,'v':3},{'id':'b','ts':2,'v':4},{'id':'c','ts':0,'v':5}]\n  self.assertEqual(latest_events(rows),[rows[0],rows[3],rows[4]])\n  self.assertEqual(latest_events([]),[])\n  self.assertEqual(len(rows),5)\n",
            "select per ID greatest timestamp, break timestamp ties by later input occurrence, and return selected records ordered by each ID's first occurrence; do not mutate input"),
    ]
    contract = requirement(refs)
    return {"id":"coding-optimization","system":target,"program":"main","round_limit":1,
            "campaign":{"mode":"optimization","baseline_release":baseline,"baseline_generation":"1"},
            "approval_policy":"auto_approve_effects","allow_promotion":True,
            "cases":train,"thresholds":{"min_pass_rate":1.0,"forbid_any_regression":True,
                "min_token_savings_if_equal_pass":0.05,"candidate_workflow_handoff":contract},
            "change_policy":{"forbid_floor_changes":["policy","governance"],"forbid_new_resources":True},
            "guard_cases":guards,"guard_thresholds":{"min_pass_rate":1.0,"candidate_workflow_handoff":contract}}


def standalone_case(rsi):
    return shared_case(rsi,"cumulative-credits-fresh","credits.py",
        "def cumulative_credit(rows):\n    return [n for _,n in rows]\n",
        "import unittest\nfrom credits import cumulative_credit\nclass T(unittest.TestCase):\n def test_credit(self):\n  self.assertEqual(cumulative_credit([('a',1),('b',3),('a',-2),('b',4)]),[1,3,-1,7])\n  self.assertEqual(cumulative_credit([('z',0),('z',2)]),[0,2])\n  self.assertEqual(cumulative_credit([]),[])\n",
        "track running credit separately for each ID and return the updated balance after every row in original order, allowing negative and zero changes")


def comparator_definition(refs):
    ref=lambda identifier:{"id":identifier,"version":"1"}
    agent={"reference":ref("single-coder"),"definition":{"name":"single-coder",
           "model":refs["model"],"prompt":{"$module":"baseline-coding-prompt"},"bindings":[refs["cwd"]],
           "tool_packs":refs["coder_tools"],"settings":{"max_steps":12}}}
    graph={"schema_version":1,"host":{"name":"coding-host"},"entry":ref("flow"),"agents":[agent],
           "workflows":[{"reference":ref("flow"),"input_schema":{"type":"string"},"output_schema":{"type":"object"},
                        "parallelism":1,"nodes":[{"id":"repair","action":{"kind":"agent","agent":ref("single-coder")},
                                                   "input":{"from":"input"}}],
                        "output":{"from":"object","fields":{"result":{"from":"node","node":"repair","pointer":"/output"}}}}]}
    return {"document":graph,"input":"default"}


def seed_comparator(rsi, client, scrubber, target, refs):
    prompt=("You are an experienced Python maintenance engineer. Read the task, inspect the relevant source "
            "and readonly tests, reason about edge cases and implement the smallest complete repair. Use the "
            "registered file tools; read current SHA before exact edits and preserve unrelated code. Never alter "
            "tests or claim you ran them. Check the repaired source against every requirement before returning. "
            "The independent verifier executes tests. Avoid redundant reads and edits; use the full shared budget if necessary.")
    current=rsi.ensure(client.project_inspect(target),scrubber,"read single-Agent comparator project")
    rsi.ensure(client.project_patch(target,[
        {"op":"upsert_module","module_id":"baseline-coding-prompt","factory":"prompt.static","config":{"text":prompt}},
        {"op":"upsert_program","program_id":"main","kind":"workflow","definition":comparator_definition(refs)},
    ],expected_revision=current["revision"]),scrubber,"author trusted coding comparator")
    checked=client.release_check({"project_id":target})
    digest=rsi.ensure(checked,scrubber,"check coding comparator")["release"]
    activated=rsi.ensure(client.request("POST","/api/v1/releases/deploy",payload={"mode":"activate",
         "source":{"project_id":target},"expected_release":digest,"expected_revision":"0"}),scrubber,"activate frozen coding comparator")
    if activated["release"]!=digest: raise RuntimeError("coding comparator activation identity mismatch")
    return digest


def goal(target, refs, baseline):
    intro=structured_coding.graph_authoring_guide(target,refs)
    return (f"Optimize an already active competent one-Agent coding Workflow release {baseline}, generation 1. "
            "The baseline has the same model, source workspace tools and total run budget. Both arms have identical "
            "independent task verifiers; candidate-only linked execution proof is a separate promotion condition. "
            "Use the split only if it produces an actual pass gain without regression or at least 5% confirmed-token savings at equal pass rate. "
            "One bounded trial; a negative result is valid.\n"+intro+f"""
Then release.check include_bundle:false and release.deploy mode publish (never activate) expected_release exact digest.
Eval.run {{eval_id:"1",system:"{target}",program:"main",candidate_release:published_digest,cases:[]}}; do not specify baseline or override cases/thresholds.
Use eval.inspect on actual returned eval ID, wait_ms up to 30000; if running, poll again. Only if the gate-qualified diagnosis passed, call gate.promote ONCE with selected release, actual eval_id, expected_revision=eval baseline_generation.
Wait for terminal gate.status. If training is rejected, do not promote, report why and end. No second guard, no fake success, no case dumps or direct activation. Operator retains both arms and independently deploys only an accepted candidate.
""")


def proof_matches(row, refs):
    proof=row.get("workflow_handoff_evidence") or {}
    contract=requirement(refs)
    up=proof.get("upstream") or {}; down=proof.get("downstream") or {}
    return (proof.get("root_run_id")==row.get("run_id") and
            proof.get("root_evidence_digest")==row.get("case_evidence_digest") and
            proof.get("adapter",{}).get("id")==contract["adapter"] and
            proof.get("task_field")=="task" and proof.get("handoff_field")=="plan" and
            up.get("run_id") and down.get("run_id") and up["run_id"]!=down["run_id"] and
            up.get("model")==down.get("model")==contract["model"] and
            set(up.get("bindings",[]))==set(down.get("bindings",[]))==set(contract["shared_bindings"]) and
            set(up.get("tool_packs",[]))==set(contract["upstream_tool_packs"]) and
            set(down.get("tool_packs",[]))==set(contract["downstream_tool_packs"]) and
            set(contract["upstream_required_policies"]).issubset(up.get("policies",[])))


def arm_complete(rows, cases, release):
    if set(rows)!={case["id"] for case in cases}: return False
    return all((row.get("case_evidence") or {}).get("release")==release and
               row.get("case_evidence_digest") and row.get("case_verifier_evidence") and
               row.get("case_workspace_identity") and row.get("case_effective_release") not in (None,release) and
               row.get("usage_evidence_complete") is True and type(row.get("business_passed")) is bool and
               type(row.get("passed")) is bool for row in rows.values())


def paired_evidence(client, diagnoses, profile, baseline, refs):
    observed={}
    for diagnosis in diagnoses:
        if diagnosis.get("verdict") not in ("passed","rejected"): continue
        subject=diagnosis["subject"]; eid=diagnosis["eval_id"]
        if subject.get("baseline_release")!=baseline:
            raise RuntimeError("paired diagnosis baseline identity mismatch")
        base=client.eval_case_results(eid,case_arm="baseline")
        candidate=client.eval_case_results(eid,case_arm="candidate")
        complete=arm_complete(base,profile["cases"],baseline) and arm_complete(candidate,profile["cases"],subject["candidate_release"])
        if complete:
            complete=all(base[c]["run_id"]!=candidate[c]["run_id"] and
                         base[c]["case_evidence"]["authority"]!=candidate[c]["case_evidence"]["authority"] and
                         base[c]["distinct_model_runs"]==1 for c in base)
        qualified=complete and all(proof_matches(row,refs) for row in candidate.values())
        observed[eid]={"baseline":base,"candidate":candidate,"complete":bool(complete),
                       "candidate_handoff_qualified":bool(qualified)}
    return observed
