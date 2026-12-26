"""B4 authoring grant and exact verified observe/direct comparator boundary.

The existing Main publishes the direct artifact. The operator may derive observe
via ordinary native project patch, then checks that only delivery changed.
No held-out answers, new capabilities, or optimizer access are admitted here.
"""
from __future__ import annotations
from copy import deepcopy
import json
from .capability_evolution import (
    TOOL_NAME, TOOL_MODULE, PROMPT_MODULE, MAX_SOURCE, MAX_OPERATIONS,
    build_target, split_candidate, canonical_digest,
)

FACTORY="tool.rhai.verified"

def _module(doc):
    matches=[m for m in doc["modules"] if m["reference"]["id"]==TOOL_MODULE]
    if len(matches)>1:raise ValueError("ambiguous verified tool")
    return matches[0] if matches else None

def direct_build_target(project,text):
    target=build_target(project,text,"artifact")
    target["mutable_factories"]=[FACTORY]
    # seed contains no verified module; all other definitions remain pinned.
    target["pinned_module_digests"]=[canonical_digest(m) for m in text["modules"]]
    return target

def verified_author_goal(project,text,packets):
    definition=deepcopy(text["programs"]["main"]["definition"])
    definition["tool_packs"].append({"$module":TOOL_MODULE})
    learned=next(m["config"]["text"] for m in text["modules"] if m["reference"]["id"]==PROMPT_MODULE)
    return ("You are the official Main Agent. Build at most one reusable verified pure JSON capability "
        "from the observed practice, or abstain by publishing the unchanged project. Do not edit frozen "
        "text, pinned modules, model, resource authority or policies. Use the public project/Release SDK "
        "to inspect the current revision and factory schema, add a module named "+TOOL_MODULE+" with factory "+FACTORY+
        " and bind it in main. contract.name must be "+TOOL_NAME+" and effect read_only; the input binding "
        "must preserve actual arguments, output_schema must be explicit, source handles current inputs, "
        "verify_source independently checks applicability and the actual result using args.arguments and "
        "args.result, returning literal true only when both hold. Never assume the verifier proves a source "
        "fact not present in the input. Set result_delivery=direct. If unsupported, either the schema or "
        "verifier must refuse so Main can reason normally. Do not hardcode practice outputs, leak holdout "
        "answers, write files, use network, add dependencies, activate, or run Eval. Source and verify_source "
        "each at most "+str(MAX_SOURCE)+" UTF-8 bytes, max_operations <= "+str(MAX_OPERATIONS)+
        ". Check and publish the exact digest with include_bundle=false. Avoid duplicate checks without source changes."
        "\nProject: "+project+"\nFrozen text: "+learned+"\nProgram definition: "+
        json.dumps(definition,separators=(",",":"))+"\nObserved practice packets: "+json.dumps(packets,ensure_ascii=False,separators=(",",":")))

def validate_direct(text,direct):
    if _module(text) is not None:raise ValueError("text comparator already has executable")
    module=_module(direct)
    if module is None:
        if text!=direct:raise ValueError("abstention changed frozen text or floor")
        return None
    if module["factory"]!=FACTORY:raise ValueError("wrong verified factory")
    cfg=module["config"]
    if set(cfg)-{"contract","source","verify_source","input","max_operations","result_delivery"}:raise ValueError("unexpected verified config")
    if cfg.get("result_delivery","direct")!="direct":raise ValueError("author must publish direct semantics")
    verifier=cfg.get("verify_source")
    if not isinstance(verifier,str) or not 0<len(verifier.encode())<=MAX_SOURCE:raise ValueError("missing/bad verifier")
    schema=cfg["contract"].get("output_schema")
    if not isinstance(schema,dict) or not schema:raise ValueError("missing explicit output schema")
    # Reuse the B3 immutable floor checker via a private, transient normalized
    # structural view. It is never published or executed.
    normalized=deepcopy(direct)
    n=_module(normalized);n["factory"]="tool.rhai"
    n["config"].pop("verify_source");n["config"].pop("result_delivery",None)
    projected,proof=split_candidate(text,normalized)
    if projected!=text:raise ValueError("verified author changed learned text")
    return {"reference":module["reference"],"config_sha256":canonical_digest(cfg),
            "source_sha256":canonical_digest(cfg["source"]),"verifier_sha256":canonical_digest(verifier),
            "prompt_sha256":proof["prompt_sha256"]}

