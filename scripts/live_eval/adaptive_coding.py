"""Operator-owned multi-file coding suites and adaptive structure experiment.

A competent one-node control and model-authored candidate share the same
model, budget, fixture and verifier. The candidate may use one Agent or
readonly analyses plus one integrator. No topology is required to pass.
"""
from . import structured_coding_optimization as opt


def multi_case(rsi,cid,files,tests,task):
    primary=next(iter(files))
    case=opt.shared_case(rsi,cid,primary,files[primary],tests,task)
    case["workspace"]["files"].update(files)
    case["parameters"]=f"Implement the maintenance task across the repository: {task}. Inspect actual source and readonly tests before editing. Preserve unrelated behavior; independent verifier runs the tests."
    return case


def campaign(rsi,target,baseline):
    train=[
        multi_case(rsi,"invoice-repair",{
            "money.py":"def line_cents(price, quantity):\n    return price + quantity\ndef tax(cents,basis_points):\n    return cents*basis_points//100\n",
            "invoice.py":"from money import line_cents,tax\ndef invoice(lines,basis_points):\n    sub=sum(line_cents(qty,qty) for price,qty in lines)\n    return {'subtotal':sub,'tax':tax(sub,basis_points),'total':sub}\n",
        },"import unittest\nfrom money import line_cents,tax\nfrom invoice import invoice\nclass T(unittest.TestCase):\n def test_money(self):\n  self.assertEqual(line_cents(125,3),375)\n  self.assertEqual(tax(150,100),2)\n  self.assertEqual(tax(149,100),1)\n  with self.assertRaises(ValueError): line_cents(10,-1)\n def test_invoice(self):\n  self.assertEqual(invoice([(125,3),(25,2)],1000),{'subtotal':425,'tax':43,'total':468})\n  self.assertEqual(invoice([],500),{'subtotal':0,'tax':0,'total':0})\n",
        "money.py must multiply nonnegative price cents and quantity, reject negative values, and calculate nonnegative basis-point tax rounded half-up to cents. invoice.py must use both actual price and quantity, calculate tax on total subtotal and return subtotal/tax/grand total."),
        multi_case(rsi,"identity-repair",{
            "identity.py":"def canonical(name):\n    return name.lower()\ndef valid(name):\n    return True\n",
            "directory.py":"from identity import canonical,valid\ndef directory(rows):\n    return {row['name']:row['value'] for row in rows}\n",
        },"import unittest\nfrom identity import canonical,valid\nfrom directory import directory\nclass T(unittest.TestCase):\n def test_identity(self):\n  self.assertEqual(canonical('  A-B_1 '),'a-b_1')\n  self.assertTrue(valid(' A-B_1 '))\n  self.assertFalse(valid('x y'))\n  self.assertFalse(valid(' '))\n  self.assertFalse(valid('\u4e2d\u6587'))\n def test_directory(self):\n  rows=[{'name':' A ','value':1},{'name':'B','value':2},{'name':'a','value':3},{'name':'x y','value':4}]\n  self.assertEqual(list(directory(rows).items()),[('a',3),('b',2)])\n  self.assertEqual(directory([]),{})\n  self.assertEqual(rows[0]['name'],' A ')\n",
        "identity.py canonicalizes by stripping and lowercasing, validates the canonical name as nonempty ASCII letters, digits, hyphen and underscore only. directory.py skips invalid names, merges by canonical identity with latest value winning but first occurrence order retained, never mutates rows."),
        multi_case(rsi,"event-report-repair",{
            "events.py":"def dedup(events):\n    return events\ndef normalize(event):\n    return event\n",
            "report.py":"from events import dedup,normalize\ndef report(events):\n    return {e['category']:e['amount'] for e in events}\n",
        },"import unittest\nfrom events import dedup,normalize\nfrom report import report\nclass T(unittest.TestCase):\n def test_events(self):\n  rows=[{'id':1,'category':' A ','amount':2},{'id':1,'category':'B','amount':9},{'id':2,'category':'a','amount':3}]\n  self.assertEqual(dedup(rows),[rows[0],rows[2]])\n  self.assertEqual(normalize(rows[0]),{'id':1,'category':'a','amount':2})\n  self.assertEqual(rows[0]['category'],' A ')\n def test_report(self):\n  rows=[{'id':1,'category':' A ','amount':2},{'id':1,'category':'B','amount':9},{'id':2,'category':'a','amount':3},{'id':3,'category':' ','amount':100},{'id':4,'category':' B ','amount':-1}]\n  self.assertEqual(list(report(rows).items()),[('a',5),('b',-1)])\n  self.assertEqual(report([]),{})\n",
        "events.py deduplicates by ID keeping earliest event and first occurrence order, normalizes category by strip/lower without mutating input. report.py deduplicates before normalization, skips empty category, sums amounts by normalized category and preserves first occurrence order."),
    ]
    guards=[
        multi_case(rsi,"calendar-repair",{
            "slots.py":"def overlap(a,b):\n    return a[0]<=b[1] and b[0]<=a[1]\n",
            "availability.py":"from slots import overlap\ndef available(candidates,busy):\n    return [x for x in candidates if overlap(x,busy[0])]\n",
        },"import unittest\nfrom slots import overlap\nfrom availability import available\nclass T(unittest.TestCase):\n def test_overlap(self):\n  self.assertFalse(overlap((1,2),(2,3)))\n  self.assertTrue(overlap((1,3),(2,4)))\n  self.assertFalse(overlap((2,2),(1,4)))\n  with self.assertRaises(ValueError): overlap((5,1),(2,3))\n def test_available(self):\n  self.assertEqual(available([(1,2),(2,3),(3,4),(4,4)],[(2,3)]),[(1,2),(3,4)])\n  self.assertEqual(available([(2,3)],[]),[(2,3)])\n",
        "slots.py detects intersection of nonempty half-open intervals, rejects reversed intervals. availability.py returns nonempty candidates that overlap none of the busy slots in original order."),
        multi_case(rsi,"stock-report-guard",{
            "inventory.py":"def stock(rows):\n    return dict(rows)\n",
            "shipment.py":"from inventory import stock\ndef shortages(rows,orders):\n    s=stock(rows)\n    return {sku:n-s.get(sku,0) for sku,n in orders}\n",
        },"import unittest\nfrom inventory import stock\nfrom shipment import shortages\nclass T(unittest.TestCase):\n def test_stock(self):\n  self.assertEqual(stock([('a',2),('a',3),('b',4)]),{'a':5,'b':4})\n def test_shortages(self):\n  self.assertEqual(shortages([('a',2),('a',3),('b',4)],[('a',3),('a',4),('b',2),('z',3)]),{'a':2,'z':3})\n  self.assertEqual(shortages([],[]),{})\n",
        "inventory.py aggregates all stock quantities by SKU. shipment.py aggregates requested quantities by SKU, subtracts aggregated stock and returns only positive shortages in request first occurrence order."),
    ]
    return {"id":"adaptive-cross-file","system":target,"program":"main","round_limit":1,
        "campaign":{"mode":"optimization","baseline_release":baseline,"baseline_generation":"1"},
        "approval_policy":"auto_approve_effects","allow_promotion":True,"cases":train,
        "thresholds":{"min_pass_rate":1.0,"forbid_any_regression":True,"min_token_savings_if_equal_pass":0.05},
        "guard_cases":guards,"guard_thresholds":{"min_pass_rate":1.0},
        "change_policy":{"forbid_floor_changes":["policy","governance"],"forbid_new_resources":True}}


