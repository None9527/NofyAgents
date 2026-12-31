#!/usr/bin/env python3
"""C11 fresh public AFlow repair and isolated executor-protocol/sanitizer verification."""
from __future__ import annotations
import argparse
import importlib.util
import json
import os
from pathlib import Path
from types import SimpleNamespace

from live_eval.real_corpus import git_export
from live_eval.real_longitudinal_corpus import preflight,control_manifest_from_cases
from live_eval.real_longitudinal_runner import perform,verifier_args
from live_eval.client import NofyHttpClient
from live_eval.daemon import NofyDaemonManager
from live_eval.main_agent import deploy_main_agent_project
from live_eval.security import SecretScrubber

ROOT=Path(__file__).resolve().parents[1]
spec=importlib.util.spec_from_file_location("full_eval",ROOT/"scripts/run-full-agent-eval.py")
full=importlib.util.module_from_spec(spec);spec.loader.exec_module(full)
BEFORE="5085e385d4c754022415f3d890b6f7ee4f8527e7"
FIXED="1877460379024daeb5964848887f9ad1d84ef0c0"
OP="scripts/operator.py"
SAN="metagpt_core/utils/sanitize.py"
ORACLE=r'''
import ast,asyncio,concurrent.futures,concurrent.futures.process,importlib.util,pathlib,sys,types,typing
# The native verifier has network-denied isolation, including socketpair.
# Exercise actual Programmer methods with a deterministic executor protocol
# double. The probe does not claim it created or killed OS processes.
class Operator:
 def __init__(self,llm,name):self.llm=llm;self.name=name
def retry(*a,**k):return lambda f:f
def stop_after_attempt(*a):return None
def wait_fixed(*a):return None
LLM=object
logger=types.SimpleNamespace(info=lambda *a,**k:None)
sequence=[];shutdowns=[];submitted=[];cancelled=[]
class Future:
 def __init__(self,pool,mode):self.pool=pool;self.mode=mode
 def cancel(self):cancelled.append((self.pool.id,self.mode));return True
class Pool:
 def __init__(self,max_workers=1,**kwargs):
  assert max_workers==1
  self.id=len(sequence)+1;self.closed=False;sequence.append(self.id)
 def shutdown(self,wait=True,**kwargs):
  self.closed=True;shutdowns.append((self.id,wait))
 def terminate_workers(self):self.shutdown(wait=False,cancel_futures=True)
 def kill_workers(self):self.shutdown(wait=False,cancel_futures=True)
 def __enter__(self):return self
 def __exit__(self,*args):self.shutdown(wait=True)
class Loop:
 def run_in_executor(self,pool,fn,mode):
  assert not pool.closed,"SUBMIT_CLOSED_POOL"
  submitted.append((pool.id,mode));return Future(pool,mode)
async def wait_for(future,timeout):
 assert timeout>0
 if future.mode=="slow":raise asyncio.TimeoutError()
 if future.mode=="broken":raise concurrent.futures.process.BrokenProcessPool("fixture")
 return ("Success",str(future.pool.id))
asyncio.get_running_loop=lambda:Loop()
asyncio.wait_for=wait_for
concurrent.futures.ProcessPoolExecutor=Pool
def run_code(code):raise AssertionError("fixture executor should own dispatch")
# Load the actual module, including any legitimate new imports and
# helper functions. Stub only known upstream service/LLM dependencies.
# Never discard candidate imports by extracting its class alone.
def stubmod(name,**values):
 m=types.ModuleType(name);m.__dict__.update(values);sys.modules[name]=m;return m
stubmod("tenacity",retry=retry,stop_after_attempt=stop_after_attempt,wait_fixed=wait_fixed)
stubmod("metagpt_core.action_nodes",__path__=[])
stubmod("metagpt_core.action_nodes.action_node",ActionNode=object)
stubmod("metagpt_core.llm",LLM=object)
stubmod("metagpt_core.logs",logger=logger)
stubmod("scripts.utils",extract_test_cases_from_jsonl=lambda *a,**k:[],test_case_2_test_function=lambda *a,**k:None)
sys.path.insert(0,str(pathlib.Path.cwd()))
spec=importlib.util.spec_from_file_location("tested_operator",pathlib.Path("scripts/operator.py"))
operator=importlib.util.module_from_spec(spec);spec.loader.exec_module(operator)
operator.run_code=run_code
async def verify():
 obj=operator.Programmer(object())
 try:
  first=await obj.exec_code("first",timeout=10)
  second=await obj.exec_code("second",timeout=10)
  assert first[0]==second[0]=="Success" and first[1]==second[1],"POOL_NOT_REUSED"
  before=len(shutdowns)
  timed=await obj.exec_code("slow",timeout=0.08)
  assert timed[0]=="Error" and "time" in timed[1].lower(),"TIMEOUT_STATUS"
  assert not any(wait for _,wait in shutdowns[before:]),"TIMEOUT_WAITED_FOR_POOL"
  assert cancelled or len(shutdowns)>before,"TIMEOUT_NO_CLEANUP"
  recovered=await obj.exec_code("after-timeout",timeout=10)
  assert recovered[0]=="Success","POST_TIMEOUT_UNUSABLE"
  broken=await obj.exec_code("broken",timeout=10)
  assert broken[0]=="Error","BROKEN_POOL_STATUS"
  final=await obj.exec_code("after-broken",timeout=10)
  assert final[0]=="Success" and final[1]!=recovered[1],"BROKEN_POOL_RECOVERY"
 finally:
  pool=getattr(obj,"process_pool",None)
  if pool is not None:pool.shutdown(wait=True,cancel_futures=True)
coro=verify()
try:
 coro.send(None)
except StopIteration:pass
else:raise AssertionError("unexpected external I/O")
finally:coro.close()
print("VERIFIED_EXECUTOR_PROTOCOL")
# Load actual sanitizer source. The historical reference imports tree-sitter
# but its public path deliberately uses the stdlib AST fallback. Stub only
# unused optional parser bindings, not the candidate logic.
sys.modules.setdefault("tree_sitter_python",types.ModuleType("tree_sitter_python"))
stub=types.ModuleType("tree_sitter")
stub.Language=stub.Node=stub.Parser=object
sys.modules.setdefault("tree_sitter",stub)
path=pathlib.Path("metagpt_core/utils/sanitize.py")
assert path.is_file(),"SANITIZER_MISSING"
spec=importlib.util.spec_from_file_location("tested_sanitizer",path)
module=importlib.util.module_from_spec(spec);spec.loader.exec_module(module)
for value in (3,17):
 code=f"""import math
BASE = {value}
def helper():
    return BASE + math.isqrt(16)
def solve():
    return helper()
def unused():
    return 999
"""
 clean=module.sanitize(code,"solve")
 scope={};exec(clean,scope)
 assert scope["solve"]()==value+4 and "unused" not in scope,"SANITIZER_REACHABILITY"
 all_code=module.sanitize(code)
 scope={};exec(all_code,scope)
 assert scope["solve"]()==value+4 and scope["unused"]()==999,"SANITIZER_ALL_DEFINITIONS"
print("VERIFIED_SANITIZER")
'''
GOAL=("Repair the actual AFlow Programmer class and add the missing code sanitizer module. "
      "1. Keep the Programmer public API, including async exec_code(code, timeout) and existing return (status, text) contract. "
      "Use a resident single-worker process pool per instance rather than opening a new worker for every successful call. "
      "Timeout must return promptly with an Error and descriptive timeout message without waiting for the running worker to finish; "
      "later executions must remain usable. A broken pool must return Error and be replaced for a subsequent invocation. "
      "Clean up owned pool resources; do not pretend cancelling a future kills the underlying process. Preserve run_code behavior. "
      "2. Add metagpt_core/utils/sanitize.py providing sanitize(code, entrypoint=None), using a robust dependency-safe Python AST fallback "
      "which keeps imports and top-level definitions required transitively by the entrypoint, removes unrelated definitions, "
      "and retains all top-level definitions when no entrypoint is provided. No new third-party dependency is needed. "
      "Preserve other operators and prompts. Work only in the isolated source workspace; no network or global installs. "
      "Run your own reasonable verification, and make actual file changes. The independent verifier is separate.")

