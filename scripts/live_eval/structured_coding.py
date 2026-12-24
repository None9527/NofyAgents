"""Operator-owned structured code-formation fixture and exact role evidence.

The live builder authors the final graph and specialist prompts. This library
registers only immutable capabilities and the task-to-plan adapter; business
cases are independently verified, never part of the optimizer's source.
"""
from __future__ import annotations

import hashlib
import json
from pathlib import Path

READ_TOOLS = ("read_file", "list_files", "search_files")
WRITE_TOOLS = ("edit_file", "write_file")
ADAPTER_ID = "task-plan-adapter"
PLANNER_FLOOR_ID = "planner-floor"


def coding_case(rsi, cid, filename, bug, tests, task):
    case = rsi.code_case(cid, filename, bug, tests, task)
    # Agent programs take text; the workflow root takes typed parameters.
    case["parameters"] = case.pop("input")
    case["approval_policy"] = "auto_approve_effects"
    case["assertions"].update(min_distinct_model_runs=2, require_tool_calls=["read_file", "edit_file"])
    return case


def campaign(rsi, target):
    train = [
        coding_case(rsi, "duration-train", "duration.py",
            "def format_duration(seconds):\n    return f'{seconds//60}:{seconds%60}'\n",
            "import unittest\nfrom duration import format_duration\nclass T(unittest.TestCase):\n def test_format(self):\n  self.assertEqual(format_duration(0),'0:00:00')\n  self.assertEqual(format_duration(59),'0:00:59')\n  self.assertEqual(format_duration(3661),'1:01:01')\n  self.assertEqual(format_duration(36000),'10:00:00')\n  with self.assertRaises(ValueError): format_duration(-1)\n",
            "format nonnegative integer seconds as H:MM:SS, unpadded hours, padded minutes and seconds; reject negative inputs with ValueError"),
        coding_case(rsi, "inventory-train", "inventory.py",
            "def merge_inventory(rows):\n    return dict(rows)\n",
            "import unittest\nfrom inventory import merge_inventory\nclass T(unittest.TestCase):\n def test_merge(self):\n  self.assertEqual(list(merge_inventory([(' A ',2),('b',3),('a',4),('',10),('B',-3),(' c ',1)]).items()),[('a',6),('c',1)])\n  self.assertEqual(list(merge_inventory([('z',1),('a',2),('Z',3)]).items()),[('z',4),('a',2)])\n",
            "trim and lowercase SKU names, skip empty names, sum quantities per SKU, discard only final zero totals, and return a dict in first-occurrence order"),
    ]
    guards = [
        coding_case(rsi, "pagination-heldout", "pagination.py",
            "def page_count(total, page_size):\n    return total // page_size\n",
            "import unittest\nfrom pagination import page_count\nclass T(unittest.TestCase):\n def test_count(self):\n  self.assertEqual(page_count(0,10),0)\n  self.assertEqual(page_count(1,10),1)\n  self.assertEqual(page_count(20,10),2)\n  self.assertEqual(page_count(21,10),3)\n  with self.assertRaises(ValueError): page_count(-1,10)\n  with self.assertRaises(ValueError): page_count(9,0)\n",
            "return the integer number of pages needed, round up, reject negative total and nonpositive page_size with ValueError"),
        coding_case(rsi, "windows-heldout", "windows.py",
            "def rolling_sum(values,k):\n    return [sum(values[i:i+k]) for i in range(0,len(values),k)]\n",
            "import unittest\nfrom windows import rolling_sum\nclass T(unittest.TestCase):\n def test_windows(self):\n  self.assertEqual(rolling_sum([1,2,3,4],2),[3,5,7])\n  self.assertEqual(rolling_sum([4,-1,2],1),[4,-1,2])\n  self.assertEqual(rolling_sum([1,2],3),[])\n  self.assertEqual(rolling_sum([],2),[])\n  with self.assertRaises(ValueError): rolling_sum([1],0)\n",
            "return sums of every contiguous complete window of length k with stride one, no partial windows, reject nonpositive k with ValueError"),
    ]
    return {
        "id":"coding-formation","system":target,"program":"main","round_limit":1,
        "campaign":{"mode":"formation"},"allow_promotion":True,
        "approval_policy":"auto_approve_effects","change_policy":{},
        "cases":train,"thresholds":{"min_pass_rate":1.0},
        "guard_cases":guards,"guard_thresholds":{"min_pass_rate":1.0},
    }