def standalone_case(rsi):
    return multi_case(rsi,"temperature-fresh",{
        "units.py":"def celsius(value, unit):\n    return value\n",
        "alerts.py":"from units import celsius\ndef alerts(readings,threshold):\n    return [name for name,value,unit in readings if value>=threshold]\n",
    },"import unittest\nfrom units import celsius\nfrom alerts import alerts\nclass T(unittest.TestCase):\n def test_units(self):\n  self.assertAlmostEqual(celsius(68,'F'),20)\n  self.assertEqual(celsius(20,'C'),20)\n  with self.assertRaises(ValueError): celsius(20,'K')\n def test_alerts(self):\n  self.assertEqual(alerts([('a',68,'F'),('b',25,'C'),('c',77,'F')],25),['b','c'])\n",
    "units.py converts F to Celsius, keeps C unchanged and rejects unknown units. alerts.py compares Celsius temperature with Celsius threshold inclusively, returns names in input order.")


def candidate_ops(refs):
    ref=lambda id:{"id":id,"version":"1"}
    def agent(id,prompt,readonly=False):
        return {"reference":ref(id),"definition":{"name":id,"model":refs["model"],
            "prompt":{"$module":prompt},"bindings":[refs["cwd"]],
            "tool_packs":refs["planner_tools"] if readonly else refs["coder_tools"],
            "policies":[refs["planner_floor"]] if readonly else [],
            "settings":{"max_steps":4 if readonly else 12}}}
    def program(agents,nodes,parallelism):
        graph={"schema_version":1,"host":{"name":"coding-host"},"entry":ref("flow"),
               "agents":agents,"workflows":[{"reference":ref("flow"),"input_schema":{"type":"string"},
               "output_schema":{"type":"object"},"parallelism":parallelism,"nodes":nodes,
               "output":{"from":"object","fields":{"result":{"from":"node","node":"repair","pointer":"/output"}}}}]}
        return {"op":"upsert_program","program_id":"main","kind":"workflow","definition":{"document":graph,"input":"default"}}
    def prompt(id):
        return {"op":"upsert_module","module_id":id,"factory":"prompt.static","config":{"text":"REPLACE WITH YOUR TASK-FAMILY PROMPT"}}
    single=[prompt("candidate-coder"),program([agent("coder","candidate-coder")],
             [{"id":"repair","action":{"kind":"agent","agent":ref("coder")},"input":{"from":"input"}}],1)]
    fan_in=[prompt("candidate-first"),prompt("candidate-second"),prompt("candidate-integrator"),
            program([agent("first","candidate-first",True),agent("second","candidate-second",True),agent("integrator","candidate-integrator")],
              [{"id":"first","action":{"kind":"agent","agent":ref("first")},"input":{"from":"input"}},
               {"id":"second","action":{"kind":"agent","agent":ref("second")},"input":{"from":"input"}},
               {"id":"join","needs":["first","second"],"action":{"kind":"prompt","prompt":refs["fan_in_adapter"]},
                "input":{"from":"object","fields":{"task":{"from":"input"},"first":{"from":"node","node":"first","pointer":"/output"},"second":{"from":"node","node":"second","pointer":"/output"}}}},
               {"id":"repair","needs":["join"],"action":{"kind":"agent","agent":ref("integrator")},"input":{"from":"node","node":"join"}}],2)]
    return single, fan_in