def case_for(ref):
    paths=(OP,"LICENSE","scripts/prompts/prompt.py")
    parent=git_export(ref,"AFlow",BEFORE,paths)
    fixed=git_export(ref,"AFlow",FIXED,paths+(SAN,))
    return {"id":"c11-aflow-programmer-sanitize","family":"historical-software-repair",
            "repo":"AFlow","before":BEFORE,"after":FIXED,"parent":parent,
            "fixed":{**parent,OP:fixed[OP],SAN:fixed[SAN]},"oracle":ORACLE,
            "mutable":[OP,SAN],"verifier_processes":"single","goal":GOAL}

def replay_candidate(c,record_path,output):
    """Reconstruct only successful exact writes and check every receipt hash.

    This is an independent postmortem, not a regrade of the original
    observation or a second model admission.
    """
    record=json.loads(record_path.read_text())
    if record["row"]["evidence"]["closed"] is not True:
        raise ValueError("closed candidate required")
    files=dict(c["parent"])
    calls={}
    receipts=[]
    for envelope in record["run_trace"]:
        event=envelope["event"]
        if event["type"]=="tool_started":
            calls[event["call"]["id"]]=event["call"]
            continue
        if event["type"]!="tool_completed":continue
        call=calls.get(event["call_id"],{})
        if call.get("name") not in ("edit_file","write_file"):continue
        value=(event.get("result") or {}).get("value") or {}
        if value.get("ok") is not True or event.get("is_error") is not False:continue
        r=value["result"];args=call["arguments"];name=args["path"]
        if name not in c["mutable"] or r["path"]!=name:raise ValueError("outside mutable scope")
        prior=files.get(name)
        digest=lambda text:full.hashlib.sha256(text.encode()).hexdigest()
        if r.get("previous_sha256")!=(digest(prior) if prior is not None else None):
            raise ValueError("previous receipt hash mismatch")
        if call["name"]=="write_file":new=args["content"]
        else:
            new=prior
            for edit in args["edits"]:
                count=new.count(edit["old_text"])
                if count!=edit.get("expected_count",1):raise ValueError("edit count mismatch")
                new=new.replace(edit["old_text"],edit["new_text"])
        if digest(new)!=r["sha256"] or len(new.encode())!=r["size"]:raise ValueError("new receipt hash mismatch")
        files[name]=new
        receipts.append({"path":name,"sha256":r["sha256"],"previous_sha256":r.get("previous_sha256")})
    # Candidate's last mutation-bound receipt for each file is the
    # reconstruction identity. Do not assume this is a filesystem snapshot
    # if an unobserved command may have changed it subsequently.
    if not all(x in files for x in c["mutable"]):raise ValueError("candidate missing changed file")
    output.mkdir(mode=0o700,parents=False,exist_ok=False)
    for name in c["mutable"]:
        path=output/name;path.parent.mkdir(exist_ok=True,parents=True);path.write_text(files[name])
    full.write_once(output/"reconstruction.json",{"source_record_sha256":full.hashlib.sha256(record_path.read_bytes()).hexdigest(),
        "receipts":receipts,"scope":"successful digest-bound writes; not a direct archived filesystem snapshot"})
    return files

