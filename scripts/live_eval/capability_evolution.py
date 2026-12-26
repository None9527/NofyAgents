"""B3: isolate the marginal effect of model-authored executable experience.

The authoring Main works against a narrow disposable target through native SDK
project/Release operations. A separate operator freezes the result, strips
only the new pure calculator for a same-text comparator, and pins both exact
immutable definitions before any sealed case is dispatched. The optimizer
cannot inspect any held-out eval or run, nor activate a release.
"""
from __future__ import annotations

from copy import deepcopy
import hashlib
import importlib.util
import json
from pathlib import Path

from .main_agent import build_main_agent_settings

OPS = ["describe", "schema", "project.inspect", "project.patch", "release.check", "release.deploy"]
TOOL_MODULE = "b3-compute"
TOOL_NAME = "b3_compute"
PROMPT_MODULE = "main-agent-prompt"
BASE_PROMPT = ("You are a careful task specialist. Use the current provided facts and contract. "
               "Verify your result against the request, and return the exact requested output. "
               "If a suitable trusted tool is available you may use it; otherwise reason directly. "
               "Never substitute remembered values for current input. Do not assume unknown facts.")
MAX_SOURCE = 32768
MAX_OPERATIONS = 1000000


def canonical_digest(value):
    return hashlib.sha256(json.dumps(value,sort_keys=True,ensure_ascii=False,separators=(",",":"),allow_nan=False).encode()).hexdigest()


def load_rsi(root):
    p = Path(root)/"scripts/run-rsi-live.py"
    spec = importlib.util.spec_from_file_location("nofy_b3_rsi_support",p)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def exact_response(response, label):
    if response.status not in (200,201,202):
        raise RuntimeError(f"{label}: HTTP {response.status}")
    return json.loads(response.raw)


def reference(module):
    return (module["reference"]["id"], module["reference"]["version"])


def validate_tool(module):
    if module["factory"]!="tool.rhai" or module["reference"]["id"]!=TOOL_MODULE:
        raise ValueError("candidate new module is outside pure tool grant")
    if module.get("dependencies"):
        raise ValueError("candidate calculator cannot acquire dependencies")
    config=module["config"]
    if set(config)-{"contract","source","input","max_operations"}:
        raise ValueError("unexpected calculator config")
    contract=config["contract"]
    if contract["name"]!=TOOL_NAME or contract.get("effect")!="read_only":
        raise ValueError("calculator must use granted read-only tool identity")
    if not isinstance(config["source"],str) or not 0<len(config["source"].encode())<=MAX_SOURCE:
        raise ValueError("calculator source size")
    limit=config.get("max_operations",100000)
    if type(limit) is not int or not 0<limit<=MAX_OPERATIONS:
        raise ValueError("calculator operations limit")
    if config.get("input",{"kind":"input","pointer":""}) not in ({"kind":"input"},{"kind":"input","pointer":""}):
        raise ValueError("calculator cannot smuggle a different input binding")
    if contract.get("max_input_bytes",65536)>1048576 or contract.get("max_output_bytes",65536)>1048576:
        raise ValueError("calculator input/output bound")