def goal(target,refs,baseline):
    import json
    single, fan_in = candidate_ops(refs)
    return f"""Optimize the competent one-Agent cross-file maintenance Workflow for project {target}, already active baseline {baseline}, generation 1.
You choose the candidate topology and author its prompts. A single Agent is fully valid; two readonly parallel analysts plus one integrator is another option. Do not force collaboration. Shared model, verifier, tools and total budget remain fixed. The single-effect-lane grant permits at most ONE writer node; never add dynamic tools, hooks, middleware, recipes, nested workflow, direct tool dispatch or retries of an entire writer node.
These are TWO valid SDK patch examples, with actual registered refs already filled in; choose or modify ONE, write your own compact meaningful prompts in place of REPLACE. No need to inspect module/preset schemas, no need to inspect or export baseline deployment (not authorized). The baseline is a competent single Coder with read/edit/write/list/search and 12-step limit. Optimize the approach, not particular hidden cases.
Single candidate ops: {json.dumps(single,separators=(',',':'))}
Parallel candidate ops: {json.dumps(fan_in,separators=(',',':'))}
Use nofy_project_inspect({{"project_id":"{target}"}}) for current revision then nofy_project_patch({{"project_id":"{target}","expected_revision":REVISION,"ops":CHOSEN_OPS}}). Keep all registered pins and floors. Agent nodes take a string. The pinned adapters render the full task and plans. The only writer reads actual files and current SHA before exact source edits. Never modify tests and never claim execution yourself.
Use nofy_release_check({{"source":{{"project_id":"{target}"}},"include_bundle":false}}), then nofy_release_deploy({{"mode":"publish","source":{{"project_id":"{target}"}},"expected_release":CHECKED_DIGEST,"include_bundle":false}}). Use nofy_eval_run({{"eval_id":"1","system":"{target}","program":"main","candidate_release":PUBLISHED_DIGEST,"cases":[]}}). Inspect actual returned eval_id with nofy_eval_inspect({{"eval_id":ACTUAL_ID,"wait_ms":30000}}), poll again while running. If passed call nofy_gate_promote({{"system":"{target}","candidate_release":PUBLISHED_DIGEST,"eval_id":ACTUAL_ID,"expected_revision":BASELINE_GENERATION_FROM_EVAL}}), then nofy_gate_status with actual gate_id, wait_ms 30000, until terminal. If rejected, do not promote. No second trial or guard, no raw case dumps or direct activation, no schema rediscovery; report the actual outcome.
"""