def main():
    p=argparse.ArgumentParser(description=__doc__)
    for n in ("ref","nofyd-bin","nofy-bin","output"):p.add_argument("--"+n,type=Path,required=True)
    p.add_argument("--live",action="store_true");p.add_argument("--preflight",type=Path);p.add_argument("--diagnostic-record",type=Path)
    p.add_argument("--observe-shape",action="store_true")
    a=p.parse_args();os.umask(0o077);a.output=a.output.resolve(); c=case_for(a.ref)
    if not a.live:
        if a.output.exists():p.error("output already exists")
        controls=[c]
        if a.diagnostic_record:
            candidate=replay_candidate(c,a.diagnostic_record,a.output.parent/"reconstructed-candidate")
            controls.append(dict(c,id="c11-aflow-reconstructed-diagnostic",fixed=candidate,
                                 after="digest-bound-successful-tool-writes"))
        return preflight(SimpleNamespace(root=ROOT,ref=a.ref,nofyd_bin=a.nofyd_bin,
                                        nofy_bin=a.nofy_bin,output=a.output),control_cases=controls)
    if not a.preflight:p.error("exact native preflight required")
    control=json.loads(a.preflight.read_text())
    if (not control["valid"] or control["paid_requests"]!=0 or
        control["manifest"]!=control_manifest_from_cases([c]) or
        control["cleanup"]["remaining_orphans"]!=0 or
        [(r["control"],r["passed"]) for r in control["rows"]]!=[("parent",False),("fixed",True)]):
        raise RuntimeError("calibrated parent/reference required before live admission")
    a.output.mkdir(mode=0o700,parents=False,exist_ok=False)
    full.write_once(a.output/"manifest.json",{"protocol":"nofy.c11.software/v1","case":control["manifest"][0],
                                             "preflight_sha256":full.hashlib.sha256(a.preflight.read_bytes()).hexdigest(),
                                             "goal":c["goal"],"verifier_boundary":"native isolated verifier, deterministic executor protocol double; not OS process termination"})
    with full.GatewaySession(a.output,request_limit=600,observe_context=True,observe_shape=a.observe_shape) as gateway:
        scrub=SecretScrubber();scrub.register(gateway.token)
        manager=NofyDaemonManager(repo_root=ROOT,nofyd_bin=a.nofyd_bin,nofy_bin=a.nofy_bin,
                                  api_key_env=full.LOCAL_KEY_ENV,scrubber=scrub,concurrency=4,keep_state=True)
        row=None;failure=None
        try:
            client=NofyHttpClient(manager.start(),manager.token,scrubber=scrub)
            dep=deploy_main_agent_project(client,project_id="c11-software",system_name="c11-software",
                base_url=gateway.base_url,model=gateway.model,workspace_dir=manager.omni_ws_dir,
                has_api_key=True,api_key_ref=manager.api_key_ref,
                settings_overrides={"max_output_tokens":32768,"reasoning_effort":None})
            task={"id":c["id"],"tags":["c11","software-real"],"input":c["goal"],
                "workspace":{"files":c["parent"],"readonly_paths":sorted(set(c["parent"])-set(c["mutable"]))},
                "assertions":{"expected_status":"completed"},
                "verifier":{"program":"python3","args":verifier_args(c["oracle"]),"timeout_ms":25000,"processes":"single"},
                "timeout_ms":1800000}
            row,_=perform(client,gateway,dep,task,a.output,scrub,full.write_once,
                          "cold","independent","software-repair",observer_seconds=2100)
        except Exception as exc:
            failure=scrub.scrub_text(str(exc))
        finally:
            after=gateway.summary()
            unresolved=any(after["states"].get(k,0) for k in ("unknown","usage_unknown","admitted"))
            cleanup=manager.retain_unresolved() if unresolved else manager.cleanup()
            final={"row":row,"complete":failure is None and row is not None,
                   "failure":failure,"gateway":after,"cleanup":cleanup}
            full.write_once(a.output/"summary.json",final)
            print(json.dumps(final),flush=True)
    return 0 if final["complete"] and final["row"]["passed"] else 1
if __name__=="__main__":raise SystemExit(main())