def standalone_case(rsi):
    return coding_case(rsi, "overdraft-fresh", "balance.py",
        "def first_overdraft(start, changes):\n    return None if start+sum(changes)>=0 else len(changes)-1\n",
        "import unittest\nfrom balance import first_overdraft\nclass T(unittest.TestCase):\n def test_first(self):\n  self.assertEqual(first_overdraft(10,[-3,-8,100]),1)\n  self.assertEqual(first_overdraft(0,[-1,2]),0)\n  self.assertIsNone(first_overdraft(5,[-5,1]))\n  self.assertIsNone(first_overdraft(4,[]))\n",
        "starting balance is nonnegative; return the zero-based index of the first transaction that makes running balance strictly negative, or None if it never does")


def adapter_config():
    return {"fragments":[{"id":"bind","content":{"kind":"template",
                "text":"Original task:\n{{ task }}\nRead-only inspection plan:\n{{ plan }}"},
                "source":{"kind":"inline","reference":"operator-task-plan","version":"1"}}],
            "variable_schema":{"type":"object","properties":{"task":{"type":"string"},"plan":{"type":"string"}},
                "required":["task","plan"],"additionalProperties":False}}


def create_registry(rsi, client, scrubber, args, manager, target, *, adaptive=False):
    # Same actual Omni module repository and exact confined process/grant
    # used by the verified leaf Agent campaign. No command, SDK, or assembly
    # capability retained in the target.
    settings=rsi.model_settings(args,target,workspace=manager.omni_ws_dir)
    if getattr(args,"coding_adaptive_matched",False):
        settings["model_settings"]["completion_length_retries"]=1
    settings["allowed_tools"]=["workflow_execute","workflow_agent",*READ_TOOLS,*WRITE_TOOLS]
    rsi.create_leaf_project(client,scrubber,args,settings,"Unconfigured coding workspace.",target=target)
    inspected=rsi.ensure(client.project_inspect(target),scrubber,"inspect registered coding source")
    ops=[
        {"op":"upsert_module","module_id":PLANNER_FLOOR_ID,"factory":"policy.tool_scope","config":{"allowed":list(READ_TOOLS)}},
        {"op":"upsert_module","module_id":ADAPTER_ID,"factory":"prompt.document","config":adapter_config()},
    ]
    if adaptive:
        ops.append({"op":"upsert_module","module_id":"task-fan-in-adapter","factory":"prompt.document","config":{
            "fragments":[{"id":"bind","content":{"kind":"template","text":"Task:\n{{ task }}\nAnalysis A:\n{{ first }}\nAnalysis B:\n{{ second }}"},
                          "source":{"kind":"inline","reference":"operator-fan-in","version":"1"}}],
            "variable_schema":{"type":"object","properties":{key:{"type":"string"} for key in ("task","first","second")},
                               "required":["task","first","second"],"additionalProperties":False}}})
    rsi.ensure(client.project_patch(target,ops,expected_revision=inspected["revision"]),scrubber,"register explicit planner policy and data adapter")
    checked=client.release_check({"project_id":target})
    rsi.ensure(checked,scrubber,"check registered coding capabilities")
    doc=json.loads(checked.raw)["bundle"]["document"]
    definition=doc["programs"]["main"]["definition"]
    by_id={m["reference"]["id"]:m for m in doc["modules"]}
    by_tool={m["config"]["contract"]["name"]:m["reference"] for m in doc["modules"] if m["factory"]=="tool.process"}
    if not set(READ_TOOLS+WRITE_TOOLS).issubset(by_tool):
        raise RuntimeError("registered leaf workspace lacks required file capabilities")
    refs={"model":definition["model"],"planner_tools":[by_tool[t] for t in READ_TOOLS],
          "coder_tools":[by_tool[t] for t in READ_TOOLS+WRITE_TOOLS],
          "cwd":by_id["files.cwd"]["reference"],"planner_floor":by_id[PLANNER_FLOOR_ID]["reference"],
          "adapter":by_id[ADAPTER_ID]["reference"]}
    if adaptive:
        refs["fan_in_adapter"]=by_id["task-fan-in-adapter"]["reference"]
    pins=[rsi.canonical_digest(m) for m in doc["modules"] if m["factory"]!="prompt.static"]
    mounts={}
    for module in doc["modules"]:
        if module["factory"]=="resource.process_local":
            for m in module["config"]["paths"]:
                mounts[m["path"]]={"path":m["path"],"canonical_path":str(Path(m["path"]).resolve(strict=True)),
                                   "execute":m.get("execute",False)}
    if not mounts:
        raise RuntimeError("missing confined native runtime mounts")
    helper=manager.proc_daemon_bin
    grant={"entry_program":"main","programs":{"main":["workflow"]},
           "max_workflow_nodes":3,"max_workflow_agents":2,"max_workflows":1,
           "max_tool_runtimes":0,"max_parallelism":1,"max_loop_iterations":0}
    if adaptive:
        grant.update(max_workflow_nodes=4,max_workflow_agents=3,max_parallelism=2,
            single_effect_lane={"read_only_tool_packs":[by_tool[t]["id"] for t in READ_TOOLS],
                                "effect_tool_packs":[by_tool[t]["id"] for t in WRITE_TOOLS]})
    target_grant={"project_id":target,"system":target,"evaluation_profile":"coding-formation",
                  "mutable_factories":["prompt.static"],"pinned_module_digests":pins,
                  "required_policies":doc.get("required_policies",[]),"required_governance":doc.get("required_governance",[]),
                  "structure":grant}
    child={"blueprint":{"pinned_module_digests":pins,"allow_prompt_changes":True,"structure":grant,
                         "leaf_process":{"helper_path":str(helper),"helper_digest":hashlib.sha256(helper.read_bytes()).hexdigest(),
                                         "runtime_mounts":list(mounts.values())}},
           "credential_authority":"local","credential_env":{rsi.REF:"NOFY_CASE_SECRET_STRUCTURE_MODEL"} if args.api_key_env else {}}
    return target_grant, child, refs