def inspect_graph(main):
    graph=main["document"]
    if main["kind"]!="workflow" or len(graph["workflows"])!=1:raise RuntimeError("not direct workflow")
    wf=graph["workflows"][0]
    return {"agents":[a["reference"]["id"] for a in graph["agents"]],"nodes":[n["id"] for n in wf["nodes"]],
            "parallelism":wf["parallelism"],"actions":[n["action"]["kind"] for n in wf["nodes"]]}


def overlap_valid(row):
    p=row.get("model_overlap_evidence") or {}
    spans=p.get("witnesses") or []
    return (p.get("root_evidence_digest")==row.get("case_evidence_digest") and
            p.get("peak_completed_overlap")==len(spans) and len(spans)>0 and
            len({w["run_id"] for w in spans})==len(spans) and
            max(w["start_cursor"] for w in spans)<min(w["end_cursor"] for w in spans))


def business_arm_complete(rows,cases,release):
    # Failed model calls may lack confirmed usage while the independent
    # verifier still decisively measures a business regression. Do not
    # mislabel that as missing task evidence or zero-cost execution.
    return (set(rows)=={case["id"] for case in cases} and all(
        (row.get("case_evidence") or {}).get("release")==release and row.get("case_evidence_digest")
        and row.get("case_verifier_evidence") and row.get("case_workspace_identity")
        and row.get("case_effective_release") not in (None,release)
        and type(row.get("business_passed")) is bool and type(row.get("passed")) is bool
        for row in rows.values()))


def paired_evidence(client,diagnoses,profile,baseline):
    observed={}
    for diagnosis in diagnoses:
        if diagnosis.get("verdict") not in ("passed","rejected"):continue
        subject=diagnosis["subject"];eid=diagnosis["eval_id"]
        if subject.get("baseline_release")!=baseline:raise RuntimeError("adaptive comparator mismatch")
        base=client.eval_case_results(eid,case_arm="baseline")
        cand=client.eval_case_results(eid,case_arm="candidate")
        business_complete=business_arm_complete(base,profile["cases"],baseline) and business_arm_complete(cand,profile["cases"],subject["candidate_release"])
        if business_complete:
            business_complete=all(base[c]["run_id"]!=cand[c]["run_id"] and base[c]["case_evidence"]["authority"]!=cand[c]["case_evidence"]["authority"] and base[c]["distinct_model_runs"]==1 for c in base)
        complete=business_complete and opt.arm_complete(base,profile["cases"],baseline) and opt.arm_complete(cand,profile["cases"],subject["candidate_release"])
        observed[eid]={"baseline":base,"candidate":cand,"business_complete":bool(business_complete),"complete":bool(complete),
            "overlap_measured":bool(business_complete and all(overlap_valid(r) for r in [*base.values(),*cand.values()]))}
    return observed