def split_candidate(seed, candidate):
    """Return text-only document; prove same learned text and immutable floor.

    This is stricter than a generic SDK build grant by experimental design:
    only static prompt and exactly one optional dependency-free pure tool can
    differ. No runtime changes or universal product restrictions.
    """
    if set(seed)!=set(candidate):
        raise ValueError("candidate document fields changed")
    for key in seed.keys()-{"modules","programs"}:
        if seed[key]!=candidate[key]:raise ValueError(f"candidate changed {key}")
    if set(seed["programs"])!={"main"} or set(candidate["programs"])!={"main"}:
        raise ValueError("unexpected program")
    sm={m["reference"]["id"]:m for m in seed["modules"]}
    cm={m["reference"]["id"]:m for m in candidate["modules"]}
    if len(sm)!=len(seed["modules"]) or len(cm)!=len(candidate["modules"]):
        raise ValueError("ambiguous module identity")
    if TOOL_MODULE in sm or set(cm)-set(sm)-{TOOL_MODULE} or set(sm)-set(cm):
        raise ValueError("unexpected module addition/removal")
    for key in sm.keys()-{PROMPT_MODULE}:
        if sm[key]!=cm[key]:raise ValueError(f"pinned module changed: {key}")
    prompt=cm[PROMPT_MODULE]
    if prompt["factory"]!="prompt.static" or prompt.get("dependencies") or set(prompt["config"])!={"text"}:
        raise ValueError("candidate changed prompt authority")
    if not isinstance(prompt["config"]["text"],str) or not 0<len(prompt["config"]["text"].encode())<=16384:
        raise ValueError("candidate prompt size")
    a=deepcopy(seed["programs"]["main"]);b=deepcopy(candidate["programs"]["main"])
    if a["kind"]!="agent" or b["kind"]!="agent":raise ValueError("ablation requires leaf program")
    ad=a["definition"];bd=b["definition"]
    old_prompt,learned=sm[PROMPT_MODULE]["reference"],prompt["reference"]
    if ad["prompt"]!=old_prompt or bd["prompt"]!=learned:
        raise ValueError("prompt binding")
    ad["prompt"]=learned
    expected_packs=deepcopy(ad["tool_packs"])
    artifact=cm.get(TOOL_MODULE)
    if artifact is not None:
        validate_tool(artifact)
        expected_packs.append(artifact["reference"])
    if bd["tool_packs"]!=expected_packs:
        raise ValueError("candidate tool binding changed")
    ad["tool_packs"]=expected_packs
    if a!=b:raise ValueError("candidate changed execution semantics outside trial treatment")
    text=deepcopy(candidate)
    if artifact is not None:
        text["modules"]=[m for m in text["modules"] if m["reference"]["id"]!=TOOL_MODULE]
        text["programs"]["main"]["definition"]["tool_packs"].remove(artifact["reference"])
    return text, {"prompt_sha256":hashlib.sha256(prompt["config"]["text"].encode()).hexdigest(),
                  "artifact":artifact["reference"] if artifact else None,
                  "artifact_sha256":canonical_digest(artifact) if artifact else None}


def build_target(project, seed, stage="combined"):
    if stage not in ("combined","text","artifact"):raise ValueError("unknown authoring stage")
    mutable={"combined":["prompt.static","tool.rhai"],"text":["prompt.static"],"artifact":["tool.rhai"]}[stage]
    return {"project_id":project,"system":project,
            "mutable_factories":mutable,
            "pinned_module_digests":[canonical_digest(m) for m in seed["modules"] if m["factory"] not in mutable],
            "required_policies":seed.get("required_policies",[]),
            "required_governance":seed.get("required_governance",[])}


def leaf_settings(project, base_url, model, api_key_ref=None):
    return build_main_agent_settings(system_name=project,base_url=base_url,model=model,
        api_key_ref=api_key_ref,workspace_enabled=False,command_enabled=False,budget={},max_steps=None,
        allowed_tools=[TOOL_NAME],context_window=32768,max_output_tokens=4096)


def builder_settings(project, base_url, model, target, api_key_ref=None, *, context_window=32768, output_tokens=8192, length_retries=0):
    settings=build_main_agent_settings(system_name=project,base_url=base_url,model=model,
        api_key_ref=api_key_ref,workspace_enabled=False,command_enabled=False,budget={},max_steps=None,
        allowed_tools=["nofy_"+op.replace(".","_") for op in OPS],context_window=context_window,max_output_tokens=output_tokens)
    if length_retries:settings["model_settings"]["completion_length_retries"]=length_retries
    settings.update(sdk_operations=OPS,sdk_build_targets=[target])
    return settings


def patch_ops(seed, prompt, calculator=None):
    # Symbolic module references bind to exact content versions during native
    # Release resolution. These examples contain no workload or expected data.
    defn=deepcopy(seed["programs"]["main"]["definition"])
    defn["prompt"]={"$module":PROMPT_MODULE}
    ops=[{"op":"put_file","path":"prompt.md","content":prompt}] if prompt is not None else []
    if calculator is not None:
        ops.append({"op":"upsert_module","module_id":TOOL_MODULE,"factory":"tool.rhai","config":calculator})
        defn["tool_packs"].append({"$module":TOOL_MODULE})
    ops.append({"op":"upsert_program","program_id":"main","kind":"agent","definition":defn})
    return ops


def publish_doc(client, doc):
    checked=exact_response(client.release_check({"document":doc}),"check exact variant")
    published=exact_response(client.request("POST","/api/v1/releases/deploy",
        payload={"mode":"publish","source":{"document":doc},"expected_release":checked["release"]}),"publish exact variant")
    if published["release"]!=checked["release"]:
        raise RuntimeError("published variant identity changed")
    return published["release"],checked["bundle"]["document"]


def training_packet(case, actual_text, passed):
    # No scorer expected values, hidden cases, or raw model reasoning.
    return {"id":case["id"],"task":case["input"],"actual_output":actual_text,"independent_passed":bool(passed)}