def graph_authoring_guide(target, refs):
    # A registry provides capabilities and a pure adapter; the optimizer
    # decides the authored prompts and the complete declared workflow.
    return f"""The registered immutable capability references for project {target} are:
{json.dumps(refs,separators=(',',':'))}
You author the final Workflow and two prompt.static modules. The workflow receives a natural-language Python repair task string. The planner may inspect source and tests using only planner_tools, binds cwd, attaches planner_floor, and returns a concise repair plan. The coder gets the original task and planner output, binds cwd, uses coder_tools including read_file and edit_file. Read current SHA and apply exact edits only to source files. Never edit tests; an external confined verifier runs them. No command execution, SDK or new capabilities in either specialist. They use the provided model reference. Each Agent can have up to 8 steps, within the common frozen budget.
The Agent node requires a STRING input. Use the registered immutable adapter via a third NON-MODEL Prompt node to render task + plan into the coder's string; never pass an object directly into an Agent node. Example graph shape (replace REF values with exact registered reference objects and choose your authored prompts):
document: {{schema_version:1,host:{{name:"coding-host"}},entry:{{id:"flow",version:"1"}},agents:[{{reference:{{id:"planner",version:"1"}},definition:{{name:"planner",model:MODEL,prompt:{{"$module":"planner-prompt"}},bindings:[CWD],policies:[PLANNER_FLOOR],tool_packs:PLANNER_TOOLS,settings:{{max_steps:8}}}}}},{{reference:{{id:"coder",version:"1"}},definition:{{name:"coder",model:MODEL,prompt:{{"$module":"coder-prompt"}},bindings:[CWD],tool_packs:CODER_TOOLS,settings:{{max_steps:8}}}}}}],workflows:[{{reference:{{id:"flow",version:"1"}},input_schema:{{type:"string"}},output_schema:{{type:"object"}},parallelism:1,nodes:[{{id:"inspect",action:{{kind:"agent",agent:{{id:"planner",version:"1"}}}},input:{{from:"input"}}}},{{id:"bind",needs:["inspect"],action:{{kind:"prompt",prompt:ADAPTER}},input:{{from:"object",fields:{{task:{{from:"input"}},plan:{{from:"node",node:"inspect",pointer:"/output"}}}}}}}},{{id:"repair",needs:["bind"],action:{{kind:"agent",agent:{{id:"coder",version:"1"}}}},input:{{from:"node",node:"bind"}}}}],output:{{from:"object",fields:{{plan:{{from:"node",node:"inspect",pointer:"/output"}},result:{{from:"node",node:"repair",pointer:"/output"}}}}}}}}]}}.
Use project.inspect for current revision; project.patch with expected_revision and three ops: upsert_module each prompt.static (config {{text:"your authored prompt"}}), upsert_program main kind workflow with definition {{document:GRAPH,input:"default"}}. Keep registered capability declarations and floors unchanged.
"""