def observe_patch(text,direct):
    """Native patch ops for same verified computation, only delivery changed."""
    if validate_direct(text,direct) is None:raise ValueError("no artifact to derive")
    module=_module(direct);cfg=deepcopy(module["config"]);cfg["result_delivery"]="observe"
    definition=deepcopy(direct["programs"]["main"]["definition"])
    ref=module["reference"]
    definition["tool_packs"]=[{"$module":TOOL_MODULE} if r==ref else r for r in definition["tool_packs"]]
    return [{"op":"upsert_module","module_id":TOOL_MODULE,"factory":FACTORY,"config":cfg},
            {"op":"upsert_program","program_id":"main","kind":"agent","definition":definition}]

def verify_observe(text,direct,observe):
    """After native check resolves module identities, require exact control."""
    direct_proof=validate_direct(text,direct)
    if direct_proof is None:raise ValueError("no artifact")
    om=_module(observe);dm=_module(direct)
    if om is None or om["factory"]!=FACTORY:raise ValueError("observe missing verified tool")
    expected_cfg=deepcopy(dm["config"]);expected_cfg["result_delivery"]="observe"
    if om["config"]!=expected_cfg:raise ValueError("observe changed calculation or verification")
    if om["reference"]==dm["reference"]:raise ValueError("delivery change must bind a distinct immutable module")
    # Set only the known native module reference and configuration back to
    # direct for the structural equality check. This checks every remaining
    # document field and exact slot binding.
    normalized=deepcopy(observe)
    n=_module(normalized);oref=deepcopy(n["reference"]);n["reference"]=deepcopy(dm["reference"])
    n["config"]=deepcopy(dm["config"])
    packs=normalized["programs"]["main"]["definition"]["tool_packs"]
    if packs.count(oref)!=1:raise ValueError("observe binding missing or ambiguous")
    normalized["programs"]["main"]["definition"]["tool_packs"]=[dm["reference"] if r==oref else r for r in packs]
    if normalized!=direct:raise ValueError("observe differs outside result delivery")
    return direct_proof|{"observe_reference":om["reference"],"observe_config_sha256":canonical_digest(om["config"])}

def independent_verifier_patch(text, authored, verifier_source):
    """Trusted operator replaces the author's verifier via the existing SDK.

    The independently supplied source never comes from an author result. If
    no cheap exact checker exists, keep observe/text instead of promoting.
    """
    if validate_direct(text,authored) is None:
        raise ValueError("no executable artifact to independently verify")
    if not isinstance(verifier_source,str) or not verifier_source.strip() or len(verifier_source.encode())>MAX_SOURCE:
        raise ValueError("missing/bad independent verifier source")
    module=_module(authored)
    cfg=deepcopy(module["config"])
    cfg["verify_source"]=verifier_source
    definition=deepcopy(authored["programs"]["main"]["definition"])
    reference=module["reference"]
    packs=definition["tool_packs"]
    if packs.count(reference)!=1:
        raise ValueError("ambiguous authored capability binding")
    definition["tool_packs"]=[{"$module":TOOL_MODULE} if r==reference else r for r in packs]
    return [{"op":"upsert_module","module_id":TOOL_MODULE,"factory":FACTORY,"config":cfg},
            {"op":"upsert_program","program_id":"main","kind":"agent","definition":definition}]

def verify_independent_binding(text, authored, effective, verifier_source):
    """Require exact release change: only independently owned verifier code."""
    if validate_direct(text,authored) is None:
        raise ValueError("missing authored capability")
    am,em=_module(authored),_module(effective)
    if em is None or em["factory"]!=FACTORY:
        raise ValueError("independent verifier missing")
    expected=deepcopy(am["config"]);expected["verify_source"]=verifier_source
    if em["config"]!=expected:
        raise ValueError("independent rewrite changed capability computation or contract")
    if verifier_source!=am["config"]["verify_source"] and em["reference"]==am["reference"]:
        raise ValueError("changed verifier did not create an immutable module revision")
    normalized=deepcopy(effective)
    module=_module(normalized)
    ref=deepcopy(module["reference"])
    module["reference"]=deepcopy(am["reference"])
    module["config"]=deepcopy(am["config"])
    packs=normalized["programs"]["main"]["definition"]["tool_packs"]
    if packs.count(ref)!=1:
        raise ValueError("independent verifier not bound exactly once")
    normalized["programs"]["main"]["definition"]["tool_packs"]=[am["reference"] if r==ref else r for r in packs]
    if normalized!=authored:
        raise ValueError("independent rewrite changed pinned release outside verifier")
    return {"tool":TOOL_NAME,"contract_identity":"verified-rhai-json-v1:"+canonical_digest(em["config"]),
            "eligible_tag":"direct-eligible","bypass_tag":"direct-bypass",
            "independent_verifier":{"module":em["reference"],"source_sha256":canonical_digest(verifier_source)}}