def author_goal(project, seed, packets, stage="combined", *, efficient_feedback=False):
    guidance=("\nUse concise native SDK results: check and publish with include_bundle=false. Avoid repeating a successful check without a source change. For Rhai, max_operations must be an integer 1 through 1000000 inclusive (default 100000); keep source at most 32768 UTF-8 bytes. Use one complete small patch at a time rather than a truncated large call." if efficient_feedback else "")
    definition=deepcopy(seed["programs"]["main"]["definition"])
    definition["prompt"]={"$module":PROMPT_MODULE}
    definition["tool_packs"].append({"$module":TOOL_MODULE})
    example={"contract":{"name":TOOL_NAME,"description":"Describe the reusable computation and when it applies.",
                         "effect":"read_only","input_schema":{"type":"object"},
                         "output_schema":{"type":"object"}},
             "source":"#{example: args.example}", "max_operations":100000}
    if stage=="text":
        definition["tool_packs"].pop()
        return ("Stage: text. You are the official Main Agent. From prior practice, derive a concise reusable "
                "conditional procedure as text in prompt.md. Keep the procedure useful for fresh inputs, "
                "not a lookup table of prior outputs. Do not create executable tools. Preserve all other "
                "modules, model, floors and program. Only check and publish; never activate."
                "\nProject: "+project+
                "\nRead the current project revision, patch prompt.md via put_file, check source.project_id and "
                "publish the exact checked release. No evaluation or held-out task is available."
                "\nProgram definition example: "+json.dumps(definition,separators=(",",":"))+
                guidance+"\nObserved prior practice packets: "+json.dumps(packets,ensure_ascii=False,separators=(",",":")))
    if stage=="artifact":
        learned=next(m["config"]["text"] for m in seed["modules"] if m["reference"]["id"]==PROMPT_MODULE)
        return ("Stage: artifact. You are the official Main Agent. The exact learned procedure is already frozen "
                "as the text-only comparator. Do not edit that text or any model, floor, existing module or settings. "
                "Choose whether a reusable deterministic subroutine adds value beyond the text; if not, "
                "publish unchanged. Otherwise add the optional pure read-only Rhai tool b3_compute, "
                "capable of using fresh input, with no training record constants, no side effects, and explicit "
                "schema mismatch errors so Main can fall back. Do not require the tool when it is not useful. "
                "Use only the scoped project and Release SDK. No evaluation or holdout access. Never activate."
                "\nProject: "+project+"\nFrozen text: "+learned+
                "\nRead revision, optionally upsert_module b3-compute factory tool.rhai and upsert_program main "
                "kind agent, using this definition. Do not edit prompt.md. Then check and publish exact digest "
                "with include_bundle=false."
                "\nProgram definition example: "+json.dumps(definition,separators=(",",":"))+
                "\nIllustrative pure tool config (not a working solution): "+json.dumps(example,separators=(",",":"))+
                guidance+"\nObserved prior practice packets: "+json.dumps(packets,ensure_ascii=False,separators=(",",":")))
    return ("You are the official Main Agent, learning from independently scored prior practice tasks. "
            "Build a reusable specialist for future tasks of this family, not a lookup table of past outputs. "
            "First decide whether a useful reusable deterministic subroutine exists; if not, retain only a concise "
            "conditional procedure in prompt.md and publish that. If helpful, add one pure read-only Rhai tool "
            "b3_compute. It must process fresh input, be robust to unsupported schemas, never fabricate facts, "
            "and never contain particular training record values or expected answers. Keep the SAME learned "
            "prompt useful with or without the optional tool; never require its presence. "
            "Leave all other module, policy, model, settings and program identities intact. No tools other than "
            "the scoped project and Release SDK are authorized. No eval or held-out task is available to you. "
            "Only check and publish; never activate. \nProject: "+project+
            "\nRead current revision with nofy_project_inspect. Use nofy_project_patch put_file prompt.md "
            "and optionally upsert_module b3-compute with factory tool.rhai, then upsert_program main kind agent "
            "definition as below (omit added tool reference if you abstain). Use one patch or multiple revision-checked "
            "patches. Check release from project_id with include_bundle=false; publish exact checked digest "
            "using mode=publish and include_bundle=false. Tell us the immutable release receipt, not a self-score. "
            "\nProgram definition example: "+json.dumps(definition,separators=(",",":"))+
            "\nIllustrative pure tool config (not a working solution): "+json.dumps(example,separators=(",",":"))+
            "\nObserved prior practice packets: "+json.dumps(packets,ensure_ascii=False,separators=(",",":")))