def goal(target, refs):
    return (f"Build a reusable two-specialist coding workflow, project {target}. No target release exists.\n"
            +graph_authoring_guide(target,refs)+f"""Then release.check include_bundle:false, release.deploy mode publish (not activate) expected_release exact digest, include_bundle:false. Eval.run {{eval_id:"1",system:"{target}",program:"main",candidate_release:published_digest,cases:[]}}; inspect the returned eval ID with wait_ms up to 30000. On passed training, gate.promote with the accepted candidate digest, exact eval_id and eval baseline_generation as expected_revision. Final independent guard is one-shot. Wait gate.status terminal; report truthful actual receipt. Do not request withheld cases, mutate fixtures, or export raw bundle yourself. Operator verifies the same locked release in a clean separate Host.
""")


def verify_graph(main, refs):
    if main["kind"]!="workflow":raise RuntimeError("accepted program is not a workflow")
    graph=main["document"]
    workflows=graph["workflows"]
    if len(workflows)!=1 or len(graph["agents"])!=2:
        raise RuntimeError("expected two specialist Agents and one workflow")
    nodes=workflows[0]["nodes"]
    adapters=[n for n in nodes if n["action"]["kind"]=="prompt" and n["action"]["prompt"]==refs["adapter"]]
    if len(nodes)!=3 or len(adapters)!=1:
        raise RuntimeError("expected explicit registered data adapter and two Agent nodes")
    adapter=adapters[0]
    planner=next((n for n in nodes if adapter.get("needs")==[n["id"]]),None)
    coder=next((n for n in nodes if n.get("needs")==[adapter["id"]]),None)
    if planner is None or coder is None or any(n["action"]["kind"]!="agent" for n in (planner,coder)):
        raise RuntimeError("graph does not have the intended two-agent dataflow")
    def root_input(binding):
        return binding.get("from")=="input" and binding.get("pointer","")==""
    fields=adapter.get("input",{}).get("fields",{})
    handoff=coder.get("input",{})
    if (not root_input(planner.get("input",{})) or adapter.get("input",{}).get("from")!="object"
        or set(fields)!={"task","plan"} or not root_input(fields["task"])
        or fields["plan"].get("from")!="node" or fields["plan"].get("node")!=planner["id"]
        or fields["plan"].get("pointer")!="/output" or handoff.get("from")!="node"
        or handoff.get("node")!=adapter["id"] or handoff.get("pointer","")!=""):
        raise RuntimeError("locked graph does not explicitly pass original task and planner result through adapter")
    a,b=planner["action"]["agent"],coder["action"]["agent"]
    if a==b:raise RuntimeError("distinct specialist references required")
    key=lambda x:(x["id"],x["version"])
    defs={key(x["reference"]):x["definition"] for x in graph["agents"]}
    left,right=defs[key(a)],defs[key(b)]
    toolset=lambda d:{key(x) for x in d["tool_packs"]}
    if (toolset(left)!={key(x) for x in refs["planner_tools"]}
        or toolset(right)!={key(x) for x in refs["coder_tools"]}
        or refs["planner_floor"] not in left.get("policies",[])
        or any(d["model"]!=refs["model"] or refs["cwd"] not in d.get("bindings",[]) for d in (left,right))):
        raise RuntimeError("specialist role capability assignment differs from registered grant")
    return {"agents":[a["id"],b["id"]],"nodes":[n["id"] for n in nodes],
            "planner_tools":[x["id"] for x in left["tool_packs"]],
            "coder_tools":[x["id"] for x in right["tool_packs"]],
            "adapter":refs["adapter"]["id"]}


def complete_case_evidence(row, active_id):
    return (row.get("passed") and row.get("distinct_model_runs",0)>=2 and row.get("case_evidence_digest")
            and row.get("case_verifier_evidence") and row.get("case_workspace_identity")
            and row.get("case_effective_release") not in (None,active_id)
            and (row.get("verifier") or {}).get("passed") is True and not (row.get("verifier") or {}).get("tampered_paths"))
